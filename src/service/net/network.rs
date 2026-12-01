use std::collections::HashMap;
use std::collections::HashSet;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use bytes::Bytes;
use rand::Rng;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::sync::mpsc::UnboundedSender;

use crate::service::lease::LeaseHandler;
use crate::service::lease::ProxyLease;
use crate::settings::Settings;

use super::admission::parse_init_name;
use super::admission::Admission;
use super::admission::Decision;
use super::admission::JoinRequest;
use super::admission::Verdict;
use super::code::is_network_address;
use super::code::random_address;
use super::code::JoinCode;
use super::code::Passcode;
use super::packet::Frame;

/// How long an assignment outlives the last port bound on it. A client that
/// is playing holds a port the whole time, so it keeps its address for as
/// long as it stays connected.
static ASSIGNMENT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Largest datagram relayed to or from the open internet.
static MAX_DATAGRAM: usize = 4096;

/// The virtual port an in-browser Luanti server listens on.
static LUANTI_PORT: u16 = 30000;

/// How long an internet peer can go without sending anything before the
/// virtual address they were given is released.
static PLAYER_IDLE: Duration = Duration::from_secs(300);

/// How often an open port looks for players who have gone idle.
static PLAYER_SWEEP: Duration = Duration::from_secs(60);

/// The ports a player who came in by DIAL is shown to the host at. Each link
/// gets one at random; its virtual address alone already sets it apart.
static DIAL_PORTS: std::ops::RangeInclusive<u16> = 49152..=65535;

/// Ids for DIAL links, unique for the life of the process.
static NEXT_LINK: AtomicU64 = AtomicU64::new(1);

type RouteKey = (Ipv6Addr, u16);

/// How the players on one open port are told apart.
#[derive(Hash, PartialEq, Eq, Clone, Copy, Debug)]
enum PeerKey {
    /// Came in over UDP, and is known by the address their datagrams come
    /// from.
    Udp(IpAddr),
    /// Came in over a DIAL link straight from their browser, and is known by
    /// that link.
    Link(u64),
}

/// Where a player's datagrams go back to.
#[derive(Clone)]
enum PeerReturn {
    /// Out the open port, to this address.
    Udp(IpAddr),
    /// Down the DIAL link they came in on.
    Link(UnboundedSender<Bytes>),
}

/// One address handed to one client, and the secrets that go with it.
struct Assignment {
    passcode: Passcode,
    joincode: JoinCode,
    /// Ports currently bound on this address.
    binds: usize,
    /// When a port was last bound or unbound.
    touched: Instant,
    /// The way in for internet players, opened when the host asks for it.
    invite: Option<Invite>,
}

/// One internet-facing UDP port, and the players the host let in through it.
///
/// It lasts as long as the assignment that owns it.
struct Invite {
    port: u16,
    /// The players the host accepted who have sent something here.
    players: HashMap<PeerKey, Player>,
    /// Who the host has accepted or blocked, and who is waiting to be asked
    /// about.
    admission: Admission,
    /// True when the socket is IPv6 and reaches IPv4 players through mapped
    /// addresses.
    dual: bool,
    outgoing: UnboundedSender<(SocketAddr, Bytes)>,
}

/// Clients that joined from the internet
/// Information kept in the Assignment.
struct Player {
    /// The virtual address the host sees them at.
    virt: Ipv6Addr,
    /// Where they really are, which is what the host admitted or blocked.
    ip: IpAddr,
    /// When a datagram from them last arrived.
    heard: Instant,
}

/// Clients that joined from the internet
/// Information kept in the global NetworkState.
struct Joiner {
    /// The virtual address of the host this client joined for. A host
    /// may only communicate with its own players, so this is checked
    /// before anything is sent.
    host: Ipv6Addr,
    /// Where their datagrams go back to.
    peer: PeerReturn,
}

struct NetworkState {
    by_address: HashMap<Ipv6Addr, Assignment>,
    by_passcode: HashMap<Passcode, Ipv6Addr>,
    by_joincode: HashMap<JoinCode, Ipv6Addr>,
    /// Every virtual address handed to a player who came in by an open
    /// port. It is kept here rather than on the invite that issued it so
    /// that no two addresses on this proxy, host or player, are ever alike.
    joiners: HashMap<Ipv6Addr, Joiner>,
    /// The host behind each open port, by its port number, for DIAL.
    by_invite_port: HashMap<u16, Ipv6Addr>,
    routes: HashMap<RouteKey, UnboundedSender<Bytes>>,
}

impl NetworkState {
    /// An address that nobody holds, neither a client of this proxy nor a
    /// player who came in by an open port, so that no one can be mistaken for
    /// anyone else.
    fn free_address(&self) -> Ipv6Addr {
        loop {
            let address = random_address();
            if !self.by_address.contains_key(&address) && !self.joiners.contains_key(&address) {
                return address;
            }
        }
    }

    /// Forgets assignments that have had nothing bound for a day. Called
    /// whenever an address is handed out, so the table is bounded by how
    /// busy the proxy is rather than by how long it has been up.
    fn expire(&mut self) {
        let now = Instant::now();
        let stale: Vec<(Ipv6Addr, Passcode, JoinCode)> = self
            .by_address
            .iter()
            .filter(|(_, a)| a.binds == 0 && now.duration_since(a.touched) >= ASSIGNMENT_TTL)
            .map(|(address, a)| (*address, a.passcode.clone(), a.joincode))
            .collect();
        for (address, passcode, joincode) in stale {
            // Dropping the assignment closes any port it opened, so the
            // players on it go with it, and the addresses they were known by
            // can be handed out again.
            if let Some(invite) = self.by_address.remove(&address).and_then(|a| a.invite) {
                for player in invite.players.values() {
                    self.joiners.remove(&player.virt);
                }
                self.by_invite_port.remove(&invite.port);
            }
            self.by_passcode.remove(&passcode);
            self.by_joincode.remove(&joincode);
            log::info!("Assignment {} expired", address);
        }
    }
}

/// The private network shared by every client of this proxy.
///
/// A client is handed an address and a passcode, and binds ports on that
/// address. A datagram addressed to a bound port goes to whoever bound it;
/// anything else goes out to the internet through a translated socket, and
/// replies come back the same way.
pub struct Network {
    state: Mutex<NetworkState>,
    /// The addresses of the proxies in the group (invite.peer_proxies).
    peer_proxies: HashSet<IpAddr>,
}

impl Network {
    pub fn new() -> Self {
        let peer_proxies = Settings::get()
            .invite
            .as_ref()
            .map(|i| i.peer_proxies.iter().map(|ip| unmap(*ip)).collect())
            .unwrap_or_default();
        Self {
            state: Mutex::new(NetworkState {
                by_address: HashMap::new(),
                by_passcode: HashMap::new(),
                by_joincode: HashMap::new(),
                joiners: HashMap::new(),
                by_invite_port: HashMap::new(),
                routes: HashMap::new(),
            }),
            peer_proxies,
        }
    }

    /// Generates a fresh address, passcode, and join code for a web client.
    pub fn assign(&self) -> (Ipv6Addr, Passcode, JoinCode) {
        let mut guard = self.state.lock().unwrap();
        guard.expire();
        loop {
            let address = guard.free_address();
            let passcode = Passcode::new();
            let joincode = JoinCode::new();
            if guard.by_passcode.contains_key(&passcode)
                || guard.by_joincode.contains_key(&joincode)
            {
                continue;
            }
            guard.by_address.insert(
                address,
                Assignment {
                    passcode: passcode.clone(),
                    joincode,
                    binds: 0,
                    touched: Instant::now(),
                    invite: None,
                },
            );
            guard.by_passcode.insert(passcode.clone(), address);
            guard.by_joincode.insert(joincode, address);
            log::info!("Assigned {}", address);
            return (address, passcode, joincode);
        }
    }

    /// Opens the game of the host that was issued `code` to the internet.
    /// If it is already open, returns the existing port.
    /// If the port open fails, returns an error.
    pub fn open(self: &Arc<Self>, code: &JoinCode) -> anyhow::Result<u16> {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let address = *state
            .by_joincode
            .get(code)
            .context("Unknown or expired join code")?;
        let assignment = state
            .by_address
            .get_mut(&address)
            .context("Assignment is missing")?;
        if assignment.invite.is_none() {
            let (socket, port, dual) = open_invite_socket()?;
            let (outgoing_tx, outgoing_rx) = mpsc::unbounded_channel();
            tokio::spawn(invite_relay(self.clone(), address, socket, outgoing_rx));
            assignment.invite = Some(Invite {
                port,
                players: HashMap::new(),
                admission: Admission::new(),
                dual,
                outgoing: outgoing_tx,
            });
            state.by_invite_port.insert(port, address);
            log::info!("{} opened to the internet on UDP port {}", address, port);
        }
        Ok(assignment.invite.as_ref().unwrap().port)
    }

    /// Claims a port on the address the passcode was issued for.
    ///
    /// Fails if the assignment is gone, which is how a client finds out that
    /// it expired or that the proxy restarted, and its cue to ask for a new
    /// address.
    pub fn bind(
        self: &Arc<Self>,
        passcode: &Passcode,
        port: u16,
        relay: UnboundedSender<Bytes>,
    ) -> anyhow::Result<ProxyLease> {
        anyhow::ensure!(port != 0, "Cannot bind port 0");
        let key;
        {
            let mut guard = self.state.lock().unwrap();
            let state = &mut *guard;
            let address = *state
                .by_passcode
                .get(passcode)
                .context("Unknown or expired passcode")?;
            key = (address, port);
            anyhow::ensure!(
                !state.routes.contains_key(&key),
                "Port {} is already bound on {}",
                port,
                address
            );
            let assignment = state
                .by_address
                .get_mut(&address)
                .context("Assignment is missing")?;
            assignment.binds += 1;
            assignment.touched = Instant::now();
            state.routes.insert(key, relay.clone());
        }
        log::info!("Bound {} port {}", key.0, key.1);
        let (egress_tx, egress_rx) = mpsc::unbounded_channel();
        tokio::spawn(translate(key, egress_rx, relay));
        Ok(ProxyLease::new(BindHandler {
            network: self.clone(),
            key,
            egress: egress_tx,
        }))
    }

    fn unbind(&self, key: &RouteKey) {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        if state.routes.remove(key).is_none() {
            return;
        }
        if let Some(assignment) = state.by_address.get_mut(&key.0) {
            assignment.binds = assignment.binds.saturating_sub(1);
            assignment.touched = Instant::now();
        }
    }

    /// Hands one datagram to whoever bound the address it is addressed to.
    /// A datagram with nowhere to go is dropped, as any other UDP datagram
    /// sent to nobody would be.
    fn deliver(&self, from: RouteKey, to: RouteKey, data: Bytes) -> anyhow::Result<()> {
        let out = Frame::new(from.0, from.1, data).encode()?;
        let guard = self.state.lock().unwrap();
        if let Some(relay) = guard.routes.get(&to) {
            // A relay that has gone away belongs to a client on its way out.
            // Its own lease removes the route.
            let _ = relay.send(out);
        }
        Ok(())
    }

    /// The open port of the host that was issued `code`.
    fn invite_for<'a>(
        state: &'a mut NetworkState,
        code: &JoinCode,
    ) -> anyhow::Result<&'a mut Invite> {
        let address = *state
            .by_joincode
            .get(code)
            .context("Unknown or expired join code")?;
        state
            .by_address
            .get_mut(&address)
            .and_then(|a| a.invite.as_mut())
            .context("Not open to the internet")
    }

    /// The join requests waiting for the host that was issued `code`, oldest
    /// first, and how many sources it has blocked.
    pub fn join_requests(&self, code: &JoinCode) -> anyhow::Result<(usize, Vec<JoinRequest>)> {
        let mut guard = self.state.lock().unwrap();
        let invite = Self::invite_for(&mut guard, code)?;
        let requests = invite.admission.pending(Instant::now());
        Ok((invite.admission.blocked_count(), requests))
    }

    /// Settles one join request. Returns false if it is no longer waiting.
    pub fn join_decide(
        &self,
        code: &JoinCode,
        id: u64,
        decision: Decision,
    ) -> anyhow::Result<bool> {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let address = *state
            .by_joincode
            .get(code)
            .context("Unknown or expired join code")?;
        let invite = state
            .by_address
            .get_mut(&address)
            .and_then(|a| a.invite.as_mut())
            .context("Not open to the internet")?;
        let request = match invite.admission.decide(id, decision, Instant::now()) {
            Some(request) => request,
            None => return Ok(false),
        };
        log::info!(
            "Port {} for {}: host chose {:?} for '{}' from {}",
            invite.port,
            address,
            decision,
            request.name,
            request.ip
        );
        if decision == Decision::Block {
            // Anyone already let in from what was just blocked is cut off,
            // and the addresses they were seen at are given up.
            let source = super::admission::Source::of(request.ip);
            let joiners = &mut state.joiners;
            invite.players.retain(|_, player| {
                if source.contains(&player.ip) {
                    joiners.remove(&player.virt);
                    false
                } else {
                    true
                }
            });
        }
        Ok(true)
    }

    /// Lifts every block on the open port of the host that was issued `code`.
    pub fn join_unblock(&self, code: &JoinCode) -> anyhow::Result<()> {
        let mut guard = self.state.lock().unwrap();
        let invite = Self::invite_for(&mut guard, code)?;
        invite.admission.clear_blocked();
        log::info!("Port {}: host cleared its blocks", invite.port);
        Ok(())
    }

    /// Hands one datagram that arrived on `address`'s open port to the host.
    ///
    /// Anything from another proxy in the group is dropped: a proxy relays
    /// for browser players, who would all be seen at the proxy's address.
    /// Browser players reach an open port with DIAL instead.
    fn deliver_invite(&self, address: Ipv6Addr, peer: SocketAddr, data: Bytes) {
        let ip = unmap(peer.ip());
        if self.peer_proxies.contains(&ip) {
            if parse_init_name(&data).is_some() {
                log::info!(
                    "Open port for {}: refusing a join relayed by proxy {}",
                    address,
                    ip
                );
            }
            return;
        }
        self.admit(
            address,
            PeerKey::Udp(ip),
            ip,
            peer.port(),
            &PeerReturn::Udp(ip),
            data,
        );
    }

    /// Hands one datagram from a player to the host whose open port they
    /// came in by, if the host has accepted them. Someone not seen before is
    /// given a virtual address to be known by.
    ///
    /// `ip` is where the player really is, and is what the host accepts or
    /// blocks. `port` is the port the host sees them at, which is what a
    /// reply comes back addressed to.
    fn admit(
        &self,
        address: Ipv6Addr,
        key: PeerKey,
        ip: IpAddr,
        port: u16,
        ret: &PeerReturn,
        data: Bytes,
    ) {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let known = match state
            .by_address
            .get_mut(&address)
            .and_then(|a| a.invite.as_mut())
        {
            Some(invite) => match invite.admission.check(ip, &data, Instant::now()) {
                Verdict::Admit => invite.players.contains_key(&key),
                Verdict::Drop => return,
                Verdict::Requested(id) => {
                    log::info!(
                        "Port {} for {}: join request {} from {} ({:?})",
                        invite.port,
                        address,
                        id,
                        ip,
                        key
                    );
                    return;
                }
            },
            None => return,
        };
        // Picked before the invite is borrowed, since choosing an address
        // means reading the tables it has to stay clear of.
        let fresh = if known {
            None
        } else {
            Some(state.free_address())
        };
        let invite = state
            .by_address
            .get_mut(&address)
            .and_then(|a| a.invite.as_mut())
            .unwrap();
        let invite_port = invite.port;
        let from = match invite.players.get_mut(&key) {
            Some(player) => {
                player.heard = Instant::now();
                player.virt
            }
            None => {
                // The host is never told where a player really is, so each
                // one is given an address on the virtual network to be seen
                // at, exactly like a client of this proxy.
                let virt = fresh.unwrap();
                invite.players.insert(
                    key,
                    Player {
                        virt,
                        ip,
                        heard: Instant::now(),
                    },
                );
                state.joiners.insert(
                    virt,
                    Joiner {
                        host: address,
                        peer: ret.clone(),
                    },
                );
                log::info!(
                    "Port {} for {} admits {} ({:?}) as {}",
                    invite_port,
                    address,
                    ip,
                    key,
                    virt
                );
                virt
            }
        };
        // The host is shown the address the player was given, and never the
        // one they are really at.
        let out = match Frame::new(from, port, data).encode() {
            Ok(out) => out,
            Err(err) => {
                log::info!("Dropping datagram from {}: {}", ip, err);
                return;
            }
        };
        match state.routes.get(&(address, LUANTI_PORT)) {
            Some(relay) => {
                let _ = relay.send(out);
            }
            // The host is connected, since the assignment is still here, but
            // is not hosting a game right now.
            None => log::info!(
                "Port {} for {} has nothing bound on {}",
                invite_port,
                address,
                LUANTI_PORT
            ),
        }
    }

    /// Attaches a link from a browser player at `ip` to the game open on
    /// public UDP port `port`, as though they had come in over UDP from
    /// where they really are. Datagrams on the link are the player's own,
    /// with no frame around them, and the host's replies come back the same
    /// way.
    pub fn dial(
        self: &Arc<Self>,
        port: u16,
        ip: IpAddr,
        relay: UnboundedSender<Bytes>,
    ) -> anyhow::Result<ProxyLease> {
        let ip = unmap(ip);
        let address = *self
            .state
            .lock()
            .unwrap()
            .by_invite_port
            .get(&port)
            .context("Nothing is open on that port")?;
        let link = NEXT_LINK.fetch_add(1, Ordering::Relaxed);
        let peer_port = rand::rngs::ThreadRng::default().random_range(DIAL_PORTS.clone());
        log::info!(
            "Port {} for {}: link {} dialed from {}",
            port,
            address,
            link,
            ip
        );
        Ok(ProxyLease::new(DialHandler {
            network: self.clone(),
            address,
            link,
            ip,
            peer_port,
            ret: PeerReturn::Link(relay),
        }))
    }

    /// Forgets the player who came in on DIAL link `link`, when it closes.
    fn undial(&self, address: Ipv6Addr, link: u64) {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let invite = match state
            .by_address
            .get_mut(&address)
            .and_then(|a| a.invite.as_mut())
        {
            Some(invite) => invite,
            None => return,
        };
        if let Some(player) = invite.players.remove(&PeerKey::Link(link)) {
            state.joiners.remove(&player.virt);
            log::info!(
                "Port {} for {}: link {} closed ({})",
                invite.port,
                address,
                link,
                player.virt
            );
        }
    }

    /// Forgets the players on `address`'s open port who have sent nothing
    /// for a while, and gives up the virtual addresses they were seen at. A
    /// player who comes back is admitted again, under a new address.
    fn expire_players(&self, address: Ipv6Addr) {
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;
        let invite = match state
            .by_address
            .get_mut(&address)
            .and_then(|a| a.invite.as_mut())
        {
            Some(invite) => invite,
            None => return,
        };
        let now = Instant::now();
        invite.admission.expire(now);
        let port = invite.port;
        let joiners = &mut state.joiners;
        invite.players.retain(|key, player| {
            if now.duration_since(player.heard) < PLAYER_IDLE {
                return true;
            }
            joiners.remove(&player.virt);
            log::info!(
                "Port {} for {} forgets idle {} ({:?}, {})",
                port,
                address,
                player.ip,
                key,
                player.virt
            );
            false
        });
    }

    /// Sends one datagram out an open port, when it is addressed to a
    /// player who came in by the host's own port. Returns false when the
    /// address belongs to somebody else, so that the datagram takes the
    /// ordinary way through the virtual network.
    fn invite_send(&self, address: &Ipv6Addr, virt: Ipv6Addr, port: u16, data: &Bytes) -> bool {
        let guard = self.state.lock().unwrap();
        let joiner = match guard.joiners.get(&virt) {
            Some(joiner) if joiner.host == *address => joiner,
            _ => return false,
        };
        let invite = match guard
            .by_address
            .get(address)
            .and_then(|a| a.invite.as_ref())
        {
            Some(invite) => invite,
            None => return false,
        };
        let peer = match &joiner.peer {
            PeerReturn::Udp(peer) => *peer,
            PeerReturn::Link(link) => {
                // A link that has gone away belongs to a player on their way
                // out, and its own lease forgets them. An empty message would
                // be taken for the end of the lease, and no Luanti datagram
                // is empty anyway.
                if !data.is_empty() {
                    let _ = link.send(data.clone());
                }
                return true;
            }
        };
        // A dual stack socket reaches an IPv4 player through the mapped
        // form of their address.
        let ip = match (invite.dual, peer) {
            (true, IpAddr::V4(v4)) => IpAddr::V6(v4.to_ipv6_mapped()),
            _ => peer,
        };
        invite
            .outgoing
            .send((SocketAddr::new(ip, port), data.clone()))
            .is_ok()
    }
}

/// An address in the one form it is remembered in, so that a player seen as
/// ::ffff:1.2.3.4 on a dual stack socket is the same player seen as 1.2.3.4
/// on an IPv4 socket.
fn unmap(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// Opens one internet-facing UDP socket for a game opened to the internet.
fn open_invite_socket() -> anyhow::Result<(UdpSocket, u16, bool)> {
    let (first, last) = match Settings::get().invite.as_ref().and_then(|i| i.port_range) {
        Some((first, last)) => {
            anyhow::ensure!(first != 0 && first <= last, "invite port_range is empty");
            (first, last)
        }
        None => (0, 0),
    };
    let count = (last - first) as u32 + 1;
    // Starting somewhere random spreads open ports over the range, so a port
    // just given up is not immediately handed to somebody else.
    let start = rand::rngs::ThreadRng::default().random_range(0..count);
    let mut last_err = None;
    for i in 0..count {
        let port = first + ((start + i) % count) as u16;
        match bind_invite_port(port) {
            Ok(opened) => return Ok(opened),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err
        .unwrap()
        .context("No port could be opened to the internet"))
}

/// Binds one UDP port on every interface. IPv6 is tried first, which on a
/// dual stack host takes IPv4 players too, as mapped addresses; a host
/// without IPv6 falls back to IPv4 alone.
fn bind_invite_port(port: u16) -> anyhow::Result<(UdpSocket, u16, bool)> {
    let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    let (socket, dual) = match std::net::UdpSocket::bind(v6) {
        Ok(socket) => (socket, true),
        Err(_) => (std::net::UdpSocket::bind(v4)?, false),
    };
    socket.set_nonblocking(true)?;
    let port = socket.local_addr()?.port();
    Ok((UdpSocket::from_std(socket)?, port, dual))
}

/// Carries one open port's traffic between desktop/mobile players and the
/// browser hosting the game. Idle remote addresses are timed out here.
/// The task ends when the assignment that owns the port goes away and the
/// channel closes.
async fn invite_relay(
    network: Arc<Network>,
    address: Ipv6Addr,
    socket: UdpSocket,
    mut outgoing: mpsc::UnboundedReceiver<(SocketAddr, Bytes)>,
) {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut sweep = tokio::time::interval(PLAYER_SWEEP);
    loop {
        tokio::select! {
            _ = sweep.tick() => {
                network.expire_players(address);
            },
            out = outgoing.recv() => {
                let (peer, data) = match out {
                    Some(out) => out,
                    // The assignment expired.
                    None => return,
                };
                if let Err(err) = socket.send_to(&data, peer).await {
                    log::info!("Invite for {} send to {} failed: {}", address, peer, err);
                }
            },
            received = socket.recv_from(&mut buf) => {
                let (len, peer) = match received {
                    Ok(received) => received,
                    Err(err) => {
                        log::info!("Invite for {} read failed: {}", address, err);
                        continue;
                    }
                };
                network.deliver_invite(address, peer, Bytes::copy_from_slice(&buf[..len]));
            },
        }
    }
}

/// Carries one bound port's traffic to and from the open internet.
///
/// One socket per family serves every peer, so a client keeps the same
/// source port whoever it talks to. The task ends when the lease that owns
/// it is dropped and the channel closes.
async fn translate(
    bound: RouteKey,
    mut outgoing: mpsc::UnboundedReceiver<(SocketAddr, Bytes)>,
    relay: UnboundedSender<Bytes>,
) {
    let mut v4: Option<UdpSocket> = None;
    let mut v6: Option<UdpSocket> = None;
    let mut buf4 = vec![0u8; MAX_DATAGRAM];
    let mut buf6 = vec![0u8; MAX_DATAGRAM];
    loop {
        tokio::select! {
            out = outgoing.recv() => {
                let (peer, data) = match out {
                    Some(out) => out,
                    // The lease was dropped.
                    None => return,
                };
                let socket = if peer.is_ipv4() { &mut v4 } else { &mut v6 };
                if socket.is_none() {
                    let local = if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
                    match UdpSocket::bind(local).await {
                        Ok(opened) => *socket = Some(opened),
                        Err(err) => {
                            log::info!("{}:{} cannot reach {}: {}", bound.0, bound.1, peer, err);
                            continue;
                        }
                    }
                }
                if let Err(err) = socket.as_ref().unwrap().send_to(&data, peer).await {
                    log::info!("{}:{} send to {} failed: {}", bound.0, bound.1, peer, err);
                }
            },
            r = async { v4.as_ref().unwrap().recv_from(&mut buf4).await }, if v4.is_some() => {
                if !relay_reply(r, &buf4, &relay) {
                    return;
                }
            },
            r = async { v6.as_ref().unwrap().recv_from(&mut buf6).await }, if v6.is_some() => {
                if !relay_reply(r, &buf6, &relay) {
                    return;
                }
            },
        }
    }
}

/// Wraps one datagram from the internet as a frame for the client. Returns
/// false when the client is gone.
fn relay_reply(
    received: std::io::Result<(usize, SocketAddr)>,
    buf: &[u8],
    relay: &UnboundedSender<Bytes>,
) -> bool {
    let (len, peer) = match received {
        Ok(received) => received,
        Err(err) => {
            log::info!("Translated socket read failed: {}", err);
            return true;
        }
    };
    let frame = match Frame::to_peer(peer, Bytes::copy_from_slice(&buf[..len])).encode() {
        Ok(frame) => frame,
        Err(err) => {
            log::info!("Dropping datagram from {}: {}", peer, err);
            return true;
        }
    };
    relay.send(frame).is_ok()
}

/// An active claim on one port. Dropping it releases the port and stops the
/// translation task.
struct BindHandler {
    network: Arc<Network>,
    key: RouteKey,
    egress: mpsc::UnboundedSender<(SocketAddr, Bytes)>,
}

impl LeaseHandler for BindHandler {
    fn send(&self, data: Bytes) -> anyhow::Result<()> {
        let frame = Frame::decode(data).context("Bad frame from client")?;
        let peer = frame.peer();
        if let IpAddr::V6(v6) = peer.ip() {
            if is_network_address(&v6) {
                // A desktop player on an open port is seen at an address in
                // this same range, so only the joiner table tells the two
                // apart. Their reply has to leave by the port they are
                // talking to, rather than by a translated one.
                if self.key.1 == LUANTI_PORT
                    && self
                        .network
                        .invite_send(&self.key.0, v6, peer.port(), &frame.data)
                {
                    return Ok(());
                }
                return self
                    .network
                    .deliver(self.key, (v6, peer.port()), frame.data);
            }
        }
        self.egress.send((peer, frame.data))?;
        Ok(())
    }

    fn close(&self) -> anyhow::Result<()> {
        self.network.unbind(&self.key);
        Ok(())
    }

    fn is_live(&self) -> bool {
        // A bound port stays live until its client goes away, which drops
        // the lease.
        true
    }
}

/// A browser player's link to a game opened to the internet. Dropping it
/// forgets the player.
struct DialHandler {
    network: Arc<Network>,
    /// The host whose open port was dialed.
    address: Ipv6Addr,
    link: u64,
    /// Where the player really is.
    ip: IpAddr,
    /// The port the host sees them at.
    peer_port: u16,
    ret: PeerReturn,
}

impl LeaseHandler for DialHandler {
    fn send(&self, data: Bytes) -> anyhow::Result<()> {
        if data.len() > MAX_DATAGRAM {
            // Nothing this large would have made it through the open port
            // either.
            return Ok(());
        }
        self.network.admit(
            self.address,
            PeerKey::Link(self.link),
            self.ip,
            self.peer_port,
            &self.ret,
            data,
        );
        Ok(())
    }

    fn close(&self) -> anyhow::Result<()> {
        self.network.undial(self.address, self.link);
        Ok(())
    }

    fn is_live(&self) -> bool {
        // Live until the player goes away, which drops the lease.
        true
    }
}
