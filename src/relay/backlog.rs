//! The backlog: the reliable messages each client is given in order from its signon on, the
//! server's signon and the string table changes since.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;

use super::client::{Client, Phase, TableChange};
use crate::net::bits::BitBuf;
use crate::net::messages::Signon;

/// A reliable message a client signing on needs, and the signon state it waits for after it.
pub(super) struct Entry {
    /// Shared with the queues of the clients it is given to.
    pub(super) bits: Arc<BitBuf>,
    pub(super) gate: Option<Signon>,
}

pub(super) struct Backlog {
    entries: Vec<Entry>,
    /// The string table changes in it, so that none is added twice: a server sends its own again
    /// in each datagram until acked, and the relay adds each of its own once.
    tables: HashSet<Arc<BitBuf>>,
    /// The last string table change added.
    last_table: Option<Arc<BitBuf>>,
    /// While open, every reliable message joins it: from a signon's start until the first
    /// entities after it.
    pub(super) open: bool,
}

/// How a string table change added to the backlog reaches the clients past their signon.
#[derive(Copy, Clone)]
pub(super) enum Delivery {
    /// It came in a datagram's unreliable part, which the clients in the game get as it is; with
    /// `queue`, reliably as well (a demo has it once: a lost datagram would lose it for good).
    InDatagrams { queue: bool },
    /// A jump skipped the stream it was in: reliably.
    Reliably,
}

impl Backlog {
    pub(super) fn new() -> Self {
        Backlog { entries: Vec::new(), tables: HashSet::new(), last_table: None, open: true }
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn get(&self, index: usize) -> Option<&Entry> {
        self.entries.get(index)
    }

    pub(super) fn push(&mut self, bits: impl Into<Arc<BitBuf>>, gate: Option<Signon>) {
        self.entries.push(Entry { bits: bits.into(), gate });
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter()
    }

    /// Adds an entry of a handover's backlog; a string table change is recorded as one.
    pub(super) fn restore(&mut self, bits: BitBuf, gate: Option<Signon>) {
        let bits = Arc::new(bits);
        if super::handover::is_table_change(&bits) {
            self.tables.insert(bits.clone());
            self.last_table = Some(bits.clone());
        }
        self.push(bits, gate);
    }

    /// Empty and open: the next signon starts afresh.
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.tables.clear();
        self.last_table = None;
        self.open = true;
    }

    pub(super) fn has_table_change(&self, msg: &BitBuf) -> bool {
        self.tables.contains(msg)
    }

    /// Forgets these string table changes: each is added again the next time it comes.
    pub(super) fn forget_table_changes<'a>(&mut self, msgs: impl IntoIterator<Item = &'a BitBuf>) {
        for m in msgs {
            self.tables.remove(m);
        }
    }

    /// Adds string table change `msg` and gives it to the clients: those at the end of the backlog
    /// as `delivery` says, the others as they get to it. A change equal to an earlier one is
    /// added too, unless that was the last one added (a server's repeat).
    pub(super) fn add_table_change(
        &mut self,
        msg: &BitBuf,
        clients: &mut HashMap<SocketAddr, Client>,
        delivery: Delivery,
    ) {
        if self.last_table.as_deref() == Some(msg) {
            return;
        }
        let msg = Arc::new(msg.clone());
        self.last_table = Some(msg.clone());
        self.tables.insert(msg.clone());
        self.push(msg.clone(), None);
        for c in clients.values_mut().filter(|c| !c.held) {
            let at_end = c.cursor + 1 == self.len();
            match delivery {
                Delivery::InDatagrams { queue } if c.phase == Phase::Active && at_end => {
                    c.cursor += 1;
                    if queue {
                        let place = c.queue.push(msg.clone());
                        c.tables_unacked.push(TableChange { first: None, in_datagram: true, place, msg: msg.clone() });
                    }
                }
                Delivery::Reliably if c.phase != Phase::Signon && at_end => {
                    let place = c.queue.push(msg.clone());
                    c.cursor += 1;
                    // Before its next entities too: a demo's change to the same table could
                    // come in a datagram first.
                    if c.phase == Phase::Active {
                        c.tables_unacked.push(TableChange { first: None, in_datagram: false, place, msg: msg.clone() });
                    }
                }
                _ => c.pump(self),
            }
        }
    }
}
