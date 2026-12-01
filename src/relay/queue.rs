//! The reliable messages a client is still to be sent, and the place of each.

use std::ops::Deref;
use std::sync::Arc;

use crate::net::bits::BitBuf;

/// Reliable messages not yet in a transfer. Each has a place: its number among all that were
/// ever queued for the client. Only the queue counts places, and none is used twice, so a
/// message dropped from it is never taken for one queued later. A message given to many clients
/// is shared between their queues.
#[derive(Debug, Default)]
pub(super) struct Queue {
    msgs: Vec<Arc<BitBuf>>,
    /// The size of `msgs`, in bytes.
    bytes: usize,
    /// How many left the queue, into a transfer or dropped: the place of the last of them.
    left: u64,
}

impl Queue {
    /// Queues `msg`, and returns its place.
    pub(super) fn push(&mut self, msg: impl Into<Arc<BitBuf>>) -> u64 {
        let msg = msg.into();
        self.bytes += msg.nbits().div_ceil(8);
        self.msgs.push(msg);
        self.place()
    }

    /// The place of the last message queued.
    pub(super) fn place(&self) -> u64 {
        self.left + self.msgs.len() as u64
    }

    /// The place of the last message that left the queue.
    pub(super) fn left(&self) -> u64 {
        self.left
    }

    /// How many bytes of messages wait.
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// Takes the first `n` messages out, for a transfer.
    pub(super) fn take(&mut self, n: usize) -> Vec<Arc<BitBuf>> {
        self.left += n as u64;
        let taken: Vec<Arc<BitBuf>> = self.msgs.drain(..n).collect();
        self.bytes -= taken.iter().map(|m| m.nbits().div_ceil(8)).sum::<usize>();
        taken
    }

    /// Copies of the messages.
    #[cfg(test)]
    pub(super) fn owned(&self) -> Vec<BitBuf> {
        self.msgs.iter().map(|m| (**m).clone()).collect()
    }

    /// Drops every message.
    pub(super) fn clear(&mut self) {
        let n = self.msgs.len();
        self.take(n);
    }

    /// Drops every message but those equal to `msg`, which count as queued anew.
    pub(super) fn keep_only(&mut self, msg: &BitBuf) {
        let kept = self.msgs.iter().filter(|m| ***m == *msg).count();
        self.clear();
        self.extend(std::iter::repeat_n(Arc::new(msg.clone()), kept));
    }
}

impl Deref for Queue {
    type Target = [Arc<BitBuf>];

    fn deref(&self) -> &[Arc<BitBuf>] {
        &self.msgs
    }
}

impl<M: Into<Arc<BitBuf>>> Extend<M> for Queue {
    fn extend<I: IntoIterator<Item = M>>(&mut self, msgs: I) {
        for msg in msgs {
            self.push(msg);
        }
    }
}

impl<const N: usize> PartialEq<[BitBuf; N]> for Queue {
    fn eq(&self, other: &[BitBuf; N]) -> bool {
        self.msgs.iter().map(|m| &**m).eq(other)
    }
}
