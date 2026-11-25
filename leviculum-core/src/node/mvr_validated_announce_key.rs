//! mvr: a validated announce gives back its key and its ratchet on every
//! arm that drops it after validation, and a forged one gives back nothing
//! (order 2087).
//!
//! ## The reference
//!
//! `Identity.validate_announce` remembers the key of every SINGLE announce
//! that validates (`Identity.py:598`) and its ratchet (`Identity.py:618-619`),
//! before any path decision: `Transport.py:1714` calls it ahead of the hop
//! limit (`:1750`) and the random-blob filter (`:1772`), and a repeated
//! SINGLE announce passes the packet filter (`:1376-1379`). It returns
//! `False`, and remembers nothing, for a blackholed identity
//! (`Identity.py:574-577`), a bad signature (`:579`) or a destination hash
//! that does not match the key (`:586`).
//!
//! ## The state
//!
//! A node whose identity table holds one entry: the path to `a` stays
//! installed while `b`'s announce evicts `a`'s key. A relay's cached path
//! answer, a copy of the emission the path was installed from, is the way
//! back to that key. The tests feed copies to every drop arm of
//! `Transport::handle_announce_inner` after validation, and forged copies to
//! the state where the key is written.
//!
//! Sans-I/O, sub-second.

extern crate std;

use std::vec::Vec;

use rand_core::OsRng;

use crate::announce::ReceivedAnnounce;
use crate::constants::{MTU, TRUNCATED_HASHBYTES};
use crate::destination::{Destination, DestinationType, Direction};
use crate::identity::Identity;
use crate::memory_storage::{MemoryStorage, TableCaps};
use crate::node::{NodeCore, NodeCoreBuilder};
use crate::packet::{HeaderType, Packet, PacketContext, PacketData, TransportType};
use crate::storage_types::PathEntry;
use crate::test_utils::{MockClock, TEST_TIME_MS};
use crate::traits::{Clock, Storage};
use crate::transport::{Action, InterfaceId};
use crate::DestinationHash;

type Node = NodeCore<OsRng, MockClock, MemoryStorage>;

const RELAY: [u8; TRUNCATED_HASHBYTES] = [0x77; TRUNCATED_HASHBYTES];

/// A peer owning one destination, optionally with ratchets on.
struct Origin {
    node: Node,
    hash: DestinationHash,
    public_key: [u8; 64],
    identity_hash: [u8; TRUNCATED_HASHBYTES],
}

fn origin(aspect: &'static str, ratchets: bool) -> Origin {
    let mut node = NodeCoreBuilder::new().build(
        OsRng,
        MockClock::new(TEST_TIME_MS),
        MemoryStorage::with_defaults(),
    );
    let identity = Identity::generate(&mut OsRng);
    let public_key = identity.public_key_bytes();
    let mut identity_hash = [0u8; TRUNCATED_HASHBYTES];
    identity_hash.copy_from_slice(&identity.hash()[..TRUNCATED_HASHBYTES]);
    let mut dest = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "keytest",
        &[aspect],
    )
    .unwrap();
    if ratchets {
        node.enable_ratchets(&mut dest).unwrap();
    }
    let hash = *dest.hash();
    node.register_destination(dest);
    Origin {
        node,
        hash,
        public_key,
        identity_hash,
    }
}

impl Origin {
    /// The raw Type-1 announce this origin emits now.
    fn announce(&mut self) -> Vec<u8> {
        let out = self
            .node
            .announce_destination(&self.hash, Some(b"k"))
            .unwrap();
        out.actions
            .into_iter()
            .map(|a| match a {
                Action::Broadcast { data, .. } | Action::SendPacket { data, .. } => data,
            })
            .next()
            .unwrap()
    }

    fn dest(&self) -> [u8; TRUNCATED_HASHBYTES] {
        self.hash.into_bytes()
    }
}

/// A relay's copy of `raw`: header Type 2, its transport id, wire hops 1.
fn relayed(raw: &[u8], context: PacketContext) -> Vec<u8> {
    let mut packet = Packet::unpack(raw).unwrap();
    packet.flags.header_type = HeaderType::Type2;
    packet.flags.transport_type = TransportType::Transport;
    packet.transport_id = Some(RELAY);
    packet.hops = 1;
    packet.context = context;
    pack(&packet)
}

fn pack(packet: &Packet) -> Vec<u8> {
    let mut buf = [0u8; MTU];
    let len = packet.pack(&mut buf).unwrap();
    buf[..len].to_vec()
}

/// Where the signature starts in an announce's data.
fn signature_at(raw: &[u8]) -> usize {
    let packet = Packet::unpack(raw).unwrap();
    64 + 10 + 10 + if packet.flags.context_flag { 32 } else { 0 }
}

/// Flip one byte of the announce data at `at`.
fn flipped(raw: &[u8], at: usize) -> Vec<u8> {
    let mut packet = Packet::unpack(raw).unwrap();
    let mut data = packet.data.as_slice().to_vec();
    data[at] ^= 0x01;
    packet.data = PacketData::Owned(data);
    pack(&packet)
}

/// A stranger's key, signed correctly by the stranger, carrying `raw`'s
/// destination hash, name hash, random blob and app data: the signature
/// holds, the destination hash does not match the key.
fn stranger_signed(raw: &[u8]) -> Vec<u8> {
    let mut packet = Packet::unpack(raw).unwrap();
    let announce = ReceivedAnnounce::from_packet(&packet).unwrap();
    let stranger = Identity::generate(&mut OsRng);
    let key = stranger.public_key_bytes();
    let mut signed = Vec::new();
    signed.extend_from_slice(&packet.destination_hash);
    signed.extend_from_slice(&key);
    signed.extend_from_slice(announce.name_hash());
    signed.extend_from_slice(announce.random_hash());
    signed.extend_from_slice(announce.app_data());
    let signature = stranger.sign(&signed).unwrap();
    let mut data = Vec::new();
    data.extend_from_slice(&key);
    data.extend_from_slice(announce.name_hash());
    data.extend_from_slice(announce.random_hash());
    data.extend_from_slice(&signature);
    data.extend_from_slice(announce.app_data());
    packet.flags.context_flag = false;
    packet.data = PacketData::Owned(data);
    let out = pack(&packet);
    let check = ReceivedAnnounce::from_packet(&Packet::unpack(&out).unwrap()).unwrap();
    assert_eq!(
        check.verify_signature().ok(),
        Some(true),
        "the stranger's own signature holds"
    );
    assert!(
        !check.verify_destination_hash(),
        "and the destination hash does not match"
    );
    out
}

fn node_with_one_identity(transport: bool) -> Node {
    NodeCoreBuilder::new().enable_transport(transport).build(
        OsRng,
        MockClock::new(TEST_TIME_MS),
        MemoryStorage::with_caps(TableCaps {
            identity_cap: 1,
            ..TableCaps::desktop()
        }),
    )
}

fn feed(node: &mut Node, raw: &[u8]) {
    let _ = node.handle_packet(InterfaceId(0), raw);
}

fn key_of(node: &Node, dest: &[u8; TRUNCATED_HASHBYTES]) -> Option<[u8; 64]> {
    node.storage()
        .get_identity(dest)
        .map(|i| i.public_key_bytes())
}

fn ratchet_of(node: &Node, dest: &[u8; TRUNCATED_HASHBYTES]) -> Option<[u8; 32]> {
    node.storage().get_known_ratchet(dest)
}

/// `a`'s path installed from `raw_a`, `a`'s key evicted by `b`'s announce.
fn evicted(node: &mut Node, raw_a: &[u8], a: &Origin, b: &mut Origin) -> PathEntry {
    feed(node, raw_a);
    assert_eq!(
        key_of(node, &a.dest()),
        Some(a.public_key),
        "precondition: a's key learned"
    );
    let raw_b = b.announce();
    feed(node, &raw_b);
    assert!(key_of(node, &b.dest()).is_some());
    assert_eq!(
        key_of(node, &a.dest()),
        None,
        "precondition: b evicted a's key"
    );
    node.get_path_clone(&a.dest())
        .expect("precondition: a's path stays")
}

fn assert_path_unchanged(node: &Node, dest: &[u8; TRUNCATED_HASHBYTES], before: &PathEntry) {
    let after = node.get_path_clone(dest).expect("the path stays");
    assert_eq!(after.hops, before.hops);
    assert_eq!(after.random_blobs, before.random_blobs);
    assert_eq!(after.expires_ms, before.expires_ms);
    assert_eq!(after.next_hop, before.next_hop);
}

/// Feed a forged copy into the evicted state: no key, no ratchet, the path
/// as it was. Then the genuine relayed copy gives back `a`'s own key.
fn forged_copy_binds_nothing(forge: fn(&[u8]) -> Vec<u8>) {
    let mut a = origin("a", true);
    let mut b = origin("b", false);
    let mut node = node_with_one_identity(false);
    let raw_a = a.announce();
    let installed = evicted(&mut node, &raw_a, &a, &mut b);
    let genuine = relayed(&raw_a, PacketContext::PathResponse);
    let ratchet = ratchet_of(&node, &a.dest());
    assert!(
        ratchet.is_some(),
        "precondition: a announces with a ratchet"
    );
    node.storage_mut().expire_known_ratchets(u64::MAX, 0);
    assert_eq!(ratchet_of(&node, &a.dest()), None);

    feed(&mut node, &forge(&genuine));
    assert_eq!(key_of(&node, &a.dest()), None, "a forged copy bound a key");
    assert_eq!(
        ratchet_of(&node, &a.dest()),
        None,
        "a forged copy bound a ratchet"
    );
    assert_path_unchanged(&node, &a.dest(), &installed);

    feed(&mut node, &genuine);
    assert_eq!(
        key_of(&node, &a.dest()),
        Some(a.public_key),
        "control: the genuine copy"
    );
    assert_eq!(
        ratchet_of(&node, &a.dest()),
        ratchet,
        "control: the genuine ratchet"
    );
    assert_path_unchanged(&node, &a.dest(), &installed);
}

#[test]
fn a_replay_with_a_broken_signature_restores_no_key() {
    forged_copy_binds_nothing(|raw| flipped(raw, signature_at(raw) + 63));
}

#[test]
fn a_replay_with_a_flipped_key_byte_restores_no_key() {
    forged_copy_binds_nothing(|raw| flipped(raw, 0));
}

#[test]
fn a_stranger_signing_for_the_destination_restores_no_key() {
    forged_copy_binds_nothing(stranger_signed);
}

#[test]
fn a_blackholed_identity_replay_restores_no_key() {
    let mut a = origin("a", false);
    let mut b = origin("b", false);
    let mut node = node_with_one_identity(false);
    let raw_a = a.announce();
    evicted(&mut node, &raw_a, &a, &mut b);
    let genuine = relayed(&raw_a, PacketContext::PathResponse);

    // The blackhole culls the path along with the key
    // (`Transport::remove_blackholed_paths`, Transport.py:3494-3513), and
    // the refused replay installs none.
    node.blackhole_identity(a.identity_hash, None, None);
    assert!(
        node.get_path_clone(&a.dest()).is_none(),
        "the blackhole left a's path installed"
    );
    feed(&mut node, &genuine);
    assert_eq!(
        key_of(&node, &a.dest()),
        None,
        "a blackholed identity's replay bound its key"
    );
    assert!(
        node.get_path_clone(&a.dest()).is_none(),
        "a blackholed identity's replay installed a path"
    );

    node.unblackhole_identity(&a.identity_hash);
    feed(&mut node, &genuine);
    assert_eq!(
        key_of(&node, &a.dest()),
        Some(a.public_key),
        "control: lifted, the key comes back"
    );
}

/// The relay's cached answer: HEADER_2, transport id, PATH_RESPONSE, one hop
/// more than the installed path, same emission. Refused as a route, it gives
/// back the key and leaves the path as installed.
#[test]
fn a_relayed_path_response_restores_an_evicted_key_and_leaves_the_path() {
    let mut a = origin("a", false);
    let mut b = origin("b", false);
    let mut node = node_with_one_identity(false);
    let raw_a = a.announce();
    let installed = evicted(&mut node, &raw_a, &a, &mut b);
    feed(&mut node, &relayed(&raw_a, PacketContext::PathResponse));
    assert_eq!(key_of(&node, &a.dest()), Some(a.public_key));
    assert_path_unchanged(&node, &a.dest(), &installed);
}

/// `Identity.py:618-619`: the ratchet comes back with the key on the replay
/// arm, and a replay from an origin without one invents none.
#[test]
fn a_replay_restores_the_ratchet_with_the_key() {
    let mut a = origin("a", true);
    let mut b = origin("b", false);
    let mut node = node_with_one_identity(false);
    let raw_a = a.announce();
    let installed = evicted(&mut node, &raw_a, &a, &mut b);
    let ratchet = ratchet_of(&node, &a.dest());
    assert!(
        ratchet.is_some(),
        "precondition: a announces with a ratchet"
    );
    node.storage_mut().expire_known_ratchets(u64::MAX, 0);
    assert_eq!(
        ratchet_of(&node, &a.dest()),
        None,
        "precondition: the ratchet expired"
    );

    feed(&mut node, &raw_a);
    assert_eq!(key_of(&node, &a.dest()), Some(a.public_key));
    assert_eq!(
        ratchet_of(&node, &a.dest()),
        ratchet,
        "the replay gave back no ratchet"
    );
    assert_path_unchanged(&node, &a.dest(), &installed);

    let mut c = origin("c", false);
    let raw_c = c.announce();
    feed(&mut node, &raw_c);
    feed(&mut node, &raw_c);
    assert_eq!(
        ratchet_of(&node, &c.dest()),
        None,
        "a replay without a ratchet made one"
    );
}

/// Over the hop limit (`Transport.py:1750` runs after `:1714`).
#[test]
fn an_announce_over_the_hop_limit_restores_the_key() {
    let mut a = origin("a", false);
    let mut b = origin("b", false);
    let mut node = node_with_one_identity(false);
    let raw_a = a.announce();
    let installed = evicted(&mut node, &raw_a, &a, &mut b);
    let mut far = Packet::unpack(&relayed(&raw_a, PacketContext::None)).unwrap();
    far.hops = 200;
    let drops = node.transport.stats().drops_announce_over_max_hops();
    feed(&mut node, &pack(&far));
    assert_eq!(
        node.transport.stats().drops_announce_over_max_hops(),
        drops + 1,
        "precondition"
    );
    assert_eq!(key_of(&node, &a.dest()), Some(a.public_key));
    assert_path_unchanged(&node, &a.dest(), &installed);
}

/// Two emissions of `a`, the older one returned first in the tuple.
fn older_and_newer(a: &mut Origin) -> (Vec<u8>, Vec<u8>) {
    let older = a.announce();
    a.node.transport.clock().advance(10_000);
    let newer = a.announce();
    (older, newer)
}

/// An older emission at equal hops is not accepted (`transport.rs`, the
/// `None` of the equal-or-fewer arm) and only its blob is recorded.
#[test]
fn an_older_emission_at_equal_hops_restores_the_key() {
    let mut a = origin("a", false);
    let mut b = origin("b", false);
    let mut node = node_with_one_identity(false);
    let (older, newer) = older_and_newer(&mut a);
    let installed = evicted(&mut node, &newer, &a, &mut b);
    feed(&mut node, &older);
    assert_eq!(key_of(&node, &a.dest()), Some(a.public_key));
    let after = node.get_path_clone(&a.dest()).unwrap();
    assert_eq!(after.hops, installed.hops);
    assert_eq!(after.next_hop, installed.next_hop);
}

/// An older emission with more hops (the `None` of the more-hops arm).
#[test]
fn an_older_emission_with_more_hops_restores_the_key() {
    let mut a = origin("a", false);
    let mut b = origin("b", false);
    let mut node = node_with_one_identity(false);
    let (older, newer) = older_and_newer(&mut a);
    let installed = evicted(&mut node, &newer, &a, &mut b);
    feed(&mut node, &relayed(&older, PacketContext::None));
    assert_eq!(key_of(&node, &a.dest()), Some(a.public_key));
    let after = node.get_path_clone(&a.dest()).unwrap();
    assert_eq!(after.hops, installed.hops);
    assert_eq!(after.next_hop, installed.next_hop);
}

/// Rate limited with no path improvement: a transport node heard the newer
/// emission inside the rate window, the older one is dropped.
#[test]
fn a_rate_limited_announce_restores_the_key() {
    let mut a = origin("a", false);
    let mut b = origin("b", false);
    let mut node = node_with_one_identity(true);
    let (older, newer) = older_and_newer(&mut a);
    let installed = evicted(&mut node, &newer, &a, &mut b);
    let drops = node.transport.stats().drops_announce_rate_limited();
    feed(&mut node, &older);
    assert_eq!(
        node.transport.stats().drops_announce_rate_limited(),
        drops + 1,
        "precondition: the rate-limited arm dropped it"
    );
    assert_eq!(key_of(&node, &a.dest()), Some(a.public_key));
    assert_path_unchanged(&node, &a.dest(), &installed);
}

/// A network echo of a local client's destination, not newer than the
/// emission we cached from the client (#374): refused as a route.
#[test]
fn a_stale_echo_of_a_local_client_destination_restores_the_key() {
    let mut a = origin("a", false);
    let mut node = node_with_one_identity(false);
    let raw_a = a.announce();
    let now = node.transport.clock().now_ms();
    node.storage_mut()
        .set_local_client_known_dest(a.dest(), now);
    node.storage_mut()
        .set_announce_cache(a.dest(), raw_a.clone());
    let replays = node.transport.stats().drops_announce_replay();
    feed(&mut node, &relayed(&raw_a, PacketContext::None));
    assert_eq!(
        node.transport.stats().drops_announce_replay(),
        replays + 1,
        "precondition"
    );
    assert!(
        node.get_path_clone(&a.dest()).is_none(),
        "refused as a route"
    );
    assert_eq!(key_of(&node, &a.dest()), Some(a.public_key));
}

/// Audit 2087 (second auditor): the helper now refreshes the ratchet on
/// the blob-replay and over-hop arms. A copy whose ratchet bytes were
/// changed must not replace a stored ratchet on either arm; the genuine
/// copy restores an expired one. Helpers: `origin`, `relayed`, `pack`,
/// `flipped`, `node_with_one_identity`, `feed`, `key_of`, `ratchet_of`,
/// `assert_path_unchanged` (this file).
#[test]
fn audit2087_a_forged_ratchet_replaces_no_known_ratchet_on_any_arm() {
    let mut a = origin("a", true);
    let mut node = node_with_one_identity(false);
    let raw_a = a.announce();
    feed(&mut node, &raw_a);
    let key = key_of(&node, &a.dest());
    let ratchet = ratchet_of(&node, &a.dest());
    assert_eq!(key, Some(a.public_key), "precondition: key learned");
    assert!(ratchet.is_some(), "precondition: ratchet learned");
    let before = node.get_path_clone(&a.dest()).expect("precondition: path");
    let ratchet_at = 64 + 10 + 10;

    let replay_forged = flipped(&relayed(&raw_a, PacketContext::PathResponse), ratchet_at);
    feed(&mut node, &replay_forged);
    let mut far = Packet::unpack(&relayed(&raw_a, PacketContext::None)).unwrap();
    far.hops = 200;
    let far_genuine = pack(&far);
    let far_forged = flipped(&far_genuine, ratchet_at);
    feed(&mut node, &far_forged);

    assert_eq!(
        ratchet_of(&node, &a.dest()),
        ratchet,
        "a forged ratchet replaced the known one"
    );
    assert_eq!(
        key_of(&node, &a.dest()),
        key,
        "a forged copy changed the key"
    );
    assert_path_unchanged(&node, &a.dest(), &before);

    node.storage_mut().expire_known_ratchets(u64::MAX, 0);
    assert_eq!(ratchet_of(&node, &a.dest()), None, "precondition: expired");
    feed(&mut node, &far_forged);
    assert_eq!(
        ratchet_of(&node, &a.dest()),
        None,
        "a forged over-hop copy bound a ratchet"
    );
    feed(&mut node, &far_genuine);
    assert_eq!(
        ratchet_of(&node, &a.dest()),
        ratchet,
        "control: the genuine over-hop copy gives the ratchet back"
    );
}

/// Audit 2087 (second auditor): a blackholed ratcheted identity gets back
/// neither key nor ratchet from its genuine copies on any arm; lifted, it
/// gets both. Helpers: `origin`, `evicted`, `relayed`, `pack`,
/// `node_with_one_identity`, `feed`, `key_of`, `ratchet_of` (this file).
#[test]
fn audit2087_a_blackholed_identity_gets_back_neither_key_nor_ratchet() {
    let mut a = origin("a", true);
    let mut b = origin("b", false);
    let mut node = node_with_one_identity(false);
    let raw_a = a.announce();
    let _ = evicted(&mut node, &raw_a, &a, &mut b);
    let ratchet = ratchet_of(&node, &a.dest());
    assert!(
        ratchet.is_some(),
        "precondition: a announces with a ratchet"
    );
    node.storage_mut().expire_known_ratchets(u64::MAX, 0);
    assert_eq!(ratchet_of(&node, &a.dest()), None, "precondition: expired");

    node.blackhole_identity(a.identity_hash, None, None);
    let mut far = Packet::unpack(&relayed(&raw_a, PacketContext::None)).unwrap();
    far.hops = 200;
    let copies = [
        raw_a.clone(),
        relayed(&raw_a, PacketContext::PathResponse),
        pack(&far),
    ];
    for copy in &copies {
        feed(&mut node, copy);
        assert_eq!(
            key_of(&node, &a.dest()),
            None,
            "a blackholed identity got its key back"
        );
        assert_eq!(
            ratchet_of(&node, &a.dest()),
            None,
            "a blackholed identity got its ratchet back"
        );
    }

    node.unblackhole_identity(&a.identity_hash);
    feed(&mut node, &copies[2]);
    assert_eq!(
        key_of(&node, &a.dest()),
        Some(a.public_key),
        "control: lifted, the key comes back"
    );
    assert_eq!(
        ratchet_of(&node, &a.dest()),
        ratchet,
        "control: lifted, the ratchet comes back"
    );
}

/// Audit 2087 (second auditor): the forged-copy tests attack only the
/// blob-replay arm. The key writer now sits before every arm, so forged
/// copies routed to the over-hop arm and the older-emission arm must bind
/// nothing either. Helpers: `origin`, `older_and_newer`, `evicted`,
/// `relayed`, `pack`, `flipped`, `signature_at`, `stranger_signed`,
/// `node_with_one_identity`, `feed`, `key_of`, `assert_path_unchanged`
/// (this file).
#[test]
fn audit2087_forged_copies_on_the_other_arms_bind_no_key() {
    let mut a = origin("a", false);
    let mut b = origin("b", false);
    let mut node = node_with_one_identity(false);
    let (older, newer) = older_and_newer(&mut a);
    let installed = evicted(&mut node, &newer, &a, &mut b);
    let mut far = Packet::unpack(&relayed(&newer, PacketContext::None)).unwrap();
    far.hops = 200;
    let far = pack(&far);
    let forged = [
        stranger_signed(&far),
        flipped(&far, 0),
        stranger_signed(&older),
        flipped(&older, signature_at(&older) + 63),
    ];
    for copy in &forged {
        feed(&mut node, copy);
        assert_eq!(
            key_of(&node, &a.dest()),
            None,
            "a forged copy on another arm bound a key"
        );
    }
    assert_path_unchanged(&node, &a.dest(), &installed);

    feed(&mut node, &far);
    assert_eq!(
        key_of(&node, &a.dest()),
        Some(a.public_key),
        "control: the genuine over-hop copy gives back the key"
    );
}
