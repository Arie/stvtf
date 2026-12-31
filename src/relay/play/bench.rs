//! A demo decoded, and a hub playing it to clients, for the benchmarks (see `crate::bench`).

use std::net::{SocketAddr, UdpSocket};
use std::sync::Mutex;
use std::time::Instant;

use super::cursor::Cursor;
use super::follow::played;
use super::tuning::NOT_A_FRAME;
use crate::decode::{Entities, Lifecycle};
use crate::demo::Packet;
use crate::net::bits::BitBuf;
use crate::net::messages::{self, Signon};
use crate::net::netchan::{self, OutHeader};
use crate::relay::RelayConfig;
use crate::relay::client::{Client, Phase};
use crate::relay::hub::{Hub, Part};
use crate::relay::server_msg::table_changes;

/// A demo decoded some frames in, and the frames after those read but not decoded.
pub struct Frames {
    c: Cursor,
    next: Vec<BitBuf>,
}

impl Frames {
    /// `path` decoded `skip` frames in, with the `n` frames after read.
    pub fn open(path: &std::path::Path, skip: usize, n: usize) -> Self {
        let mut c = Cursor::open_detached(path).expect("a demo to bench on");
        for _ in 0..skip {
            decode_frame(&mut c);
        }
        let mut next = Vec::with_capacity(n);
        while next.len() < n {
            match c.next_tick() {
                None => panic!("the demo ended"),
                Some(NOT_A_FRAME) => c.skip_next(),
                Some(_) => {
                    let Some(Packet::Message { data, .. }) = c.next.take() else { unreachable!() };
                    next.push(BitBuf::from_bytes(data));
                }
            }
        }
        Frames { c, next }
    }

    /// Decodes the frames read: the lines they make.
    pub fn feed(&mut self) -> usize {
        for f in &self.next {
            self.c.dec.feed(f.bytes(), f.nbits());
        }
        self.c.dec.take_output().len()
    }

    /// The last frame decoded as a delta from the one `back` frames before it: its size in bits.
    pub fn delta(&self, back: usize) -> usize {
        let recent = &self.c.recent;
        let to = recent[recent.len() - 1].0;
        let from = recent[recent.len() - 1 - back].0;
        self.c.dec.delta(from, to).expect("both frames kept").nbits()
    }
}

/// Decodes the next frame of `c`, passing over packets that are not frames.
fn decode_frame(c: &mut Cursor) -> (BitBuf, Lifecycle) {
    loop {
        match c.next_tick() {
            None => panic!("the demo ended"),
            Some(NOT_A_FRAME) => c.skip_next(),
            Some(_) => return c.decode().expect("a frame"),
        }
    }
}

/// A hub with clients, and a demo frame to play to them.
pub struct Relay {
    hub: Hub,
    c: Cursor,
    bits: BitBuf,
    life: Lifecycle,
    addrs: Vec<SocketAddr>,
    /// A full update of the last frame decoded, by its tick.
    key: Option<(u32, BitBuf)>,
}

impl Relay {
    fn hub() -> Hub {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("a local UDP port");
        let config = RelayConfig { password: String::new(), slots: 255, ..RelayConfig::new("127.0.0.1:0") };
        Hub::new(sock, &config)
    }

    /// Where client `i` is. Nothing listens there: what it is sent is dropped.
    fn addr(i: usize) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 20_000 + i as u16))
    }

    /// `clients` in the game playing `path`, with the next frame decoded to play to them: one
    /// that builds on a frame they all acked when `spread` is false, else each acked one of the
    /// four frames before it.
    pub fn playing(path: &std::path::Path, clients: usize, spread: bool) -> Self {
        let mut c = Cursor::open_detached(path).expect("a demo to bench on");
        for _ in 0..8 {
            decode_frame(&mut c);
        }
        // A frame with entities as a delta and no table changes, which would pile up in the
        // backlog with each play.
        let (base, bits, life) = loop {
            while c.next_tick() == Some(NOT_A_FRAME) {
                c.skip_next();
            }
            let base = c.next_frame().and_then(|d| c.dec.entities(d));
            let (bits, life) = decode_frame(&mut c);
            if let Some(Entities::Delta(b)) = base
                && table_changes(&bits, &life).next().is_none()
            {
                break (b, bits, life);
            }
        };
        let earlier: Vec<u32> = c.recent.iter().rev().skip(1).take(4).map(|(t, _)| *t).collect();
        let mut hub = Self::hub();
        hub.start_playing();
        let now = Instant::now();
        let addrs: Vec<SocketAddr> = (0..clients).map(Self::addr).collect();
        for (i, addr) in addrs.iter().enumerate() {
            let mut client = Client::new(format!("bench{i}"), hub.admission.challenge(*addr, now), 1, now);
            client.set_phase(Phase::Active, now);
            let acked = if spread { earlier[i % earlier.len()] } else { base };
            client.frames.push_back(acked);
            client.acked = Some(acked);
            hub.clients.insert(*addr, client);
        }
        let key = c.dec.scene().keyframe(None);
        let mut r = Relay { hub, c, bits, life, addrs, key };
        r.play();
        assert!(r.hub.clients.values().all(|c| c.phase == Phase::Active), "the frame taken by every client");
        r
    }

    /// Plays the frame to the clients, as a demo's frame is played.
    pub fn play(&mut self) {
        let played = played(&self.c.dec, &self.bits, &self.life, &self.hub);
        self.hub.play(played);
        self.hub.upstream_stream(&self.bits, Part::Unreliable, &self.life);
        self.hub.upstream_flush();
    }

    /// A full update to every client, each of which lost the last: it goes reliably.
    pub fn keyframe(&mut self) {
        let now = Instant::now();
        for c in self.hub.clients.values_mut() {
            c.set_phase(Phase::WaitingFull, now);
            c.keys_lost = 1;
            c.queue.clear();
            c.outgoing = None;
        }
        let (tick, key) = self.key.as_ref().expect("a full update");
        self.hub.send_keyframe(*tick, key, &[], false);
        debug_assert!(self.hub.clients.values().all(|c| c.key_place.is_some()), "sent reliably");
    }

    /// A hub with the signon of `path` in its backlog, for `clients` to sign on to.
    pub fn signon(path: &std::path::Path, clients: usize) -> Self {
        let hub = Mutex::new(Self::hub());
        let mut c = Cursor::open(path, &hub).expect("a demo to bench on");
        let (bits, life) = decode_frame(&mut c);
        let hub = hub.into_inner().expect("an unpoisoned hub");
        Relay { hub, c, bits, life, addrs: (0..clients).map(Self::addr).collect(), key: None }
    }

    /// The clients connect anew and each says it is connected, so that it is sent the backlog up
    /// to its first gate: the datagrams that start a signon.
    pub fn connect(&mut self) {
        let now = Instant::now();
        let connected = messages::signonstate(Signon::Connected, -1);
        for (i, addr) in self.addrs.iter().enumerate() {
            let challenge = self.hub.admission.challenge(*addr, now);
            self.hub.clients.insert(*addr, Client::new(format!("bench{i}"), challenge, 1, now));
            let header = OutHeader { sequence: 1, ack: 0, challenge, reliable_state: 0 };
            let packet = netchan::build_packet(&header, None, Some(&connected));
            self.hub.datagram(*addr, &packet, now);
        }
    }

    /// The bytes of reliable messages that wait for the clients.
    pub fn queued(&self) -> usize {
        self.hub.clients.values().map(|c| c.queue.bytes()).sum()
    }
}
