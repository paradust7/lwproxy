//! Who may reach a game that was opened to the internet.
//!
//! Nobody gets through an open port until the host says so. The first thing
//! a Luanti client sends that carries a name is TOSERVER_INIT; when one
//! arrives from somewhere the host has not decided on, a join request is
//! raised for the host to accept, ignore, or block. Until then, everything
//! from that source is dropped, so to a scanner the port looks closed.
//!
//! IPv4 sources are handled one address at a time. IPv6 sources are grouped
//! by /48, since one person can easily hold a whole /48: a request covers the
//! /48 it came from and a block shuts out all of it, but an accept admits
//! only the one address it was raised for.
//!
//! Everything here lives only as long as the open port it belongs to, so a
//! new address assignment starts with a clean slate.

use std::collections::HashMap;
use std::collections::HashSet;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::time::Duration;
use std::time::Instant;

/// How long a request waits for the host before it is forgotten, after which
/// the same source may ask again.
pub static REQUEST_TTL: Duration = Duration::from_secs(10 * 60);

/// How long a source the host ignored is kept quiet. Luanti resends
/// TOSERVER_INIT every 1.5 seconds while it tries to connect, so without this
/// an ignored request would come straight back.
pub static IGNORE_COOLDOWN: Duration = Duration::from_secs(60);

/// Most requests one host can have waiting at once. Anything beyond this is
/// dropped, so that someone with many addresses cannot bury the host.
pub static MAX_PENDING: usize = 20;

/// Luanti's low level protocol: every datagram starts with this.
const PROTOCOL_ID: u32 = 0x4f457403;
/// protocol id (4) | peer id (2) | channel (1)
const BASE_HEADER_LEN: usize = 7;
const PACKET_TYPE_ORIGINAL: u8 = 1;
const PACKET_TYPE_RELIABLE: u8 = 3;
/// A client that has not been given a peer id yet uses this one.
const PEER_ID_INEXISTENT: u16 = 0;
const TOSERVER_INIT: u16 = 0x02;

/// The same limits Luanti puts on player names (PLAYERNAME_SIZE and
/// PLAYERNAME_ALLOWED_CHARS in player.h). A name that passes contains nothing
/// that could be taken for markup or split a command reply.
const PLAYERNAME_SIZE: usize = 20;

fn is_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// The player name from a TOSERVER_INIT datagram, or None if `data` is
/// anything else or the name is not one Luanti would allow.
///
/// TOSERVER_INIT is sent unreliably, before the client has a peer id:
///
///   protocol id (4) | peer id = 0 (2) | channel (1) | ORIGINAL (1) |
///   command = 0x0002 (2) | serialization version (1) | unused (2) |
///   min protocol (2) | max protocol (2) | name length (2) | name
///
/// The same packet wrapped as RELIABLE (with a sequence number) is accepted
/// too, in case a client ever sends it that way.
pub fn parse_init_name(data: &[u8]) -> Option<String> {
    if data.len() < BASE_HEADER_LEN + 1 {
        return None;
    }
    if u32::from_be_bytes(data[0..4].try_into().unwrap()) != PROTOCOL_ID {
        return None;
    }
    if u16::from_be_bytes(data[4..6].try_into().unwrap()) != PEER_ID_INEXISTENT {
        return None;
    }
    let mut rest = &data[BASE_HEADER_LEN..];
    if rest[0] == PACKET_TYPE_RELIABLE {
        // Sequence number (2), then the packet it carries.
        rest = rest.get(3..)?;
    }
    if rest.first() != Some(&PACKET_TYPE_ORIGINAL) {
        return None;
    }
    let rest = &rest[1..];
    // command (2) | ser_fmt (1) | unused (2) | proto min (2) | proto max (2)
    // | name length (2)
    if rest.len() < 11 {
        return None;
    }
    if u16::from_be_bytes([rest[0], rest[1]]) != TOSERVER_INIT {
        return None;
    }
    let name_len = u16::from_be_bytes([rest[9], rest[10]]) as usize;
    if name_len == 0 || name_len > PLAYERNAME_SIZE {
        return None;
    }
    let name = rest.get(11..11 + name_len)?;
    if !name.iter().all(|&b| is_name_char(b)) {
        return None;
    }
    // All ASCII, so this cannot fail.
    String::from_utf8(name.to_vec()).ok()
}

/// What requests and blocks are keyed by: one IPv4 address, or one IPv6 /48.
#[derive(Hash, PartialEq, Eq, Clone, Copy, Debug)]
pub enum Source {
    V4(Ipv4Addr),
    /// The first three groups of the address.
    V6Net([u16; 3]),
}

impl Source {
    /// `ip` must already be unmapped, so that an IPv4 player is never
    /// mistaken for an IPv6 one.
    pub fn of(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => Source::V4(v4),
            IpAddr::V6(v6) => {
                let s = v6.segments();
                Source::V6Net([s[0], s[1], s[2]])
            }
        }
    }

    pub fn contains(&self, ip: &IpAddr) -> bool {
        Source::of(*ip) == *self
    }
}

/// How `ip` is shown to the host. Enough to tell one network from another,
/// not enough to find anyone: "A.B.*.*" for IPv4, the first 32 bits as
/// "abcd:ef01:..." for IPv6.
pub fn mask(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            format!("{}.{}.*.*", o[0], o[1])
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:...", s[0], s[1])
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decision {
    Accept,
    Ignore,
    Block,
}

impl Decision {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        match text {
            "ACCEPT" => Ok(Decision::Accept),
            "IGNORE" => Ok(Decision::Ignore),
            "BLOCK" => Ok(Decision::Block),
            _ => anyhow::bail!("Unknown decision"),
        }
    }
}

/// Someone asking to join, waiting for the host.
#[derive(Clone, Debug)]
pub struct JoinRequest {
    pub id: u64,
    /// Checked by parse_init_name(), so it is safe to show and to send.
    pub name: String,
    /// The address the request came from. Never shown to the host; an
    /// accept admits exactly this address.
    pub ip: IpAddr,
    created: Instant,
}

impl JoinRequest {
    pub fn masked(&self) -> String {
        mask(self.ip)
    }
}

/// What to do with one datagram.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The host accepted this address. Deliver it.
    Admit,
    /// Drop it.
    Drop,
    /// Drop it, and a new request was raised for the host.
    Requested(u64),
}

/// The admission state of one open port.
pub struct Admission {
    accepted: HashSet<IpAddr>,
    blocked: HashSet<Source>,
    /// Sources the host ignored, and when they may ask again.
    ignored: HashMap<Source, Instant>,
    pending: HashMap<Source, JoinRequest>,
    next_id: u64,
}

impl Admission {
    pub fn new() -> Self {
        Self {
            accepted: HashSet::new(),
            blocked: HashSet::new(),
            ignored: HashMap::new(),
            pending: HashMap::new(),
            next_id: 1,
        }
    }

    /// Decides what happens to one datagram from `ip` (already unmapped),
    /// raising a request if it is a TOSERVER_INIT from somewhere new.
    pub fn check(&mut self, ip: IpAddr, data: &[u8], now: Instant) -> Verdict {
        let source = Source::of(ip);
        if self.blocked.contains(&source) {
            return Verdict::Drop;
        }
        if self.accepted.contains(&ip) {
            return Verdict::Admit;
        }
        if let Some(&until) = self.ignored.get(&source) {
            if now < until {
                return Verdict::Drop;
            }
            self.ignored.remove(&source);
        }
        if let Some(request) = self.pending.get(&source) {
            // Already asked. Repeats are not queued again.
            if now.duration_since(request.created) < REQUEST_TTL {
                return Verdict::Drop;
            }
            self.pending.remove(&source);
        }
        let name = match parse_init_name(data) {
            Some(name) => name,
            None => return Verdict::Drop,
        };
        if self.pending.len() >= MAX_PENDING {
            self.expire(now);
            if self.pending.len() >= MAX_PENDING {
                return Verdict::Drop;
            }
        }
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(
            source,
            JoinRequest {
                id,
                name,
                ip,
                created: now,
            },
        );
        Verdict::Requested(id)
    }

    /// Forgets requests nobody answered and ignores that have run out.
    pub fn expire(&mut self, now: Instant) {
        self.pending
            .retain(|_, r| now.duration_since(r.created) < REQUEST_TTL);
        self.ignored.retain(|_, &mut until| now < until);
    }

    /// The requests waiting for the host, oldest first.
    pub fn pending(&mut self, now: Instant) -> Vec<JoinRequest> {
        self.expire(now);
        let mut requests: Vec<JoinRequest> = self.pending.values().cloned().collect();
        requests.sort_by_key(|r| r.id);
        requests
    }

    pub fn blocked_count(&self) -> usize {
        self.blocked.len()
    }

    /// Settles request `id`. Returns the request, or None if it is no longer
    /// waiting (already decided, or expired).
    pub fn decide(&mut self, id: u64, decision: Decision, now: Instant) -> Option<JoinRequest> {
        let source = *self.pending.iter().find(|(_, r)| r.id == id)?.0;
        let request = self.pending.remove(&source).unwrap();
        match decision {
            Decision::Accept => {
                self.accepted.insert(request.ip);
            }
            Decision::Ignore => {
                self.ignored.insert(source, now + IGNORE_COOLDOWN);
            }
            Decision::Block => {
                self.blocked.insert(source);
                self.ignored.remove(&source);
                // A block wins over anything accepted earlier in the same
                // place.
                self.accepted.retain(|ip| !source.contains(ip));
            }
        }
        Some(request)
    }

    /// Lifts every block. Nothing that was blocked is admitted by this; it
    /// can only ask again.
    pub fn clear_blocked(&mut self) {
        self.blocked.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    fn init_packet(name: &[u8], reliable: bool) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&PROTOCOL_ID.to_be_bytes());
        p.extend_from_slice(&0u16.to_be_bytes());
        p.push(1);
        if reliable {
            p.push(PACKET_TYPE_RELIABLE);
            p.extend_from_slice(&65500u16.to_be_bytes());
        }
        p.push(PACKET_TYPE_ORIGINAL);
        p.extend_from_slice(&TOSERVER_INIT.to_be_bytes());
        p.push(29);
        p.extend_from_slice(&0u16.to_be_bytes());
        p.extend_from_slice(&37u16.to_be_bytes());
        p.extend_from_slice(&48u16.to_be_bytes());
        p.extend_from_slice(&(name.len() as u16).to_be_bytes());
        p.extend_from_slice(name);
        p
    }

    fn v4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse().unwrap())
    }

    fn v6(s: &str) -> IpAddr {
        IpAddr::V6(s.parse::<Ipv6Addr>().unwrap())
    }

    #[test]
    fn parses_init() {
        assert_eq!(
            parse_init_name(&init_packet(b"Player_1-x", false)).as_deref(),
            Some("Player_1-x")
        );
        assert_eq!(
            parse_init_name(&init_packet(b"bob", true)).as_deref(),
            Some("bob")
        );
    }

    #[test]
    fn rejects_bad_names() {
        for name in [
            &b""[..],
            b"<script>",
            b"a b",
            b"o'neil",
            b"\"x\"",
            b"abcdefghijklmnopqrstu",
            "\u{e9}".as_bytes(),
        ] {
            assert_eq!(parse_init_name(&init_packet(name, false)), None);
        }
        // 20 characters is the most allowed.
        assert!(parse_init_name(&init_packet(b"abcdefghijklmnopqrst", false)).is_some());
    }

    #[test]
    fn rejects_other_packets() {
        let mut p = init_packet(b"bob", false);
        p[0] ^= 1;
        assert_eq!(parse_init_name(&p), None);
        // Has a peer id already.
        let mut p = init_packet(b"bob", false);
        p[5] = 7;
        assert_eq!(parse_init_name(&p), None);
        // Some other command.
        let mut p = init_packet(b"bob", false);
        p[9] = 0x11;
        assert_eq!(parse_init_name(&p), None);
        // Name runs off the end.
        let p = init_packet(b"bob", false);
        assert_eq!(parse_init_name(&p[..p.len() - 1]), None);
        assert_eq!(parse_init_name(&[]), None);
        assert_eq!(parse_init_name(&p[..12]), None);
    }

    #[test]
    fn masks() {
        assert_eq!(mask(v4("203.0.113.9")), "203.0.*.*");
        assert_eq!(mask(v6("2001:db8:1:2::5")), "2001:db8:...");
        assert_eq!(mask(v6("2001:0:ab::")), "2001:0:...");
    }

    #[test]
    fn requests_once_per_source() {
        let mut a = Admission::new();
        let now = Instant::now();
        let init = init_packet(b"bob", false);
        assert_eq!(a.check(v4("1.2.3.4"), b"junk", now), Verdict::Drop);
        assert_eq!(a.check(v4("1.2.3.4"), &init, now), Verdict::Requested(1));
        assert_eq!(a.check(v4("1.2.3.4"), &init, now), Verdict::Drop);
        assert_eq!(a.check(v4("1.2.3.5"), &init, now), Verdict::Requested(2));
        // Same /48, different address: still the one request.
        assert_eq!(
            a.check(v6("2001:db8:1::1"), &init, now),
            Verdict::Requested(3)
        );
        assert_eq!(a.check(v6("2001:db8:1:ffff::2"), &init, now), Verdict::Drop);
        assert_eq!(
            a.check(v6("2001:db8:2::1"), &init, now),
            Verdict::Requested(4)
        );
        assert_eq!(a.pending(now).len(), 4);
    }

    #[test]
    fn accept_is_exact() {
        let mut a = Admission::new();
        let now = Instant::now();
        let init = init_packet(b"bob", false);
        let ip = v6("2001:db8:1::1");
        let Verdict::Requested(id) = a.check(ip, &init, now) else {
            panic!()
        };
        assert!(a.decide(id, Decision::Accept, now).is_some());
        assert!(a.decide(id, Decision::Accept, now).is_none());
        assert_eq!(a.check(ip, b"anything", now), Verdict::Admit);
        // Another address in the same /48 has to ask for itself.
        assert_eq!(a.check(v6("2001:db8:1::2"), b"x", now), Verdict::Drop);
        assert!(matches!(
            a.check(v6("2001:db8:1::2"), &init, now),
            Verdict::Requested(_)
        ));
    }

    #[test]
    fn ignore_cools_down() {
        let mut a = Admission::new();
        let now = Instant::now();
        let init = init_packet(b"bob", false);
        let ip = v4("1.2.3.4");
        let Verdict::Requested(id) = a.check(ip, &init, now) else {
            panic!()
        };
        a.decide(id, Decision::Ignore, now).unwrap();
        assert_eq!(
            a.check(ip, &init, now + Duration::from_secs(59)),
            Verdict::Drop
        );
        assert!(matches!(
            a.check(ip, &init, now + IGNORE_COOLDOWN),
            Verdict::Requested(_)
        ));
    }

    #[test]
    fn block_covers_slash48() {
        let mut a = Admission::new();
        let now = Instant::now();
        let init = init_packet(b"bob", false);
        let first = v6("2001:db8:1::1");
        let Verdict::Requested(id) = a.check(first, &init, now) else {
            panic!()
        };
        a.decide(id, Decision::Accept, now).unwrap();
        let Verdict::Requested(id) = a.check(v6("2001:db8:1::2"), &init, now) else {
            panic!()
        };
        a.decide(id, Decision::Block, now).unwrap();
        assert_eq!(a.blocked_count(), 1);
        // The block takes back the earlier accept in the same /48.
        assert_eq!(a.check(first, b"x", now), Verdict::Drop);
        assert_eq!(a.check(v6("2001:db8:1:9::9"), &init, now), Verdict::Drop);
        assert!(matches!(
            a.check(v6("2001:db8:2::1"), &init, now),
            Verdict::Requested(_)
        ));
        a.clear_blocked();
        assert_eq!(a.blocked_count(), 0);
        assert!(matches!(a.check(first, &init, now), Verdict::Requested(_)));
    }

    #[test]
    fn pending_is_bounded_and_expires() {
        let mut a = Admission::new();
        let now = Instant::now();
        let init = init_packet(b"bob", false);
        for i in 0..MAX_PENDING {
            let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, i as u8));
            assert!(matches!(a.check(ip, &init, now), Verdict::Requested(_)));
        }
        let extra = v4("10.0.1.1");
        assert_eq!(a.check(extra, &init, now), Verdict::Drop);
        let later = now + REQUEST_TTL;
        assert!(matches!(
            a.check(extra, &init, later),
            Verdict::Requested(_)
        ));
        assert_eq!(a.pending(later).len(), 1);
    }
}
