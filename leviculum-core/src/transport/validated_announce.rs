//! What a validated announce gives whatever happens to it next (order 2087).
//!
//! A child of `transport.rs`, so `handle_announce_inner` calls one line and
//! the many line citations into that file stay put.

use super::{ReceivedAnnounce, Transport, TRUNCATED_HASHBYTES};
use crate::traits::{Clock, Storage};

impl<C: Clock, S: Storage> Transport<C, S> {
    /// Keep the key and the ratchet of an announce that passed validation,
    /// before any arm decides what it does to the path.
    ///
    /// The reference remembers both inside `Identity.validate_announce`
    /// (`Identity.py:598` the key, `:618-619` the ratchet), which
    /// `Transport.py:1714` calls for every SINGLE announce not for a local
    /// destination, after the ingress hold (`:1705-1707`) and ahead of every path
    /// decision. So a copy each of these arms refuses as a route still gives
    /// back its key and ratchet, here as there:
    /// - over the hop limit (`DropReason::AnnounceOverMaxHops`; reference
    ///   `:1750`);
    /// - a random blob already seen (`DropReason::AnnounceReplay`; `:1772`),
    ///   the relay's cached path answer for a key the table evicted while the
    ///   path stayed;
    /// - a next hop refused for this emission (`refused_next_hop`,
    ///   leviculum#852 and order 1672, ours alone);
    /// - a local client's destination echoed back no newer than our cached
    ///   emission (#374, ours alone);
    /// - rate limited with no path improvement
    ///   (`DropReason::AnnounceRateLimited`);
    /// - not accepted, an older emission or a worse copy of the installed
    ///   one, whose blob is only recorded.
    ///
    /// Left out, as the reference leaves them out: a blackholed identity
    /// (`Identity.py:574-577`), a bad signature or destination hash, an echo
    /// of our own destination (`Transport.py:1709-1714`), and an announce the
    /// ingress limiter holds; a held one is released through here later.
    ///
    /// The key is written only when none is stored, so a stream of echoes
    /// costs no key parse and does not reorder the table; the accepted
    /// announce's event still refreshes it in the node. The ratchet is
    /// refreshed on every validated announce that carries one, as the
    /// reference does, so its expiry runs from the last copy heard.
    pub(super) fn keep_validated_key_and_ratchet(
        &mut self,
        announce: &ReceivedAnnounce,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        now: u64,
    ) {
        if self.storage.get_identity(&dest_hash).is_none() {
            if let Ok(identity) = announce.to_identity() {
                self.storage.set_identity(dest_hash, identity);
            }
        }
        if let Some(ratchet_pub) = announce.ratchet() {
            self.storage
                .remember_known_ratchet(dest_hash, *ratchet_pub, now);
        }
    }
}
