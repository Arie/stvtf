//! Who is let in: challenges, connects and `A2S_INFO`, the packets outside a connection.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use super::client::Client;
use super::{MAX_SLOTS, RelayConfig, masked_addr};
use crate::net::handshake::{self, FromClient};

/// How long an address is given one challenge. It is taken for as long again, so an address has
/// between one and two of these to answer with it; one overheard is of no use after that.
const CHALLENGE_FOR: Duration = Duration::from_secs(30);

/// A wrong password from an address is logged once in this long.
const WRONG_LOG_EVERY: Duration = Duration::from_mins(1);
/// The addresses whose wrong passwords are remembered as logged; with more, none is logged
/// until some are forgotten. So a relay logs at most this many a minute.
const WRONG_LOG_ADDRS: usize = 64;

/// Which wrong passwords were logged: anyone can send them, as fast as they like.
#[derive(Default)]
struct WrongLogged(HashMap<IpAddr, Instant>);

impl WrongLogged {
    /// Whether a wrong password from `ip` is logged now.
    fn log(&mut self, ip: IpAddr, now: Instant) -> bool {
        if self.0.len() >= WRONG_LOG_ADDRS {
            self.0.retain(|_, at| now.saturating_duration_since(*at) < WRONG_LOG_EVERY);
        }
        if self.0.get(&ip).is_some_and(|at| now.saturating_duration_since(*at) < WRONG_LOG_EVERY) {
            return false;
        }
        if self.0.len() >= WRONG_LOG_ADDRS {
            return false;
        }
        self.0.insert(ip, now);
        true
    }
}

pub(super) struct Admission {
    password: String,
    slots: usize,
    /// Keys the challenge of each address, so none need be stored before it connects.
    challenge_key: RandomState,
    /// When the first challenge period began.
    since: Instant,
    /// What `A2S_INFO` says is played, and on which build.
    pub(super) map: String,
    pub(super) build: String,
    /// Whether any client was ever let in.
    pub(super) seen_client: bool,
    wrong_logged: WrongLogged,
}

impl Admission {
    pub(super) fn new(config: &RelayConfig) -> Self {
        Admission {
            password: config.password.clone(),
            slots: config.slots.min(MAX_SLOTS),
            challenge_key: RandomState::new(),
            since: Instant::now(),
            map: String::new(),
            build: crate::builds::CURRENT.to_string(),
            seen_client: false,
            wrong_logged: WrongLogged::default(),
        }
    }

    /// Which challenge period `now` is in.
    fn period(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.since).as_secs() / CHALLENGE_FOR.as_secs()
    }

    fn challenge_in(&self, addr: SocketAddr, period: u64) -> u32 {
        self.challenge_key.hash_one((addr, period)) as u32
    }

    /// The challenge `addr` is given now.
    pub(super) fn challenge(&self, addr: SocketAddr, now: Instant) -> u32 {
        self.challenge_in(addr, self.period(now))
    }

    /// Whether `challenge` is one `addr` was given in this period or the one before. A client
    /// let in keeps its own for its whole connection (see `Client::challenge`).
    fn given(&self, addr: SocketAddr, challenge: u32, now: Instant) -> bool {
        let period = self.period(now);
        let before = period.checked_sub(1).map(|p| self.challenge_in(addr, p));
        challenge == self.challenge_in(addr, period) || Some(challenge) == before
    }

    /// The reply to connectionless packet `data` from `from`, if it gets one; a client let in
    /// joins `clients`.
    pub(super) fn reply(
        &mut self,
        from: SocketAddr,
        data: &[u8],
        clients: &mut HashMap<SocketAddr, Client>,
        now: Instant,
    ) -> Option<Vec<u8>> {
        let expected = self.challenge(from, now);
        Some(match handshake::parse_from_client(data)? {
            FromClient::GetChallenge { nonce } => handshake::build_challenge(expected, nonce),
            FromClient::Connect { protocol, challenge, nonce, name, password } => {
                if !self.given(from, challenge, now) {
                    // Not from the address that got the challenge, or too long after: no reply
                    // at all.
                    return None;
                }
                if let Some(c) = clients.get(&from)
                    && c.nonce == nonce
                    && c.challenge == challenge
                {
                    // Our accept was lost and the client asks again.
                    handshake::build_accept(nonce)
                } else if protocol != handshake::PROTOCOL_VERSION {
                    handshake::build_reject(
                        nonce,
                        &format!("This relay speaks protocol {}", handshake::PROTOCOL_VERSION),
                    )
                } else if !self.password.is_empty() && password != self.password {
                    if self.wrong_logged.log(from.ip(), now) {
                        tracing::info!("{} ({}) gave a wrong password", name.escape_debug(), masked_addr(from));
                    }
                    handshake::build_reject(nonce, "#GameUI_ServerRejectBadPassword")
                } else if clients.len() >= self.slots && !clients.contains_key(&from) {
                    handshake::build_reject(nonce, "#GameUI_ServerRejectServerFull")
                } else {
                    tracing::info!("{} ({}) connected", name.escape_debug(), masked_addr(from));
                    clients.insert(from, Client::new(name, challenge, nonce, now));
                    self.seen_client = true;
                    handshake::build_accept(nonce)
                }
            }
            FromClient::Info { challenge: Some(c) } if self.given(from, c, now) => {
                handshake::build_info(&handshake::Info {
                    name: "stvtf relay",
                    map: &self.map,
                    players: clients.len() as u8,
                    max_players: self.slots as u8,
                    build: &self.build,
                })
            }
            FromClient::Info { .. } => handshake::build_info_challenge(expected),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::RelayConfig;

    /// An `A2S_INFO` query with `challenge`.
    fn info_query(challenge: u32) -> Vec<u8> {
        [b"\xff\xff\xff\xffTSource Engine Query\0".as_slice(), &challenge.to_le_bytes()].concat()
    }

    #[test]
    fn a_challenge_is_taken_in_its_period_and_the_next_and_no_longer() {
        let config = RelayConfig { password: String::new(), ..RelayConfig::new("127.0.0.1:0") };
        let mut a = Admission::new(&config);
        let (addr, other): (SocketAddr, SocketAddr) =
            ("192.0.2.1:27005".parse().unwrap(), "192.0.2.2:27005".parse().unwrap());
        let (start, last) = (a.since, CHALLENGE_FOR * 9 / 10);
        let given = a.challenge(addr, start + last);
        assert_eq!(given, a.challenge(addr, start), "one challenge for the whole period");
        assert_ne!(given, a.challenge(addr, start + CHALLENGE_FOR), "another in the next");
        let connect = handshake::build_connect(7, given, "me", "", "1");
        let mut clients = HashMap::new();
        assert_eq!(a.reply(other, &connect, &mut clients, start), None, "another address's");
        assert_eq!(a.reply(addr, &connect, &mut clients, start + 2 * CHALLENGE_FOR), None, "too late");
        assert!(clients.is_empty());
        let accept = a.reply(addr, &connect, &mut clients, start + CHALLENGE_FOR + last).unwrap();
        assert_eq!(accept, handshake::build_accept(7));
        assert_eq!(clients[&addr].challenge, given, "its packets carry the one it connected with");
        // A2S_INFO: answered for a challenge of this period or the last, else given a new one.
        let now = start + 5 * CHALLENGE_FOR;
        let info = |a: &mut Admission, c, now| a.reply(addr, &info_query(c), &mut HashMap::new(), now).unwrap();
        let given = a.challenge(addr, now);
        assert_eq!(info(&mut a, given, now + CHALLENGE_FOR)[4], b'I');
        let again = info(&mut a, given, now + 2 * CHALLENGE_FOR);
        assert_eq!(again, handshake::build_info_challenge(a.challenge(addr, now + 2 * CHALLENGE_FOR)));
    }

    #[test]
    fn a_wrong_password_is_logged_once_a_minute_per_address_and_of_few_addresses() {
        let ip = |n: u32| IpAddr::from(n.to_be_bytes());
        let (mut logged, now) = (WrongLogged::default(), Instant::now());
        assert!(logged.log(ip(1), now));
        assert!(!logged.log(ip(1), now + WRONG_LOG_EVERY / 2));
        assert!(logged.log(ip(1), now + WRONG_LOG_EVERY));
        // Many addresses: no more lines than WRONG_LOG_ADDRS a minute, and no more remembered.
        let later = now + 10 * WRONG_LOG_EVERY;
        let lines = (0..100_000).filter(|n| logged.log(ip(*n), later)).count();
        assert_eq!((lines, logged.0.len()), (WRONG_LOG_ADDRS, WRONG_LOG_ADDRS));
        assert!(logged.log(ip(200_000), later + WRONG_LOG_EVERY));
    }
}
