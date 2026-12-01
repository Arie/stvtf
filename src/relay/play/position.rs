//! Where the clients in the game are, as far as what they were sent goes: which frames they may
//! have, whether they wait for a full update, and their clock.

use std::time::Instant;

use super::beams::past_beams;
use super::follow::floor_after;
use crate::decode::Decoder;
use crate::net::bits::BitBuf;
use crate::relay::hub::Hub;

#[derive(Default)]
pub(super) struct Position {
    /// Every client waits for a full update.
    pub(super) rekeyed: bool,
    /// The oldest frame the clients in the game may still have: a game client drops those older
    /// than the base of each delta, and all on a full update.
    pub(super) floor: Option<u32>,
    /// Until when the full update waits, after their clock was put ahead.
    pub(super) flushing: Option<Instant>,
    /// The clients' clock (seconds) at an instant.
    pub(super) clock: Option<(f64, Instant)>,
}

impl Position {
    /// Every client gets a full update.
    pub(super) fn rekey(&mut self, hub: &mut Hub) {
        hub.rekey_all(Instant::now());
        self.rekeyed = true;
        self.floor = None;
    }

    /// The clients sign on to another demo: they have no frame of it, nor a clock.
    pub(super) fn start(&mut self) {
        self.floor = None;
        self.clock = None;
    }

    /// Those waiting got a full update of frame `key` of `dec` and the frames `since`; after a
    /// rekey, their clock is the key's.
    pub(super) fn keyed(&mut self, dec: &Decoder, key: u32, since: &[BitBuf], interval: f32) {
        self.floor = Some(floor_after(self.floor, dec, key, since));
        if std::mem::take(&mut self.rekeyed) {
            self.clock = Some((f64::from(key) * f64::from(interval), Instant::now()));
        }
    }

    /// The tick that puts the clients' clock past their beams, which show until `beams_until`,
    /// before a full update at tick `key` sets it back: only after a rekey (see [`past_beams`]).
    pub(super) fn ahead_of_beams(&self, key: i64, interval: f32, beams_until: f64) -> Option<i32> {
        let (at, since) = self.clock.filter(|_| self.rekeyed)?;
        let now = at + since.elapsed().as_secs_f64();
        past_beams(now, key as f64 * f64::from(interval), beams_until, interval)
    }
}
