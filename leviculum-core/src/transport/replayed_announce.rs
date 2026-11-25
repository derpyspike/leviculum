//! What a valid announce refused as a replay still gives (order 2081).
//!
//! A child of `transport.rs`, so the replay arm of `handle_announce_inner`
//! stays one line and the many line citations into that file stay put.

use super::{DropReason, ReceivedAnnounce, Transport, TRUNCATED_HASHBYTES};
use crate::traits::{Clock, Storage};

impl<C: Clock, S: Storage> Transport<C, S> {
    /// Count a valid announce the random-blob filter refused, and keep its
    /// identity if the table has none for the destination.
    ///
    /// Refused as a route, not as a key. The caller checked the signature
    /// and the destination hash, and the reference remembers the identity
    /// of such an announce before its own blob filter refuses the copy
    /// (`Identity.py:598`, reached from `Transport.py:1714` ahead of
    /// `:1772`; a repeated SINGLE announce passes the packet filter at
    /// `:1376-1379`). A relay's cached path answer is exactly such a copy,
    /// and it is the only way back to a key the identity table evicted
    /// while the path stayed. Written only when missing, so a stream of
    /// echoes costs no key parse and does not reorder the table.
    pub(super) fn drop_replay_keeping_its_key(
        &mut self,
        announce: &ReceivedAnnounce,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
    ) {
        if self.storage.get_identity(&dest_hash).is_none() {
            if let Ok(identity) = announce.to_identity() {
                self.storage.set_identity(dest_hash, identity);
            }
        }
        self.stats.record_drop(DropReason::AnnounceReplay);
    }
}
