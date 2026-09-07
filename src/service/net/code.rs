use std::fmt;
use std::net::Ipv6Addr;

use rand::Rng;

/// Characters a passcode is made of.
const PASSCODE_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Length of a passcode, in characters.
pub const PASSCODE_LEN: usize = 16;

/// The first group of every address on the private network.
const PREFIX: u16 = 0xfd00;

/// Addresses below this are reserved for the proxy's own services, so that a
/// client is never assigned one of them.
const RESERVED: u64 = 256;

/// The proxy's own address on the private network. Its services (the
/// resolver, the HTTP CONNECT proxy) answer here.
pub const PROXY_ADDRESS: Ipv6Addr = Ipv6Addr::new(PREFIX, 0, 0, 0, 0, 0, 0, 1);

/// True for an address on the private network. Such an address means
/// something only inside this proxy.
pub fn is_network_address(addr: &Ipv6Addr) -> bool {
    addr.segments()[0] == PREFIX
}

/// A fresh address for a client, with 64 random bits.
///
/// Addresses sit in fd00::/16, which is private (unique local) space. The
/// address is what a player shares to invite others, so it is also the only
/// thing keeping one game's traffic away from another's.
pub fn random_address() -> Ipv6Addr {
    let mut rng = rand::rngs::ThreadRng::default();
    loop {
        let low: u64 = rng.random();
        if low < RESERVED {
            continue;
        }
        let mut octets = [0u8; 16];
        octets[0..2].copy_from_slice(&PREFIX.to_be_bytes());
        octets[8..16].copy_from_slice(&low.to_be_bytes());
        return Ipv6Addr::from(octets);
    }
}

/// The secret that lets a client bind ports on the address it was given.
///
/// It is handed out once, with the address, and never leaves the Luanti
/// instance that received it. The address is public; this is not.
#[derive(Hash, PartialEq, Eq, Clone)]
pub struct Passcode {
    code: String,
}

impl Passcode {
    pub fn new() -> Self {
        let mut rng = rand::rngs::ThreadRng::default();
        let code = (0..PASSCODE_LEN)
            .map(|_| PASSCODE_ALPHABET[rng.random_range(0..PASSCODE_ALPHABET.len())] as char)
            .collect();
        Self { code }
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(text.len() == PASSCODE_LEN, "Passcode has the wrong length");
        anyhow::ensure!(
            text.bytes().all(|b| PASSCODE_ALPHABET.contains(&b)),
            "Passcode has invalid characters"
        );
        Ok(Self {
            code: text.to_owned(),
        })
    }
}

impl fmt::Display for Passcode {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", self.code)
    }
}

/// Length of a join code, in characters.
pub const JOINCODE_LEN: usize = 16;

/// The code a host hands out to invite a desktop player into its game.
///
/// Unlike the passcode, this one is meant to travel: it goes in a link, and
/// whoever opens that link is let through to the host. It is 64 random bits
/// so that it cannot be found by guessing, and is written as hex so that it
/// survives being pasted around.
#[derive(Hash, PartialEq, Eq, Clone, Copy)]
pub struct JoinCode {
    code: u64,
}

impl JoinCode {
    pub fn new() -> Self {
        let mut rng = rand::rngs::ThreadRng::default();
        Self { code: rng.random() }
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(text.len() == JOINCODE_LEN, "Join code has the wrong length");
        anyhow::ensure!(
            text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "Join code has invalid characters"
        );
        Ok(Self {
            code: u64::from_str_radix(text, 16)?,
        })
    }
}

impl fmt::Display for JoinCode {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:016x}", self.code)
    }
}
