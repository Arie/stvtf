//! A relay with one client in, for `crate::fuzzing`.

use std::net::{SocketAddr, UdpSocket};
use std::time::Instant;

use super::client::{Client, Phase};
use super::handover::Played;
use super::hub::Hub;
use super::play::fuzz;
use super::{Handover, RelayConfig};
use crate::decode::ModelsSent;
use crate::net::messages::{self, Signon};
use crate::net::netchan::{self, OutHeader};

/// A relay with one client in, for `crate::fuzzing`.
pub(crate) struct FuzzBench {
    pub(super) hub: Hub,
    pub(super) client: SocketAddr,
    pub(super) challenge: u32,
    pub(super) now: Instant,
}

impl FuzzBench {
    pub(crate) fn new() -> Self {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("internal error: no local UDP port for the fuzz bench");
        let client: SocketAddr = SocketAddr::from(([127, 0, 0, 1], 9));
        let config = RelayConfig { password: String::new(), ..RelayConfig::new("127.0.0.1:0") };
        let mut hub = Hub::new(sock, &config);
        let now = Instant::now();
        let challenge = hub.admission.challenge(client, now);
        hub.clients.insert(client, Client::new("fuzz".to_string(), challenge, 1, now));
        FuzzBench { hub, client, challenge, now }
    }

    pub(crate) fn challenge(&self) -> u32 {
        self.challenge
    }

    pub(crate) fn datagram(&mut self, data: &[u8]) {
        self.hub.datagram(self.client, data, self.now);
    }

    pub(crate) fn service(&mut self) {
        self.hub.service(self.now);
    }
}

/// A handover as the next relay process reads it, with any content: its clients are taken in,
/// each sends a packet and is served, and they are handed over again; playback goes on from its
/// checkpoint in the demo at `demo`.
pub(crate) fn take_over(json: &[u8], demo: &std::path::Path) {
    let Ok(mut h) = serde_json::from_slice::<Handover>(json) else { return };
    h.keep_local();
    let FuzzBench { mut hub, now, .. } = FuzzBench::new();
    if hub.take_over(&h, now).is_some() {
        let clients: Vec<_> = hub.clients.iter().map(|(a, c)| (*a, c.challenge, c.rx.in_seq)).collect();
        for (addr, challenge, in_seq) in clients {
            let header = OutHeader { sequence: in_seq.wrapping_add(1), ack: 0, challenge, reliable_state: 0 };
            hub.datagram(addr, &netchan::build_packet(&header, None, None), now);
        }
        hub.service(now);
        let again = hub.hand_over(h.played.clone());
        let _ = serde_json::to_vec(&again);
    }
    if let Some(mark) = h.played.as_ref().and_then(|p| p.checkpoint.as_deref()) {
        fuzz::go_on_from(demo, mark);
    }
}

/// A handover of one client watching the demo at `demo`, with a checkpoint of it, as JSON.
pub(crate) fn handover_seed(demo: &std::path::Path) -> Vec<u8> {
    let mut bench = FuzzBench::new();
    // In the game and through a backlog of one message: handed over, not told to retry.
    bench.hub.backlog.restore(messages::signonstate(Signon::Connected, -1), Some(Signon::Connected));
    if let Some(c) = bench.hub.clients.get_mut(&bench.client) {
        c.cursor = bench.hub.backlog.len();
        c.gate = None;
        c.set_phase(Phase::WaitingFull, bench.now);
    }
    let checkpoint = fuzz::last_handed(demo, 50);
    let played = Played {
        demo: demo.to_owned(),
        tick: checkpoint.as_ref().map_or(0, |c| i64::from(c.tick)),
        laser: None,
        models: ModelsSent::default(),
        match_laser: None,
        checkpoint: checkpoint.map(Box::new),
    };
    let h = bench.hub.hand_over(Some(played));
    serde_json::to_vec(&h).expect("internal error: a handover is not JSON")
}
