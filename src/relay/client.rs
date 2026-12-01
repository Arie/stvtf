//! A client of the relay: where it is in signon and what it is still to be sent.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::backlog::Backlog;
use super::queue::Queue;
use super::transfer::Outgoing;
use super::tuning::{FULL_UPDATE_GRACE, KEY_WAIT, MAX_QUEUED, NOTES_AFTER_ENTERING};
use super::{ClientMsg, client_messages};
use crate::net::bits::BitBuf;
use crate::net::messages::{self, Signon};
use crate::net::netchan::Header;
use crate::net::receiver::{Received, Receiver};

/// Frames remembered as sent to a client, at most: as many as a game client keeps.
const MAX_FRAMES_SENT: usize = 128;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum Phase {
    /// Still taking the backlog's signon.
    Signon,
    /// Ready for entities, waiting for a full update.
    WaitingFull,
    /// Getting every datagram.
    Active,
}

/// A string table change a client has not acked.
pub(super) struct TableChange {
    /// The first frame it went with, or was left out of.
    pub(super) first: Option<u32>,
    /// It came in a played datagram.
    pub(super) in_datagram: bool,
    /// The place of its reliable copy (see [`Queue`]).
    pub(super) place: u64,
    pub(super) msg: Arc<BitBuf>,
}

pub(super) struct Client {
    pub(super) name: String,
    pub(super) challenge: u32,
    /// The nonce of the client's connect: another one from the same address is a new connection.
    pub(super) nonce: u32,
    pub(super) rx: Receiver,
    pub(super) out_seq: i32,
    /// Our ack bits for the client's reliable subchannels.
    pub(super) in_reliable_state: u8,
    /// A subchannel's bit flips when the client acks a block of ours on it (the engine's way).
    out_reliable_state: u8,
    /// When the client connected, and what it was sent since the last trace.
    pub(super) connected: Instant,
    pub(super) sent_with_tail: u32,
    pub(super) sent_bare: u32,
    pub(super) phase: Phase,
    /// When `phase` last changed.
    pub(super) since: Instant,
    /// The next backlog entry to send.
    pub(super) cursor: usize,
    /// The signon state the client must echo before it gets more of the backlog.
    pub(super) gate: Option<Signon>,
    /// Reliable messages not yet in a transfer.
    pub(super) queue: Queue,
    /// When to give it the notes again: once its HUD is up, and past a HUD reset (see
    /// [`Hub::notes`](super::hub::Hub::notes)). Two separate times: a reset must not delay or
    /// bring forward the other.
    pub(super) notes_entered: Option<Instant>,
    pub(super) notes_reset: Option<Instant>,
    pub(super) outgoing: Option<Outgoing>,
    /// Since when its packets ack no block of the transfer on its way.
    pub(super) unacked_since: Option<Instant>,
    pub(super) last_heard: Instant,
    pub(super) last_sent: Instant,
    /// When it was last sent server data.
    pub(super) last_data: Instant,
    /// The client said goodbye.
    pub(super) gone: Option<String>,
    /// It went on past CONNECTED in the current signon: a new signon must make it reconnect.
    pub(super) past_connected: bool,
    /// Told to reconnect, and not yet said it has.
    pub(super) reconnecting: bool,
    /// The frames with entities it was sent since its last full update, by server tick: one of
    /// them is what it acks.
    pub(super) frames: VecDeque<u32>,
    /// The frame it last acked: it can take a delta from that frame. A game client crashes on a
    /// delta from a frame it lacks (its datagram was lost).
    pub(super) acked: Option<u32>,
    /// When it was sent a full update it has not acked yet: no delta until it does.
    pub(super) keyed: Option<Instant>,
    /// Full updates it did not ack, in a row. After one, the next goes reliably: a datagram that
    /// size is lost whole with any of its parts.
    pub(super) keys_lost: u32,
    /// The place of its full update in the queue, if it went reliably.
    pub(super) key_place: Option<u64>,
    /// Table changes that go before its entities until it acks a frame that had them and has
    /// their reliable copies (else `GetClassBaseline failed`).
    pub(super) tables_unacked: Vec<TableChange>,
    /// It keeps what it has while the backlog is rebuilt (see [`Hub::hold_in_game`]): it gets
    /// none of the new entries.
    ///
    /// [`Hub::hold_in_game`]: super::hub::Hub::hold_in_game
    pub(super) held: bool,
}

impl Client {
    pub(super) fn new(name: String, challenge: u32, nonce: u32, now: Instant) -> Self {
        Client {
            name,
            challenge,
            nonce,
            rx: Receiver::new(Some(challenge)),
            out_seq: 1,
            in_reliable_state: 0,
            out_reliable_state: 0,
            connected: now,
            sent_with_tail: 0,
            sent_bare: 0,
            phase: Phase::Signon,
            since: now,
            cursor: 0,
            // The client opens with net_SignonState(CONNECTED); then the backlog starts.
            gate: Some(Signon::Connected),
            queue: Queue::default(),
            notes_entered: None,
            notes_reset: None,
            outgoing: None,
            unacked_since: None,
            last_heard: now,
            last_sent: now,
            last_data: now,
            gone: None,
            past_connected: false,
            reconnecting: false,
            frames: VecDeque::new(),
            acked: None,
            keyed: None,
            keys_lost: 0,
            tables_unacked: Vec::new(),
            key_place: None,
            held: false,
        }
    }

    pub(super) fn out_reliable_state(&self) -> u8 {
        self.out_reliable_state
    }

    pub(super) fn set_out_reliable_state(&mut self, state: u8) {
        self.out_reliable_state = state;
    }

    pub(super) fn set_phase(&mut self, phase: Phase, now: Instant) {
        self.phase = phase;
        self.since = now;
        if phase != Phase::Active {
            self.frames.clear();
            self.tables_unacked.clear();
            (self.acked, self.keyed, self.key_place) = (None, None, None);
        }
        if phase == Phase::Signon {
            self.keys_lost = 0;
        }
    }

    /// It was sent a full update of frame `tick`: that is all it has.
    pub(super) fn keyed_at(&mut self, tick: u32, now: Instant) {
        self.frames.clear();
        self.frames.push_back(tick);
        (self.acked, self.keyed) = (None, Some(now));
    }

    /// It was sent the entities of frame `tick`.
    pub(super) fn sent_frame(&mut self, tick: u32) {
        if self.frames.len() >= MAX_FRAMES_SENT {
            self.frames.pop_front();
            // TF2 keeps as many: it may have dropped the acked one.
            if self.acked.is_some_and(|a| !self.frames.contains(&a)) {
                self.acked = None;
            }
        }
        self.frames.push_back(tick);
    }

    /// It acks frame `tick`. Only a frame it was sent since its full update counts: it no longer
    /// has one from before a jump.
    pub(super) fn ack(&mut self, tick: u32) {
        // A full update still in a reliable transfer is not acked by this, even of the same
        // frame: when it arrives the client drops the frames since.
        if self.keyed.is_some() && self.key_on_its_way() {
            return;
        }
        if self.frames.contains(&tick) {
            self.frames.retain(|t| *t >= tick);
            (self.acked, self.keyed) = (Some(tick), None);
            self.keys_lost = 0;
            // A reliable copy still to come would set the table back to an older change.
            let got = self.reliable_settled();
            self.tables_unacked.retain(|t| t.first.is_none_or(|f| f > tick) || t.place > got);
        }
    }

    /// Whether its full update went unacked for [`KEY_WAIT`], counted from the end of its
    /// reliable transfer if it went in one.
    pub(super) fn key_overdue(&mut self, now: Instant) -> bool {
        if self.keyed.is_some() && self.key_on_its_way() {
            self.keyed = Some(now);
        }
        self.keyed.is_some_and(|at| now.duration_since(at) > KEY_WAIT)
    }

    /// The frame of `tick` as this client gets it: `stream` after the table changes it has not
    /// acked yet. None when there are none to add.
    pub(super) fn with_tables_unacked(&mut self, tick: u32, stream: &BitBuf) -> Option<BitBuf> {
        let again: Vec<&BitBuf> =
            self.tables_unacked.iter().filter(|t| t.first.is_some() || !t.in_datagram).map(|t| &*t.msg).collect();
        let out = (!again.is_empty()).then(|| {
            let mut w = crate::net::bits::BitWriter::new();
            for t in again {
                w.write_buf(t);
            }
            w.write_buf(stream);
            w.finish()
        });
        for t in &mut self.tables_unacked {
            t.first.get_or_insert(tick);
        }
        out
    }

    /// Frame `tick` went without its table changes: they go before its next entities.
    pub(super) fn tables_left_out(&mut self, tick: u32) {
        for t in &mut self.tables_unacked {
            t.first.get_or_insert(tick);
        }
    }

    /// Whether its full update is in a reliable transfer not acked yet.
    pub(super) fn key_on_its_way(&self) -> bool {
        self.key_place.is_some_and(|p| p > self.reliable_settled())
    }

    /// The place of the last reliable message no longer on its way: the client acked it, or it
    /// was dropped. Those after it are in the transfer or in the queue.
    fn reliable_settled(&self) -> u64 {
        self.outgoing.as_ref().map_or(self.queue.left(), Outgoing::after)
    }

    /// Whether reliable data waits to be sent or acked.
    pub(super) fn sending_reliably(&self) -> bool {
        self.outgoing.is_some() || !self.queue.is_empty()
    }

    /// Queues the backlog from the cursor up to the next signon state the client must echo.
    pub(super) fn pump(&mut self, backlog: &Backlog) {
        while !self.held
            && self.gate.is_none()
            && let Some(m) = backlog.get(self.cursor)
        {
            self.queue.push(m.bits.clone());
            self.cursor += 1;
            self.gate = m.gate;
        }
    }

    /// Whether the client is through the backlog and gets messages as they come.
    pub(super) fn caught_up(&self, backlog: &Backlog) -> bool {
        self.phase != Phase::Signon && self.cursor == backlog.len()
    }

    /// Whether the client has acked the whole backlog. Only then can it take entities: a game
    /// client stops on entities of a class whose baseline it lacks.
    pub(super) fn through_backlog(&self, backlog: &Backlog) -> bool {
        self.cursor == backlog.len() && self.queue.is_empty() && self.outgoing.is_none()
    }

    /// The client goes into the game: it gets `notes`, and again once its HUD is up (those sent
    /// with its first entities may come before the HUD).
    pub(super) fn enter_notes(&mut self, notes: &[Arc<BitBuf>], now: Instant) {
        self.queue.extend(notes.iter().cloned());
        self.notes_entered = Some(now + NOTES_AFTER_ENTERING);
    }

    /// Whether the client waits for a full update and can take one.
    pub(super) fn takes_full_update(&self, backlog: &Backlog) -> bool {
        self.phase == Phase::WaitingFull && self.through_backlog(backlog)
    }

    /// The region to send in the packet of sequence `seq`, if a transfer block can go.
    pub(super) fn next_region(&mut self, seq: i32) -> Option<BitBuf> {
        if self.outgoing.is_none() && !self.queue.is_empty() {
            self.outgoing = Some(Outgoing::take(&mut self.queue));
        }
        self.outgoing.as_mut()?.next_block(seq)
    }

    /// Takes a packet from the client: its acks, its signon states and its goodbye. Whether it
    /// is now ready for entities: through its signon, or in the game and asking for a full update
    /// again after [`FULL_UPDATE_GRACE`].
    pub(super) fn read_packet(&mut self, from: SocketAddr, pkt: &Received, now: Instant) -> bool {
        self.last_heard = now;
        if pkt.header.reliable()
            && pkt.reliable_ok
            && let Some(sub) = pkt.subchannel
        {
            self.in_reliable_state ^= 1 << sub;
        }
        if self.acked(&pkt.header) || self.outgoing.is_none() {
            self.unacked_since = None;
        } else {
            self.unacked_since.get_or_insert(now);
        }
        let mut ready = false;
        for stream in &pkt.streams {
            for m in client_messages(&stream.bits) {
                match m {
                    ClientMsg::Signon(s) => {
                        tracing::debug!(
                            "relay: {from} signon {s:?} at {} ms",
                            now.duration_since(self.connected).as_millis()
                        );
                        // From a client told to reconnect, only CONNECTED counts.
                        if self.reconnecting && s != Signon::Connected {
                            continue;
                        }
                        self.past_connected |= s > Signon::Connected;
                        self.reconnecting &= s < Signon::Connected;
                        if self.gate.is_some_and(|g| s >= g) {
                            self.gate = None;
                        }
                        ready |= s >= Signon::Spawn && self.phase == Phase::Signon && self.gate.is_none();
                    }
                    ClientMsg::Tick(messages::FULL_UPDATE_TICK) => {
                        // Not while one is on its way.
                        ready |= self.phase == Phase::Active
                            && self.keyed.is_none()
                            && now.duration_since(self.since) > FULL_UPDATE_GRACE;
                    }
                    ClientMsg::Tick(tick) => {
                        if let Ok(tick) = u32::try_from(tick) {
                            self.ack(tick);
                        }
                    }
                    ClientMsg::Disconnect(reason) => self.gone = Some(reason),
                }
            }
        }
        ready
    }

    /// It got all that was to be sent reliably.
    #[cfg(test)]
    pub(super) fn got_all_reliably(&mut self) {
        self.outgoing = None;
        self.queue.clear();
    }

    /// Reads the client's acks of our transfer blocks from a packet header. Whether a block
    /// arrived.
    pub(super) fn acked(&mut self, h: &Header) -> bool {
        let Some(o) = &mut self.outgoing else { return false };
        let arrived = o.acked(h, &mut self.out_reliable_state);
        if o.done() {
            self.outgoing = None;
        }
        arrived
    }

    /// Whether it does not take its reliable data: its packets acked no block of a transfer for
    /// `limit`, or more waits for it than [`MAX_QUEUED`].
    pub(super) fn takes_no_reliable_data(&mut self, limit: Duration, now: Instant) -> bool {
        if self.outgoing.is_none() {
            self.unacked_since = None;
        }
        self.unacked_since.is_some_and(|t| now.duration_since(t) >= limit) || self.queue.bytes() > MAX_QUEUED
    }

    /// Tells the client to reconnect with `reconnect` (`net_SignonState(CONNECTED)`) in place of
    /// whatever it was still to be sent; it gets no more of the backlog until it says it has.
    pub(super) fn ask_to_reconnect(&mut self, reconnect: &BitBuf) {
        self.queue.clear();
        self.queue.push(reconnect.clone());
        self.gate = Some(Signon::Connected);
        self.past_connected = false;
        self.reconnecting = true;
    }

    /// Told to reconnect, or sent part of a signon, and not through it: another signon would crash
    /// it.
    pub(super) fn mid_signon(&self) -> bool {
        self.reconnecting
            || (self.phase == Phase::Signon
                && (self.past_connected || self.cursor > 0 || !self.queue.is_empty() || self.outgoing.is_some()))
    }

    /// Still signing on, with more to send or an echo to wait for: a paced replay waits for it.
    pub(super) fn has_signon_pending(&self) -> bool {
        self.phase == Phase::Signon && (self.gate.is_some() || !self.queue.is_empty() || self.outgoing.is_some())
    }
}
