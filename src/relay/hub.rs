//! The hub: the clients, the backlog and the datagrams, shared by the upstream and client
//! threads.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::Instant;

use super::admission::Admission;
use super::backlog::{Backlog, Delivery};
use super::client::{Client, Phase};
use super::out::{Empty, Out};
use super::server_msg::{
    is_table_change, our_downloads, set_pause, signon_state, table_changes, vgui_menu, with_our_downloads,
};
use super::tuning::{
    CLIENT_TIMEOUT, KEEPALIVE, MAX_SINCE_FULL, NO_DATA, NOTES_AFTER_RESET, SIGNON_HOLD, SIGNON_TIMEOUT, SPECTATORS,
    TRACE_EVERY,
};
use super::{RelayConfig, masked_addr};
use crate::decode::Lifecycle;
use crate::net::bits::{BitBuf, BitReader, BitWriter};
use crate::net::messages::{self, SVC_PACKETENTITIES, SVC_SERVERINFO, Signon};
use crate::net::netchan;

/// Shown in the console of a client dropped for not finishing its signon in time.
const SLOW_SIGNON: &str = "stv.tf: took too long to load, retry";

/// Shown in the console of a client dropped for not taking its reliable data.
const NO_ACKS: &str = "stv.tf: lost connection, retry";

/// The most unreliable bits a server may push into one of our client packets: well over any
/// legitimate full update, and well under what one client packet can split into.
const MAX_TAIL_BITS: usize = 256 * 1024 * 8;

/// Everything the upstream and client threads share.
pub(super) struct Hub {
    pub(super) out: Out,
    pub(super) admission: Admission,
    pub(super) clients: HashMap<SocketAddr, Client>,
    pub(super) backlog: Backlog,
    /// This datagram's unreliable part, and whether it holds a full update.
    tail: Option<BitBuf>,
    tail_full: bool,
    /// The unreliable parts since the last full update, while there are few.
    pub(super) since_full: Option<Vec<BitBuf>>,
    /// Messages a client gets again, reliably, after every full update, which drops what they
    /// show (a room's note bubbles).
    pub(super) notes: Vec<Arc<BitBuf>>,
    /// Sent once with the next full update.
    with_next: Vec<BitBuf>,
    /// When the last full update came, to space out asking for more.
    pub(super) last_full: Option<Instant>,
    /// Passing a server on, or playing a demo (see [`play`](super::play)), paused or not.
    pub(super) mode: Mode,
    /// Since when another signon waits for the clients in one.
    signon_held: Option<Instant>,
    traced: Instant,
    /// The clients were handed over: nothing more is sent or read.
    pub(super) silent: bool,
    /// The frame played in this datagram, as each client can take it.
    frame: Option<Played>,
}

/// A frame played, for clients that acked different frames: a game client crashes on a delta
/// from a frame it lacks, and any datagram may be lost.
pub(super) struct Played {
    pub(super) tick: u32,
    /// The frame its entities build on; none for entities in full.
    pub(super) base: Option<u32>,
    /// Its stream with the entities as a delta from another frame, by that frame's tick.
    pub(super) from: HashMap<u32, BitBuf>,
    /// Its stream without the entities, for a client that can take none of those.
    pub(super) bare: BitBuf,
    /// Whether its own entities are for no client (see `decode::world`): only those in `from` are.
    pub(super) rewritten: bool,
    /// Whether it has entities. One without goes to every client as `bare`, its table changes
    /// before their next entities.
    pub(super) entities: bool,
}

impl Played {
    /// The frame as `c` can take it: its entities as a delta from the frame `c` acked. If `c`
    /// acked none, or no delta from that frame was written, it gets the frame without entities,
    /// and waits for another full update unless its last is still within [`KEY_WAIT`].
    pub(super) fn for_client<'a>(
        &'a self,
        c: &mut Client,
        played: Option<&'a BitBuf>,
        now: Instant,
    ) -> Option<&'a BitBuf> {
        if !self.entities {
            return Some(&self.bare);
        }
        let stream = match (self.base, c.acked) {
            (None, _) => {
                c.keyed_at(self.tick, now);
                return played;
            }
            (Some(base), Some(acked)) if base == acked && !self.rewritten => played,
            (Some(_), Some(acked)) => self.from.get(&acked),
            (Some(_), None) => None,
        };
        if stream.is_some() {
            c.sent_frame(self.tick);
            return stream;
        }
        let overdue = c.key_overdue(now);
        if overdue || c.keyed.is_none() {
            tracing::debug!(
                "{} cannot take frame {} from {:?}: a full update",
                c.name.escape_debug(),
                self.tick,
                c.acked
            );
            c.keys_lost += u32::from(overdue);
            c.set_phase(Phase::WaitingFull, now);
        }
        Some(&self.bare)
    }
}

/// Which part of a datagram a stream is.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum Part {
    Reliable,
    Unreliable,
}

/// What feeds a hub.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum Mode {
    /// A server, which sends reliable data again until acked.
    Live,
    /// A demo, which has each message once: what a client must not lose goes reliably too.
    Play { paused: bool },
}

impl Mode {
    pub(super) fn is_play(self) -> bool {
        matches!(self, Mode::Play { .. })
    }
}

impl Hub {
    pub(super) fn new(sock: UdpSocket, config: &RelayConfig) -> Self {
        Hub {
            out: Out { sock, split_group: 0 },
            admission: Admission::new(config),
            clients: HashMap::new(),
            backlog: Backlog::new(),
            tail: None,
            tail_full: false,
            since_full: None,
            notes: Vec::new(),
            with_next: Vec::new(),
            last_full: None,
            mode: Mode::Live,
            signon_held: None,
            traced: Instant::now(),
            silent: false,
            frame: None,
        }
    }

    /// The server started a signon (connected, or a new map): so does every client. A reconnect
    /// asked of a client (see [`Hub::reconnect_all`]) still goes first.
    pub(super) fn restart_signon(&mut self, now: Instant) {
        self.start_over();
        let reconnect = messages::signonstate(Signon::Connected, -1);
        let play = self.mode.is_play();
        for c in self.clients.values_mut().filter(|c| !c.held) {
            if play && c.mid_signon() && !c.reconnecting {
                // It came in during the switch and is part-way through the last demo's signon:
                // it reconnects too.
                c.ask_to_reconnect(&reconnect);
            } else {
                c.queue.keep_only(&reconnect);
                c.gate = c.gate.filter(|g| *g == Signon::Connected);
            }
            c.cursor = 0;
            c.set_phase(Phase::Signon, now);
        }
    }

    /// The clients past their signon keep what they have while the next demo's signon rebuilds
    /// the backlog: that demo is of the same map load, so they have all of it already.
    pub(super) fn hold_in_game(&mut self) {
        for c in self.clients.values_mut().filter(|c| c.phase != Phase::Signon && !c.reconnecting) {
            c.held = true;
        }
    }

    /// Releases the held clients: they have the backlog as it is now, and wait for a full update.
    pub(super) fn release_held(&mut self, now: Instant) {
        let end = self.backlog.len();
        for c in self.clients.values_mut().filter(|c| c.held) {
            c.held = false;
            c.cursor = end;
            c.set_phase(Phase::WaitingFull, now);
        }
    }

    /// Every client in the game or past CONNECTED in a signon is told to reconnect
    /// (`net_SignonState(CONNECTED)`, as a server's `Reconnect` does, and as a live server does on
    /// a new map), and gets the next signon once it says it has: a game client crashes on a new
    /// signon in the middle of a game.
    pub(super) fn reconnect_all(&mut self) {
        let reconnect = messages::signonstate(Signon::Connected, -1);
        for c in self.clients.values_mut().filter(|c| c.past_connected || c.phase != Phase::Signon) {
            c.ask_to_reconnect(&reconnect);
        }
    }

    pub(super) fn upstream_stream(&mut self, bits: &BitBuf, part: Part, life: &Lifecycle) {
        let now = Instant::now();
        if let Some((_, map)) = &life.server_info {
            self.admission.map.clone_from(map);
        }
        // The server sends the first full update after signon reliably (`net_Tick` and the
        // entities): like any entities, it goes to the clients in the datagram's unreliable
        // part, so it is never in the backlog and reaches a client in order with the deltas after
        // it.
        let entities = life.spans.iter().any(|s| u32::from(s.id) == SVC_PACKETENTITIES);
        if part == Part::Unreliable || entities {
            if entities {
                self.backlog.open = false;
            }
            let mut w = BitWriter::new();
            if let Some(earlier) = &self.tail {
                w.write_buf(earlier);
            }
            w.write_buf(&life.cut(bits));
            let joined = w.finish();
            if joined.nbits() > MAX_TAIL_BITS {
                // A legitimate full update is a few tens of KB, well under the cap: an upstream
                // past it is sending more than a client packet can carry anyway. Drop this
                // flush's tail so no client packet is skipped later for being too large.
                tracing::warn!(bits = joined.nbits(), "upstream tail past the cap, dropping this flush");
                self.tail = None;
                self.tail_full = false;
                return;
            }
            self.tail_full |= life.full_update;
            self.tail = Some(joined);
            // The server sends string table changes (new instance baselines among them) in the
            // unreliable part, again in each datagram until acked. A client that joins later
            // needs them: without an entity class's baseline, a game client stops with
            // "GetDynamicBaseline: FindStringIndex failed".
            for msg in table_changes(bits, life) {
                self.add_unreliable_table_change(&msg);
            }
            return;
        }
        for span in &life.spans {
            let msg = BitReader::slice(bits.bytes(), span.bits.clone());
            let msg = with_our_downloads(span.id, &msg).unwrap_or(msg);
            let info = u32::from(span.id) == SVC_SERVERINFO;
            if info {
                self.restart_signon(now);
            }
            self.upstream_reliable(span.id, msg);
            if info {
                // For a source that sets no download URL.
                self.upstream_reliable(messages::NET_SETCONVAR as u8, our_downloads());
            }
        }
    }

    /// A reliable message of type `id` from upstream, into the backlog in a signon or to the
    /// clients in the game.
    fn upstream_reliable(&mut self, id: u8, msg: BitBuf) {
        let msg = Arc::new(msg);
        if self.backlog.open || is_table_change(id) {
            let gate = signon_state(id, &msg).filter(|s| matches!(s, Signon::New | Signon::PreSpawn | Signon::Spawn));
            self.backlog.push(msg, gate);
            for c in self.clients.values_mut() {
                c.pump(&self.backlog);
            }
        } else {
            for c in self.clients.values_mut().filter(|c| c.caught_up(&self.backlog)) {
                c.queue.push(msg.clone());
            }
        }
    }

    /// Adds a string table change from a datagram's unreliable part to the backlog: a server's
    /// once (it comes again until acked), a demo's every time (it has each once).
    fn add_unreliable_table_change(&mut self, msg: &BitBuf) {
        let queue = self.mode.is_play();
        if !queue && self.backlog.has_table_change(msg) {
            return;
        }
        self.backlog.add_table_change(msg, &mut self.clients, Delivery::InDatagrams { queue });
        tracing::debug!(bits = msg.nbits(), "a string table change from a datagram into the backlog");
    }

    /// A stream skipped by a jump: only its string table changes are used. Every client needs
    /// them, so they go into the backlog and reliably to the clients already in.
    pub(super) fn skim(&mut self, bits: &BitBuf, life: &Lifecycle) {
        let tables: Vec<BitBuf> = table_changes(bits, life).collect();
        self.add_table_changes(&tables);
    }

    /// Playback went back past the string table changes `later`: they are added again when it
    /// comes to them, and `back` (what sets the clients' tables back) goes to every client, even
    /// if an earlier jump back sent the same.
    pub(super) fn set_tables_back(&mut self, later: &[BitBuf], back: &[BitBuf]) {
        self.backlog.forget_table_changes(later.iter().chain(back));
        self.add_table_changes(back);
    }

    /// Adds string table changes that a jump skipped to the backlog, and sends them reliably to
    /// the clients already in.
    pub(super) fn add_table_changes(&mut self, tables: &[BitBuf]) {
        self.since_full = None;
        for msg in tables {
            self.backlog.add_table_change(msg, &mut self.clients, Delivery::Reliably);
        }
    }

    /// Adds `msg` for every client, those in and those to come, unless the backlog has it.
    pub(super) fn add_table_change_once(&mut self, msg: &BitBuf) {
        if !self.backlog.has_table_change(msg) {
            self.add_table_changes(std::slice::from_ref(msg));
        }
    }

    /// Whether a client is in the game.
    pub(super) fn any_in_game(&self) -> bool {
        self.clients.values().any(|c| c.phase == Phase::Active)
    }

    /// Whether a client is ready for entities and waits for a full update.
    pub(super) fn wants_keyframe(&self) -> bool {
        self.clients.values().any(|c| c.takes_full_update(&self.backlog))
    }

    /// Whether a client waits for a full update, ready for it or not.
    pub(super) fn awaits_keyframe(&self) -> bool {
        self.clients.values().any(|c| c.phase == Phase::WaitingFull)
    }

    /// Every client in the game waits for a keyframe: playback jumped, paused or went on, or came
    /// to a frame they cannot follow.
    pub(super) fn rekey_all(&mut self, now: Instant) {
        self.since_full = None;
        for c in self.clients.values_mut().filter(|c| c.phase == Phase::Active) {
            c.set_phase(Phase::WaitingFull, now);
        }
    }

    /// Sends full update `key` (`net_Tick` and the entities) of frame `tick`, then the messages
    /// `since`, to the clients waiting for one, and tells them if playback is `paused`. Unless a
    /// demo plays, they are kept, with the frames after, for clients that come soon after.
    pub(super) fn send_keyframe(&mut self, tick: u32, key: &BitBuf, since: &[BitBuf], paused: bool) {
        let now = Instant::now();
        self.backlog.open = false;
        // While a demo plays, a client coming in gets a full update of its own, which it acks
        // before any delta.
        let kept = || std::iter::once(key.clone()).chain(since.iter().cloned()).collect();
        self.since_full = (!self.mode.is_play()).then(kept);
        // Always sent: a client shown "paused" before a jump may no longer be paused.
        let pause = Arc::new(set_pause(paused));
        // TF2's player bar freezes until its clock passes its last draw; re-showing resets that.
        let again: Vec<Arc<BitBuf>> = std::mem::take(&mut self.with_next).into_iter().map(Arc::new).collect();
        // The full update and `since`, shared by the clients that get them reliably.
        let mut reliable: Option<(Arc<BitBuf>, Vec<Arc<BitBuf>>)> = None;
        for (addr, c) in &mut self.clients {
            if c.takes_full_update(&self.backlog) {
                tracing::debug!(%addr, bits = key.nbits(), "gets a keyframe");
                c.set_phase(Phase::Active, now);
                c.queue.push(pause.clone());
                c.queue.extend(again.iter().cloned());
                c.enter_notes(&self.notes, now);
                c.keyed_at(tick, now);
                // It has every table change reliably (see `takes_full_update`).
                c.tables_unacked.clear();
                c.key_place = None;
                if c.keys_lost > 0 {
                    // The last was lost: this one reliably.
                    tracing::debug!(%addr, "gets it reliably");
                    let (key, since) = reliable
                        .get_or_insert_with(|| (Arc::new(key.clone()), since.iter().cloned().map(Arc::new).collect()));
                    c.key_place = Some(c.queue.push(key.clone()));
                    c.queue.extend(since.iter().cloned());
                    self.out.burst(*addr, c, Empty::Send, now);
                    continue;
                }
                self.out.send(*addr, c, Some(key), Empty::Send, now);
                for f in since {
                    self.out.send(*addr, c, Some(f), Empty::Send, now);
                }
            }
        }
    }

    /// The frames the clients in the game acked: a played frame's entities are written as deltas
    /// from these.
    pub(super) fn acked(&self) -> Vec<u32> {
        let mut acked: Vec<u32> =
            self.clients.values().filter(|c| c.phase == Phase::Active).filter_map(|c| c.acked).collect();
        acked.sort_unstable();
        acked.dedup();
        acked
    }

    /// Frames to keep however old: each client's unacked full update or last ack.
    pub(super) fn frames_built_on(&self) -> Vec<u32> {
        let active = self.clients.values().filter(|c| c.phase == Phase::Active);
        active.filter_map(|c| if c.keyed.is_some() { c.frames.front().copied() } else { c.acked }).collect()
    }

    /// The datagram about to be flushed is a played frame.
    pub(super) fn play(&mut self, frame: Played) {
        self.frame = Some(frame);
    }

    /// The next full update sets clients' clocks back: it shows the spectator panel again, which
    /// TF2's player bar needs.
    pub(super) fn reshow_panel_with_next_keyframe(&mut self) {
        self.with_next = vec![vgui_menu(SPECTATORS, false), vgui_menu(SPECTATORS, true)];
    }

    /// Sends `msgs` reliably with the next full update, to the clients that get it.
    pub(super) fn with_next_keyframe(&mut self, msgs: impl IntoIterator<Item = BitBuf>) {
        self.with_next.extend(msgs);
    }

    /// A client whose full update went unacked for [`KEY_WAIT`] waits for another: it was lost,
    /// and while playback is paused no frame comes to show that.
    pub(super) fn rekey_unacked(&mut self, now: Instant) {
        for c in self.clients.values_mut().filter(|c| c.phase == Phase::Active) {
            if c.key_overdue(now) {
                tracing::debug!("{} did not ack its full update: another, reliably", c.name.escape_debug());
                c.keys_lost += 1;
                c.set_phase(Phase::WaitingFull, now);
            }
        }
    }

    /// What a client gets after every full update from now on, in place of what it got before.
    pub(super) fn set_notes(&mut self, notes: Vec<BitBuf>) {
        self.notes = notes.into_iter().map(Arc::new).collect();
    }

    /// The clients in the game had their HUD reset, which drops the notes: they get them again a
    /// moment later. Notes in the same packet would be dropped: a client reads the reset after the
    /// packet's reliable part.
    pub(super) fn reshow_notes(&mut self, now: Instant) {
        for c in self.clients.values_mut().filter(|c| c.phase == Phase::Active) {
            c.notes_reset = Some(now + NOTES_AFTER_RESET);
        }
    }

    /// The notes, reliably, to the clients in the game due them again.
    pub(super) fn send_due_notes(&mut self, now: Instant) {
        for c in self.clients.values_mut().filter(|c| c.phase == Phase::Active) {
            for at in [&mut c.notes_entered, &mut c.notes_reset] {
                if at.is_some_and(|t| now >= t) {
                    *at = None;
                    c.queue.extend(self.notes.iter().cloned());
                }
            }
        }
    }

    /// Plays a demo from here on, not paused.
    pub(super) fn start_playing(&mut self) {
        self.mode = Mode::Play { paused: false };
    }

    /// Tells the clients in the game that playback paused or went on, reliably.
    pub(super) fn queue_pause(&mut self, paused: bool) {
        self.mode = Mode::Play { paused };
        self.queue_to_active(&set_pause(paused));
    }

    /// A message for the clients in the game now, unreliably: for what is sent again at intervals
    /// and must not wait for the reliable stream.
    pub(super) fn send_to_active(&mut self, msg: &BitBuf) {
        let now = Instant::now();
        for (addr, c) in self.clients.iter_mut().filter(|(_, c)| c.phase == Phase::Active) {
            self.out.send(*addr, c, Some(msg), Empty::Skip, now);
        }
    }

    /// A message for the clients waiting for a full update, unreliably.
    pub(super) fn send_to_waiting(&mut self, msg: &BitBuf) {
        let now = Instant::now();
        for (addr, c) in &mut self.clients {
            if c.takes_full_update(&self.backlog) {
                self.out.send(*addr, c, Some(msg), Empty::Skip, now);
            }
        }
    }

    /// A message for the clients in the game, reliably.
    pub(super) fn queue_to_active(&mut self, msg: &BitBuf) {
        let msg = Arc::new(msg.clone());
        for c in self.clients.values_mut().filter(|c| c.phase == Phase::Active) {
            c.queue.push(msg.clone());
        }
    }

    /// Empties the backlog: the next signon starts afresh.
    pub(super) fn start_over(&mut self) {
        self.backlog.clear();
        // The notes are of the last demo's entities: the player sets them again.
        self.notes.clear();
        self.since_full = None;
    }

    /// Sends what the upstream datagram brought.
    pub(super) fn upstream_flush(&mut self) {
        let now = Instant::now();
        let tail = self.tail.take();
        let full = std::mem::take(&mut self.tail_full);
        if full {
            self.last_full = Some(now);
        }
        if let Some(t) = &tail {
            if full {
                self.since_full = Some(vec![t.clone()]);
            } else if let Some(k) = &mut self.since_full {
                if k.len() < MAX_SINCE_FULL {
                    k.push(t.clone());
                } else {
                    self.since_full = None;
                }
            }
        }
        let frame = self.frame.take();
        for (addr, c) in &mut self.clients {
            if full && c.takes_full_update(&self.backlog) {
                tracing::debug!(%addr, bits = tail.as_ref().map_or(0, BitBuf::nbits), "gets a full update");
                c.set_phase(Phase::Active, now);
                c.enter_notes(&self.notes, now);
            }
            if c.phase == Phase::Active {
                // One packet per server datagram, as the server sends: a packet of our own
                // would show in a client's net_graph as one without entities.
                let tail = match &frame {
                    Some(f) => f.for_client(c, tail.as_ref(), now),
                    None => tail.as_ref(),
                };
                // Unacked table changes go before its entities; a frame without entities leaves
                // them for the next.
                let again = match (&frame, tail) {
                    (Some(f), Some(t)) if std::ptr::eq(t, &raw const f.bare) => {
                        c.tables_left_out(f.tick);
                        None
                    }
                    (Some(f), Some(t)) if c.frames.back() == Some(&f.tick) => c.with_tables_unacked(f.tick, t),
                    _ => None,
                };
                self.out.send(*addr, c, again.as_ref().or(tail), Empty::Send, now);
            } else {
                self.out.burst(*addr, c, Empty::Skip, now);
            }
        }
    }

    /// Starts a client ready for entities on them: from the kept datagrams if there are, or the
    /// next full update.
    pub(super) fn start_entities(&mut self, addr: SocketAddr, now: Instant) {
        let Some(c) = self.clients.get_mut(&addr) else { return };
        if let Some(frames) = &self.since_full
            && !self.mode.is_play()
            && c.through_backlog(&self.backlog)
        {
            tracing::debug!(
                %addr,
                datagrams = frames.len(),
                "gets entities from the datagrams kept since the last full update"
            );
            c.set_phase(Phase::Active, now);
            c.enter_notes(&self.notes, now);
            for t in frames {
                self.out.send(addr, c, Some(t), Empty::Skip, now);
            }
        } else {
            tracing::debug!(%addr, "waits for a full update");
            c.set_phase(Phase::WaitingFull, now);
        }
    }

    pub(super) fn datagram(&mut self, from: SocketAddr, data: &[u8], now: Instant) {
        if self.silent {
            return;
        }
        if netchan::classify(data) == netchan::Kind::Oob {
            self.connectionless(from, data, now);
            return;
        }
        let Some(c) = self.clients.get_mut(&from) else { return };
        let Some(pkt) = c.rx.feed(data, now) else { return };
        let ready = c.read_packet(from, &pkt, now);
        if let Some(reason) = &c.gone {
            tracing::info!("{} ({}) left: {}", c.name.escape_debug(), masked_addr(from), reason.escape_debug());
            self.clients.remove(&from);
            return;
        }
        // While the next demo waits to replace this signon, a client not yet in it is not started
        // on it: it would not get through it.
        if self.signon_held.is_none() || c.mid_signon() || c.phase != Phase::Signon {
            c.pump(&self.backlog);
        }
        // An active client hears from us with the next server datagram. During signon its acks
        // free subchannels for more of the transfer, and its reliable data is acked at once.
        if c.phase != Phase::Active {
            self.out.burst(from, c, Empty::send_if(pkt.header.reliable()), now);
        }
        if ready {
            self.start_entities(from, now);
        }
    }

    fn connectionless(&mut self, from: SocketAddr, data: &[u8], now: Instant) {
        tracing::debug!(
            addr = %from,
            bytes = data.len(),
            "out of band {:?}: {:?}",
            data.get(4).map(|&b| char::from(b)),
            String::from_utf8_lossy(&data[5.min(data.len())..data.len().min(40)])
        );
        let Some(reply) = self.admission.reply(from, data, &mut self.clients, now) else { return };
        let _ = self.out.sock.send_to(&reply, from);
    }

    /// Resends, keepalives and timeouts.
    pub(super) fn service(&mut self, now: Instant) {
        if self.silent {
            return;
        }
        let out = &mut self.out;
        self.clients.retain(|addr, c| {
            let loading = c.phase == Phase::Signon || c.reconnecting;
            let limit = if loading { SIGNON_TIMEOUT } else { CLIENT_TIMEOUT };
            let alive = now.duration_since(c.last_heard) < limit;
            if alive && c.takes_no_reliable_data(limit, now) {
                tracing::info!(
                    "{} ({}) does not take its reliable data, {} bytes wait: dropped",
                    c.name.escape_debug(),
                    masked_addr(*addr),
                    c.queue.bytes()
                );
                c.queue.clear();
                c.outgoing = None;
                let bye = messages::disconnect(NO_ACKS);
                for _ in 0..2 {
                    out.send(*addr, c, Some(&bye), Empty::Send, now);
                }
                return false;
            }
            if !alive {
                tracing::info!(
                    "{} ({}) timed out, silent for {:.0} s, {:?} for {:.1} s",
                    c.name.escape_debug(),
                    masked_addr(*addr),
                    now.duration_since(c.last_heard).as_secs_f32(),
                    c.phase,
                    now.duration_since(c.since).as_secs_f32()
                );
            }
            alive
        });
        for (addr, c) in &mut self.clients {
            let keepalive = now.duration_since(c.last_sent) > KEEPALIVE;
            // Reliable data goes alone while a full update is in it, or no frames come.
            let quiet = c.sending_reliably() && now.duration_since(c.last_data) > NO_DATA;
            if c.phase == Phase::Active && !c.key_on_its_way() && !quiet {
                if keepalive {
                    self.out.send(*addr, c, None, Empty::Send, now);
                }
            } else {
                self.out.burst(*addr, c, Empty::send_if(keepalive), now);
            }
        }
        if tracing::enabled!(tracing::Level::DEBUG) && now.duration_since(self.traced) > TRACE_EVERY {
            self.traced = now;
            for (addr, c) in &mut self.clients {
                tracing::debug!(
                    %addr,
                    "{:?}: sent {} packets with server data, {} without",
                    c.phase,
                    std::mem::take(&mut c.sent_with_tail),
                    std::mem::take(&mut c.sent_bare)
                );
            }
        }
    }

    pub(super) fn shutdown(&mut self, reason: &str) {
        let bye = messages::disconnect(reason);
        let now = Instant::now();
        for (addr, c) in &mut self.clients {
            for _ in 0..2 {
                self.out.send(*addr, c, Some(&bye), Empty::Send, now);
            }
        }
        self.clients.clear();
    }

    /// Holds another signon back while a client is in one, for [`SIGNON_HOLD`] at most; then the
    /// clients still in one are dropped, told why, and the new signon goes ahead. Whether it is
    /// held.
    pub(super) fn hold_for_signon(&mut self, now: Instant) -> bool {
        if !self.clients.values().any(Client::mid_signon) {
            self.signon_held = None;
            return false;
        }
        let since = *self.signon_held.get_or_insert(now);
        if now.duration_since(since) < SIGNON_HOLD {
            return true;
        }
        self.signon_held = None;
        let bye = messages::disconnect(SLOW_SIGNON);
        let out = &mut self.out;
        self.clients.retain(|addr, c| {
            if !c.mid_signon() {
                return true;
            }
            tracing::info!("{} ({}) still in its signon: dropped", c.name.escape_debug(), masked_addr(*addr));
            // Only the goodbye: the rest of the signon is of no use to it.
            c.queue.clear();
            c.outgoing = None;
            for _ in 0..2 {
                out.send(*addr, c, Some(&bye), Empty::Send, now);
            }
            false
        });
        false
    }

    /// Ends a hold: the next hold counts its time from its own start, and the clients that came
    /// in during this one get the current signon.
    pub(super) fn release_signon_hold(&mut self) {
        if self.signon_held.take().is_some() {
            for c in self.clients.values_mut() {
                c.pump(&self.backlog);
            }
        }
    }

    /// A paced replay waits for the first client, and while a client signs on.
    pub(super) fn replay_waits(&self) -> bool {
        !self.admission.seen_client || self.clients.values().any(Client::has_signon_pending)
    }
}
