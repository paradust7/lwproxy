use std::collections::HashMap;
use std::collections::HashSet;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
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

/// The virtual port an in-browser Luanti server listens on. It is where a
/// desktop player let in by a join code is put through to.
static LUANTI_PORT: u16 = 30000;

type RouteKey = (Ipv6Addr, u16);

/// One address handed to one client, and the secrets that go with it.
struct Assignment {
    passcode: Passcode,
    joincode: JoinCode,
    /// Ports currently bound on this address.
    binds: usize,
    /// When a port was last bound or unbound.
    touched: Instant,
    /// The way in for desktop players, opened the first time this
    /// assignment's join code is redeemed.
    invite: Option<Invite>,
}

/// One internet-facing UDP port, and the players allowed to use it.
///
/// Redeeming the join code is the only way an address gets into the
/// whitelist, so to everyone else the port is silent. It lasts as long as
/// the assignment that owns it.
struct Invite {
    port: u16,
    whitelist: HashSet<IpAddr>,
    /// True when the socket is IPv6 and reaches IPv4 players through mapped
    /// addresses.
    dual: bool,
    outgoing: UnboundedSender<(SocketAddr, Bytes)>,
}

struct NetworkState {
    by_address: HashMap<Ipv6Addr, Assignment>,
    by_passcode: HashMap<Passcode, Ipv6Addr>,
    by_joincode: HashMap<JoinCode, Ipv6Addr>,
    routes: HashMap<RouteKey, UnboundedSender<Bytes>>,
}

impl NetworkState {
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
            // Dropping the assignment closes any invite port it opened,
            // which is what takes the whitelist with it.
            self.by_address.remove(&address);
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
}

impl Network {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(NetworkState {
                by_address: HashMap::new(),
                by_passcode: HashMap::new(),
                by_joincode: HashMap::new(),
                routes: HashMap::new(),
            }),
        }
    }

    /// Hands out a fresh address, the passcode that goes with it, and the
    /// join code that invites a desktop player in. Only the proxy chooses
    /// addresses, so a client cannot claim one it was not given.
    pub fn assign(&self) -> (Ipv6Addr, Passcode, JoinCode) {
        let mut guard = self.state.lock().unwrap();
        guard.expire();
        loop {
            let address = random_address();
            let passcode = Passcode::new();
            let joincode = JoinCode::new();
            if guard.by_address.contains_key(&address)
                || guard.by_passcode.contains_key(&passcode)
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

    /// Lets `peer` through to the host that handed out `code`, and says
    /// which internet-facing UDP port to reach it on.
    ///
    /// The port is opened here rather than when the address was assigned:
    /// most clients never host anything, and a port held open for each of
    /// them would be a port wasted.
    pub fn join(self: &Arc<Self>, code: &JoinCode, peer: IpAddr) -> anyhow::Result<u16> {
        let peer = unmap(peer);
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
                whitelist: HashSet::new(),
                dual,
                outgoing: outgoing_tx,
            });
            log::info!("Invite for {} opened on UDP port {}", address, port);
        }
        let invite = assignment.invite.as_mut().unwrap();
        if invite.whitelist.insert(peer) {
            log::info!(
                "Invite for {} on port {} admits {}",
                address,
                invite.port,
                peer
            );
        }
        Ok(invite.port)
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

    /// Hands one datagram from a player who was let in to the host that
    /// invited them. Anything from anywhere else is dropped, which is what
    /// this port looks like to the internet at large.
    fn deliver_invite(&self, address: Ipv6Addr, peer: SocketAddr, data: Bytes) {
        let guard = self.state.lock().unwrap();
        let allowed = guard
            .by_address
            .get(&address)
            .and_then(|a| a.invite.as_ref())
            .is_some_and(|i| i.whitelist.contains(&unmap(peer.ip())));
        if !allowed {
            return;
        }
        let out = match Frame::to_peer(peer, data).encode() {
            Ok(out) => out,
            Err(err) => {
                log::info!("Dropping datagram from {}: {}", peer, err);
                return;
            }
        };
        if let Some(relay) = guard.routes.get(&(address, LUANTI_PORT)) {
            let _ = relay.send(out);
        }
    }

    /// Sends one datagram out an invite port, when `peer` is a player who
    /// was let in through the host's join code. Returns false when it is
    /// not, so the datagram takes the ordinary way out to the internet.
    fn invite_send(&self, address: &Ipv6Addr, peer: SocketAddr, data: &Bytes) -> bool {
        let guard = self.state.lock().unwrap();
        let invite = match guard
            .by_address
            .get(address)
            .and_then(|a| a.invite.as_ref())
        {
            Some(invite) => invite,
            None => return false,
        };
        if !invite.whitelist.contains(&unmap(peer.ip())) {
            return false;
        }
        // A dual stack socket reaches an IPv4 player through the mapped
        // form of their address.
        let peer = match (invite.dual, peer.ip()) {
            (true, IpAddr::V4(v4)) => SocketAddr::new(IpAddr::V6(v4.to_ipv6_mapped()), peer.port()),
            _ => peer,
        };
        invite.outgoing.send((peer, data.clone())).is_ok()
    }
}

/// An address in the one form it is remembered in, so that a player seen as
/// ::ffff:1.2.3.4 on a dual stack socket is the same player seen as 1.2.3.4
/// on the connection that redeemed the join code.
fn unmap(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// Opens one internet-facing UDP socket for an invite.
///
/// The port has to be one a desktop player can actually reach, so it is
/// taken from the configured range, which is what gets opened in the
/// firewall. With no range configured the operating system picks.
fn open_invite_socket() -> anyhow::Result<(UdpSocket, u16, bool)> {
    let (first, last) = match Settings::get().invite.as_ref() {
        Some(invite) => {
            let (first, last) = invite.port_range;
            anyhow::ensure!(first != 0 && first <= last, "invite port_range is empty");
            (first, last)
        }
        None => (0, 0),
    };
    let count = (last - first) as u32 + 1;
    // Starting somewhere random spreads invites over the range, so a port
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
    Err(last_err.unwrap().context("No invite port could be opened"))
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

/// Carries one invite port's traffic between the desktop players who were
/// let in and the browser hosting the game. The task ends when the
/// assignment that owns the invite goes away and the channel closes.
async fn invite_relay(
    network: Arc<Network>,
    address: Ipv6Addr,
    socket: UdpSocket,
    mut outgoing: mpsc::UnboundedReceiver<(SocketAddr, Bytes)>,
) {
    let mut buf = vec![0u8; MAX_DATAGRAM];
    loop {
        tokio::select! {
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
                return self
                    .network
                    .deliver(self.key, (v6, peer.port()), frame.data);
            }
        }
        // A reply to a desktop player who was let in by a join code has to
        // leave by the port they are talking to, not by a translated one.
        if self.key.1 == LUANTI_PORT && self.network.invite_send(&self.key.0, peer, &frame.data) {
            return Ok(());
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
