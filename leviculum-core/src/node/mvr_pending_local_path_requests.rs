//! #171 mvr: a path request for a destination hosted on a shared-instance
//! client must be answered with the CLIENT's fresh response, not the cache.
//!
//! The reference remembers the requesting interface in
//! `Transport.pending_local_path_requests` when the requested destination's
//! path points at a local client interface (`Transport.path_request`,
//! Transport.py:2924-2932), and when the client's own PATH_RESPONSE arrives
//! it is scheduled for one immediate rebroadcast that reaches the requester
//! (Transport.py:1910-1930, fired by the job loop at :589-622 as a plain
//! announce: `block_rebroadcasts` stays False, `attached_interface` None).
//! The client only sees the request in the first place because the reference
//! forwards path requests to local clients when no other branch answered
//! (Transport.py:3043-3048).
//!
//! We answered from the cached announce (cases 2a/2b of
//! `handle_path_request`) and never forwarded the client's fresh response.
//! Where cache and fresh response differ — rotated ratchet, changed
//! app_data, newer emission timestamp — the requester learned stale data.
//! The emission timestamp is the discriminator the cache genuinely cannot
//! fake: the cached raw bytes carry the OLD emission seconds
//! (payload[74..84] is the random hash, its last 5 bytes the emission
//! timestamp, Transport.py:1755 + :1799), and a stale value can lose the
//! newer-emission comparison at the requester against a copy it already
//! holds, so the request fails while looking answered.

extern crate std;

use std::boxed::Box;
use std::string::String;
use std::vec::Vec;

use rand_core::OsRng;

use crate::announce::build_announce_payload;
use crate::constants::{MTU, PATH_REQUEST_GRACE_MS, TRUNCATED_HASHBYTES};
use crate::destination::{Destination, DestinationType, Direction};
use crate::identity::Identity;
use crate::memory_storage::MemoryStorage;
use crate::node::{NodeCore, NodeCoreBuilder};
use crate::packet::{
    HeaderType, Packet, PacketContext, PacketData, PacketFlags, PacketType, TransportType,
};
use crate::test_utils::{MockClock, MockInterface, TEST_TIME_MS};
use crate::traits::Clock;
use crate::transport::{Action, InterfaceId};

/// KAT from the vendored reference:
/// RNS.Destination.hash(None, "rnstransport", "path", "request").
const PATH_REQUEST_DEST_KAT: [u8; TRUNCATED_HASHBYTES] = [
    0x6b, 0x9f, 0x66, 0x01, 0x4d, 0x98, 0x53, 0xfa, 0xab, 0x22, 0x0f, 0xba, 0x47, 0xd0, 0x27, 0x61,
];

/// Emission seconds baked into the client's REGISTRATION announce (the copy
/// the shared instance caches).
const CACHED_EMISSION_SECS: u64 = 5_000;
/// Emission seconds baked into the client's fresh PATH_RESPONSE. Strictly
/// newer than the cached copy — the field the cache cannot fake.
const FRESH_EMISSION_SECS: u64 = 6_000;

type Node = NodeCore<OsRng, MockClock, MemoryStorage>;

/// Shared instance with one network interface and one local client
/// interface.
fn make_shared_instance(enable_transport: bool) -> (Node, usize, usize) {
    let clock = MockClock::new(TEST_TIME_MS);
    let mut node: Node = NodeCoreBuilder::new()
        .enable_transport(enable_transport)
        .build(OsRng, clock, MemoryStorage::with_defaults());
    let net = node
        .transport
        .register_interface(Box::new(MockInterface::new("net", 0)));
    node.set_interface_name(net, String::from("tcp_server/0.0.0.0:4242"));
    let client = node
        .transport
        .register_interface(Box::new(MockInterface::new("client", 1)));
    node.set_interface_name(client, String::from("Local[rns/default]/0"));
    node.transport.set_local_client(client, true);
    (node, net, client)
}

/// The destination the local client hosts. We hold its identity, playing
/// the client side of the IPC.
fn make_client_destination() -> Destination {
    let identity = Identity::generate(&mut OsRng);
    Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "pendingpr",
        &["client", "hosted"],
    )
    .unwrap()
}

/// Raw announce bytes as the client emits them over the IPC: Header1,
/// hops=0, with a controlled emission timestamp in the random hash.
fn make_client_announce(dest: &Destination, emission_secs: u64, context: PacketContext) -> Vec<u8> {
    let identity = dest.identity().unwrap();
    let payload = build_announce_payload(
        identity,
        dest.hash().as_bytes(),
        dest.name_hash(),
        None,
        Some(b"fresh-app-data"),
        &mut OsRng,
        emission_secs,
    )
    .unwrap();
    let packet = Packet {
        flags: PacketFlags {
            ifac_flag: false,
            header_type: HeaderType::Type1,
            context_flag: false,
            transport_type: TransportType::Broadcast,
            dest_type: DestinationType::Single,
            packet_type: PacketType::Announce,
        },
        hops: 0,
        transport_id: None,
        destination_hash: dest.hash().into_bytes(),
        context,
        data: PacketData::Owned(payload),
    };
    let mut buf = [0u8; MTU];
    let len = packet.pack(&mut buf).unwrap();
    buf[..len].to_vec()
}

/// 32-byte path request payload (dest_hash + tag) from a non-transport
/// network peer.
fn make_path_request(target: &[u8; TRUNCATED_HASHBYTES], tag_byte: u8) -> Vec<u8> {
    let mut pr_data = Vec::new();
    pr_data.extend_from_slice(target);
    pr_data.extend_from_slice(&[tag_byte; TRUNCATED_HASHBYTES]);
    let packet = Packet {
        flags: PacketFlags {
            ifac_flag: false,
            header_type: HeaderType::Type1,
            context_flag: false,
            transport_type: TransportType::Broadcast,
            dest_type: DestinationType::Plain,
            packet_type: PacketType::Data,
        },
        hops: 0,
        transport_id: None,
        destination_hash: PATH_REQUEST_DEST_KAT,
        context: PacketContext::None,
        data: PacketData::Owned(pr_data),
    };
    let mut buf = [0u8; MTU];
    let len = packet.pack(&mut buf).unwrap();
    buf[..len].to_vec()
}

/// Independent recomposition of the emission timestamp from raw announce
/// bytes: payload offset 64+10 is the 10-byte random hash
/// (`Transport.py:1755`), whose last 5 bytes are the big-endian emission
/// seconds (`Transport.py:1799`). Deliberately does NOT call the writer's
/// helper (wire-field-semantics rule).
fn emission_secs_of(raw: &[u8]) -> Option<u64> {
    let parsed = Packet::unpack(raw).ok()?;
    if parsed.flags.packet_type != PacketType::Announce {
        return None;
    }
    let payload = parsed.data.as_slice();
    let ts = payload.get(64 + 10 + 5..64 + 10 + 10)?;
    Some(
        ((ts[0] as u64) << 32)
            | ((ts[1] as u64) << 24)
            | ((ts[2] as u64) << 16)
            | ((ts[3] as u64) << 8)
            | (ts[4] as u64),
    )
}

/// Emission timestamps of every announce for `dest` that reaches the given
/// network interface, across SendPacket and Broadcast actions.
fn emissions_reaching(
    actions: &[Action],
    iface: usize,
    dest: &[u8; TRUNCATED_HASHBYTES],
) -> Vec<u64> {
    let mut out = Vec::new();
    for action in actions {
        let data = match action {
            Action::SendPacket { iface: i, data, .. } if i.0 == iface => data,
            Action::Broadcast {
                data,
                exclude_iface,
                exclude_ifaces,
                ..
            } if exclude_iface.map(|e| e.0) != Some(iface)
                && !exclude_ifaces.iter().any(|e| e.0 == iface) =>
            {
                data
            }
            _ => continue,
        };
        if let Ok(parsed) = Packet::unpack(data) {
            if parsed.destination_hash == *dest {
                if let Some(secs) = emission_secs_of(data) {
                    out.push(secs);
                }
            }
        }
    }
    out
}

/// Register the client's destination on the shared instance: deliver the
/// registration announce, then advance well past the local-registration
/// delay and the announce rate limit and drain the resulting one-shot
/// rebroadcast.
fn register_client_destination(node: &mut Node, client: usize, dest: &Destination) {
    let raw = make_client_announce(dest, CACHED_EMISSION_SECS, PacketContext::None);
    let _ = node.handle_packet(InterfaceId(client), &raw);
    let now = node.transport().clock().now_ms();
    node.transport().clock().set(now + 5_000);
    let _ = node.handle_timeout();
}

/// The #171 red test: a network peer requests the path to a client-hosted
/// destination; the client's fresh PATH_RESPONSE arrives within the response
/// grace. The requester must receive the FRESH announce
/// (Transport.py:1910-1930) — and must NOT be served the stale cached copy,
/// which can lose the newer-emission comparison at the requester and make
/// the answered request fail.
#[test]
fn network_request_for_client_destination_gets_the_clients_fresh_response() {
    let (mut node, net, client) = make_shared_instance(true);
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let mut actions: Vec<Action> = Vec::new();
    assert_eq!(node.transport().pending_local_path_request_count(), 0);

    // Path request from the network peer.
    let request = make_path_request(&dest_hash, 0xC1);
    let out = node.handle_packet(InterfaceId(net), &request);
    actions.extend(out.actions);
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        1,
        "the requesting interface must be recorded against the destination \
         (Transport.py:2926-2932)"
    );

    // The client's fresh PATH_RESPONSE arrives over the IPC 50 ms later —
    // well inside the PATH_REQUEST_GRACE the cached answer waits out.
    let now = node.transport().clock().now_ms();
    node.transport().clock().set(now + 50);
    let fresh = make_client_announce(&dest, FRESH_EMISSION_SECS, PacketContext::PathResponse);
    let out = node.handle_packet(InterfaceId(client), &fresh);
    actions.extend(out.actions);
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        0,
        "the arriving PATH_RESPONSE must consume the pending entry \
         (Transport.py:1916 pops it)"
    );

    // Drive the scheduler: once right after the response, once past the
    // grace (where the stale cached entry would fire), once much later.
    for delta in [10, PATH_REQUEST_GRACE_MS + 100, 5_000] {
        let now = node.transport().clock().now_ms();
        node.transport().clock().set(now + delta);
        let out = node.handle_timeout();
        actions.extend(out.actions);
    }

    let emissions = emissions_reaching(&actions, net, &dest_hash);
    assert!(
        emissions.contains(&FRESH_EMISSION_SECS),
        "the requester must receive the CLIENT's fresh response \
         (Transport.py:2924-2932 records the requesting interface, \
         :1910-1930 forwards the client's PATH_RESPONSE when it arrives); \
         emissions actually sent toward the requester: {emissions:?}"
    );
    assert!(
        !emissions.contains(&CACHED_EMISSION_SECS),
        "the stale cached copy must not answer once the client's fresh \
         response arrived within the grace: a stale emission can lose the \
         newer-emission comparison at the requester, so the request would \
         fail while looking answered; emissions: {emissions:?}"
    );
}

/// Companion red test, the path that lets the client see the request at
/// all: a shared instance with transport DISABLED (the stock `rnsd`
/// drop-in configuration) must forward a network path request to its local
/// clients (Transport.py:3043-3048). Without this the request is dropped
/// outright and the pending-forward mechanism above is unreachable.
#[test]
fn non_transport_shared_instance_forwards_path_request_to_local_clients() {
    let (mut node, net, client) = make_shared_instance(false);
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let request = make_path_request(&dest_hash, 0xC2);
    let out = node.handle_packet(InterfaceId(net), &request);

    let forwarded_to_client = out.actions.iter().any(|a| match a {
        Action::SendPacket { iface, data, .. } if iface.0 == client => Packet::unpack(data)
            .map(|p| {
                p.destination_hash == PATH_REQUEST_DEST_KAT
                    && p.data.as_slice().starts_with(&dest_hash)
            })
            .unwrap_or(false),
        _ => false,
    });
    assert!(
        forwarded_to_client,
        "a non-transport shared instance must forward the path request to \
         its local clients (Transport.py:3043-3048); dropping it leaves \
         client-hosted destinations unreachable from the network"
    );
}

/// The full non-transport chain — the stock `rnsd` drop-in configuration
/// where the reference mechanism actually operates end to end: request in
/// from the network, forwarded to the client (Transport.py:3043-3048),
/// client's fresh PATH_RESPONSE back, forwarded to the requester
/// (Transport.py:1910-1930) as a PLAIN announce (`block_rebroadcasts`
/// stays False at :1871, so the job loop stamps context NONE, :596-597).
/// Without transport there is no cached-answer branch at all, so ONLY the
/// fresh response may reach the requester — the reference agrees exactly.
#[test]
fn non_transport_full_chain_serves_fresh_response_to_requester() {
    let (mut node, net, client) = make_shared_instance(false);
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let mut actions: Vec<Action> = Vec::new();
    let request = make_path_request(&dest_hash, 0xC3);
    let out = node.handle_packet(InterfaceId(net), &request);
    actions.extend(out.actions);

    let now = node.transport().clock().now_ms();
    node.transport().clock().set(now + 50);
    let fresh = make_client_announce(&dest, FRESH_EMISSION_SECS, PacketContext::PathResponse);
    let out = node.handle_packet(InterfaceId(client), &fresh);
    actions.extend(out.actions);

    for delta in [10, PATH_REQUEST_GRACE_MS + 100, 5_000] {
        let now = node.transport().clock().now_ms();
        node.transport().clock().set(now + delta);
        let out = node.handle_timeout();
        actions.extend(out.actions);
    }

    let emissions = emissions_reaching(&actions, net, &dest_hash);
    assert!(
        emissions.contains(&FRESH_EMISSION_SECS),
        "non-transport shared instance must relay the client's fresh \
         response to the requester (Transport.py:1910-1930); emissions: \
         {emissions:?}"
    );
    assert!(
        !emissions.contains(&CACHED_EMISSION_SECS),
        "without transport there is no cached-answer branch; only the fresh \
         response may go out (reference branch order, Transport.py:2943); \
         emissions: {emissions:?}"
    );

    // The forwarded response is a plain announce, not PATH_RESPONSE
    // context: the reference's pending branch leaves block_rebroadcasts
    // False (Transport.py:1871), so the rebroadcast is stamped context
    // NONE (:596-597).
    let forwarded = actions
        .iter()
        .find_map(|a| {
            let data = match a {
                Action::SendPacket { iface, data, .. } if iface.0 == net => data,
                Action::Broadcast { data, .. } => data,
                _ => return None,
            };
            let parsed = Packet::unpack(data).ok()?;
            (parsed.destination_hash == dest_hash
                && emission_secs_of(data) == Some(FRESH_EMISSION_SECS))
            .then_some(parsed)
        })
        .expect("fresh response packet located above");
    assert_eq!(
        forwarded.context,
        PacketContext::None,
        "the pending forward goes out as a plain announce \
         (Transport.py:1871 + :596-597)"
    );
}

/// Adverse case: the client never answers. The requester still gets the
/// cached answer at the grace (graceful fallback), and that answer going
/// out consumes the pending entry (LV-1251). The expiry of an entry no
/// answer consumes is pinned on the non-transport instance below, where no
/// cached answer exists.
#[test]
fn cache_answers_and_consumes_the_entry_when_client_is_silent() {
    let (mut node, net, client) = make_shared_instance(true);
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let request = make_path_request(&dest_hash, 0xC4);
    let _ = node.handle_packet(InterfaceId(net), &request);
    assert_eq!(node.transport().pending_local_path_request_count(), 1);

    // Cached answer fires at the grace.
    let now = node.transport().clock().now_ms();
    node.transport()
        .clock()
        .set(now + PATH_REQUEST_GRACE_MS + 100);
    let out = node.handle_timeout();
    let emissions = emissions_reaching(&out.actions, net, &dest_hash);
    assert!(
        emissions.contains(&CACHED_EMISSION_SECS),
        "with the client silent, the cached copy must still answer at the \
         grace (fallback); emissions: {emissions:?}"
    );
    // One path request gets at most one announce toward the requester
    // (LV-1251). The client's fresh answer may only replace a cached answer
    // that is still unsent; once the cached answer went out, a late fresh
    // answer would be a second announce on every interface, so the entry
    // that would have forwarded it is consumed by the cached answer.
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        0,
        "the cached answer going out consumes the pending entry: a late \
         fresh response must not follow it as a second announce"
    );
}

/// Adverse case on the stock `rnsd` drop-in configuration: transport off,
/// so no cached answer exists to consume the entry, and the client never
/// answers. The pending entry must expire instead of leaking (deliberate
/// bounded-map deviation, see `PENDING_LOCAL_PR_EXPIRY_MS`; the reference
/// culls only on interface departure, Transport.py:645-655).
#[test]
fn unanswered_pending_entry_expires_without_transport() {
    let (mut node, net, client) = make_shared_instance(false);
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let _ = node.handle_packet(InterfaceId(net), &make_path_request(&dest_hash, 0xC9));
    assert_eq!(node.transport().pending_local_path_request_count(), 1);

    let now = node.transport().clock().now_ms();
    node.transport()
        .clock()
        .set(now + PATH_REQUEST_GRACE_MS + 100);
    let _ = node.handle_timeout();
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        1,
        "control: without transport nothing answers, the entry is held"
    );

    let now = node.transport().clock().now_ms();
    node.transport()
        .clock()
        .set(now + crate::constants::PENDING_LOCAL_PR_EXPIRY_MS + 100);
    let _ = node.handle_timeout();
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        0,
        "an unanswered pending entry must expire, not leak"
    );
}

/// Adverse case: two network peers request the same client destination.
/// Like the reference, the pending slot is one per destination (a dict
/// keyed by destination hash, Transport.py:2932 overwrites) — but the
/// forwarded fresh response goes out with `attached_interface` None
/// (:1930), i.e. as a broadcast, so BOTH requesters receive it.
#[test]
fn two_requesters_both_learn_the_fresh_response() {
    let (mut node, net, client) = make_shared_instance(true);
    let net2 = node
        .transport
        .register_interface(Box::new(MockInterface::new("net2", 2)));
    node.set_interface_name(net2, String::from("tcp_server/0.0.0.0:4243"));
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let mut actions: Vec<Action> = Vec::new();
    let out = node.handle_packet(InterfaceId(net), &make_path_request(&dest_hash, 0xC5));
    actions.extend(out.actions);
    let out = node.handle_packet(InterfaceId(net2), &make_path_request(&dest_hash, 0xC6));
    actions.extend(out.actions);
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        1,
        "one pending slot per destination, last requester wins the slot \
         (Transport.py:2932 dict overwrite) — the broadcast forward serves \
         both regardless"
    );

    let now = node.transport().clock().now_ms();
    node.transport().clock().set(now + 50);
    let fresh = make_client_announce(&dest, FRESH_EMISSION_SECS, PacketContext::PathResponse);
    let out = node.handle_packet(InterfaceId(client), &fresh);
    actions.extend(out.actions);

    for delta in [10, PATH_REQUEST_GRACE_MS + 100, 5_000] {
        let now = node.transport().clock().now_ms();
        node.transport().clock().set(now + delta);
        let out = node.handle_timeout();
        actions.extend(out.actions);
    }

    for (iface, name) in [(net, "first requester"), (net2, "second requester")] {
        let emissions = emissions_reaching(&actions, iface, &dest_hash);
        assert!(
            emissions.contains(&FRESH_EMISSION_SECS),
            "{name} must receive the fresh response via the broadcast \
             forward (attached_interface None, Transport.py:1930); \
             emissions: {emissions:?}"
        );
    }
    // NOTE deliberately unasserted: the first requester may additionally
    // receive the first request's cached targeted response, restored from
    // the #170 held slot after the fresh forward fires. The reference
    // behaves identically (held_announces dance, Transport.py:2991-2999 +
    // :630-633), and the stale copy loses the newer-emission comparison at
    // the requester.
}

/// Adverse case: the requesting interface goes down before the client
/// answers. The pending entry is culled with it — the reference's only
/// cleanup of this map (Transport.py:645-655).
#[test]
fn requester_interface_down_culls_pending_entry() {
    let (mut node, net, client) = make_shared_instance(true);
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let _ = node.handle_packet(InterfaceId(net), &make_path_request(&dest_hash, 0xC7));
    assert_eq!(node.transport().pending_local_path_request_count(), 1);

    let _ = node.handle_interface_down(InterfaceId(net));
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        0,
        "an entry whose requesting interface disappeared must be culled \
         (Transport.py:645-655)"
    );
}

/// Adverse case: the client disconnects between request and response. The
/// fresh response can no longer arrive; the already-scheduled cached
/// answer still serves the requester, and sending it consumes the pending
/// entry (LV-1251), so nothing is left for the time bound to drain.
#[test]
fn client_disconnect_after_request_still_answers_from_cache() {
    let (mut node, net, client) = make_shared_instance(true);
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let _ = node.handle_packet(InterfaceId(net), &make_path_request(&dest_hash, 0xC8));
    assert_eq!(node.transport().pending_local_path_request_count(), 1);

    let _ = node.handle_interface_down(InterfaceId(client));

    let now = node.transport().clock().now_ms();
    node.transport()
        .clock()
        .set(now + PATH_REQUEST_GRACE_MS + 100);
    let out = node.handle_timeout();
    let emissions = emissions_reaching(&out.actions, net, &dest_hash);
    assert!(
        emissions.contains(&CACHED_EMISSION_SECS),
        "the cached answer scheduled before the client vanished must still \
         serve the requester; emissions: {emissions:?}"
    );
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        0,
        "the cached answer going out consumes the pending entry"
    );
}

/// Deliberate non-behaviour, pinned per
/// `docs/src/concepts/wire-field-semantics.md` ("deliberate non-behaviours
/// get pins too"): we do NOT skip the response grace when the next hop
/// toward the requested destination sits on a local-client interface.
///
/// The reference does skip it. `Transport.path_request` checks
/// `Transport.is_local_client_interface(Transport.next_hop_interface(
/// destination_hash))` and sets `retransmit_timeout = now`, logging
/// "destination is on a local client interface, rebroadcasting immediately"
/// (Transport.py:2978-2981). We apply the full `PATH_REQUEST_GRACE` in that
/// case, exactly as for any other next hop (Codeberg #172).
///
/// Why the deviation is the better behaviour here, and not merely different:
/// this is the case in which the destination's own host — our
/// shared-instance client — may answer for itself. #171 forwards the request
/// to that client. When the client's fresh PATH_RESPONSE replaces the cached
/// entry is stated once, in the #171 comment in `handle_path_request`
/// (transport.rs). For a client answering at once, as Python-RNS does, the
/// sibling test
/// `network_request_for_client_destination_gets_the_clients_fresh_response`
/// pins that the requester gets the FRESH announce and not the stale cached
/// copy. Firing immediately would put the cached copy on the wire
/// first, whose older emission timestamp can lose the newer-emission
/// comparison at the requester (#155) and fail a request that looks
/// answered. The deviation rule holds on all three counts for such a client:
/// the packet is byte-identical (timing only), the requester is still
/// answered far inside its path-request timeout, and it improves what the
/// requester ends up believing.
///
/// Where a leviculum client's later answer is lost and where it still wins
/// is part of that same #171 comment, not restated here; the pins are
/// `a_client_answer_after_the_cached_answer_adds_no_second_announce` and
/// `a_roaming_requester_gets_a_leviculum_clients_answer_after_the_base_grace`.
///
/// If a later change makes the grace unnecessary here, this test is the
/// place to argue with — not a silent edit.
#[test]
fn client_hosted_destination_keeps_the_response_grace() {
    let (mut node, net, client) = make_shared_instance(true);
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let mut actions: Vec<Action> = Vec::new();
    let out = node.handle_packet(InterfaceId(net), &make_path_request(&dest_hash, 0xD7));
    actions.extend(out.actions);

    // Inside the grace nothing has answered yet. With the reference's
    // `retransmit_timeout = now` the cached copy would already be out.
    let now = node.transport().clock().now_ms();
    node.transport()
        .clock()
        .set(now + PATH_REQUEST_GRACE_MS - 10);
    let out = node.handle_timeout();
    actions.extend(out.actions);
    let early = emissions_reaching(&actions, net, &dest_hash);
    assert!(
        early.is_empty(),
        "the answer for a client-hosted destination waits out the grace; \
         emissions already sent toward the requester: {early:?}"
    );

    // Past the grace it does fire — the check above could go red, it is not
    // a check that can never fail (evidence-and-honesty).
    let now = node.transport().clock().now_ms();
    node.transport().clock().set(now + 20);
    let out = node.handle_timeout();
    actions.extend(out.actions);
    let late = emissions_reaching(&actions, net, &dest_hash);
    assert_eq!(
        late,
        std::vec![CACHED_EMISSION_SECS],
        "once the grace elapsed with no fresh client response, the cached \
         answer serves the requester"
    );
}

/// What one path request for the client-hosted destination puts on the
/// requesting interface when the client answers `response_after_ms` after
/// the request (`None`: never). Drive: request on `net` at t0, the client's
/// fresh PATH_RESPONSE at t0 + `response_after_ms` if it falls before the
/// grace, a scheduler tick at exactly t0 + `PATH_REQUEST_GRACE_MS` (where
/// the cached answer is due), the response if it falls after, then ticks at
/// +10 ms and +5 s. Returns the emission timestamps of every announce for
/// the destination reaching `net`, and the pending count read right after
/// the grace tick.
fn one_request_with_client_answer_at(response_after_ms: Option<u64>) -> (Vec<u64>, usize) {
    let (mut node, net, client) = make_shared_instance(true);
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let mut actions: Vec<Action> = Vec::new();
    let t0 = node.transport().clock().now_ms();
    let out = node.handle_packet(InterfaceId(net), &make_path_request(&dest_hash, 0xE1));
    actions.extend(out.actions);
    assert_eq!(node.transport().pending_local_path_request_count(), 1);

    let fresh = make_client_announce(&dest, FRESH_EMISSION_SECS, PacketContext::PathResponse);
    let early = response_after_ms.filter(|d| *d < PATH_REQUEST_GRACE_MS);
    let late = response_after_ms.filter(|d| *d >= PATH_REQUEST_GRACE_MS);

    if let Some(d) = early {
        node.transport().clock().set(t0 + d);
        let out = node.handle_packet(InterfaceId(client), &fresh);
        actions.extend(out.actions);
    }

    node.transport().clock().set(t0 + PATH_REQUEST_GRACE_MS);
    let out = node.handle_timeout();
    actions.extend(out.actions);
    let pending_after_grace = node.transport().pending_local_path_request_count();

    if let Some(d) = late {
        node.transport().clock().set(t0 + d);
        let out = node.handle_packet(InterfaceId(client), &fresh);
        actions.extend(out.actions);
    }

    for delta in [10, 5_000] {
        let now = node.transport().clock().now_ms();
        node.transport().clock().set(now + delta);
        let out = node.handle_timeout();
        actions.extend(out.actions);
    }

    (
        emissions_reaching(&actions, net, &dest_hash),
        pending_after_grace,
    )
}

/// LV-1251 O1: one path request gets at most one announce of the
/// destination toward the requesting interface. The client's fresh answer
/// may only REPLACE the cached answer while that one is unsent; once the
/// cached answer went out at the grace, the pending entry is consumed and a
/// client answer one millisecond later adds nothing. Our own client waits
/// the same grace before answering (`node/mod.rs`, Block A), so its answer
/// reaches the daemon one IPC round trip after the cached one by
/// construction; before the fix it left as a second, all-interface
/// broadcast (`[5000, 6000]`).
#[test]
fn a_client_answer_after_the_cached_answer_adds_no_second_announce() {
    let (emissions, pending_after_grace) =
        one_request_with_client_answer_at(Some(PATH_REQUEST_GRACE_MS + 1));
    assert_eq!(
        emissions,
        std::vec![CACHED_EMISSION_SECS],
        "one request, one announce toward the requester: the cached answer \
         already went out, the late client answer must not follow it"
    );
    assert_eq!(
        pending_after_grace, 0,
        "the cached answer going out consumes the pending entry"
    );
}

/// LV-1251 O1 control: the client answers one millisecond before the cached
/// answer is due. Exactly one announce, the fresh one (#171 displacement).
#[test]
fn a_client_answer_just_inside_the_grace_replaces_the_cached_answer() {
    let (emissions, _) = one_request_with_client_answer_at(Some(PATH_REQUEST_GRACE_MS - 1));
    assert_eq!(emissions, std::vec![FRESH_EMISSION_SECS]);
}

/// LV-1251 O1 control: the client never answers. Exactly one announce, the
/// cached one.
#[test]
fn a_silent_client_leaves_exactly_the_cached_answer() {
    let (emissions, _) = one_request_with_client_answer_at(None);
    assert_eq!(emissions, std::vec![CACHED_EMISSION_SECS]);
}

/// LV-1251 O1 control: the client answers 50 ms after the request, the
/// timing of the #171 tests. Exactly one announce, the fresh one.
#[test]
fn a_client_answer_at_fifty_ms_replaces_the_cached_answer() {
    let (emissions, _) = one_request_with_client_answer_at(Some(50));
    assert_eq!(emissions, std::vec![FRESH_EMISSION_SECS]);
}

/// LV-1251, the false branch of the interface check: the cached targeted
/// answer toward `net` consumes only an entry recorded for `net`. A second
/// local client asking for the same destination takes the one pending slot
/// with its own interface (case 2a answers it at once and leaves the cached
/// answer toward `net` scheduled); the cached answer firing toward `net`
/// must leave that entry alone.
#[test]
fn a_cached_answer_leaves_another_interfaces_pending_entry() {
    let (mut node, net, client) = make_shared_instance(true);
    let client2 = node
        .transport
        .register_interface(Box::new(MockInterface::new("client2", 2)));
    node.set_interface_name(client2, String::from("Local[rns/default]/1"));
    node.transport.set_local_client(client2, true);

    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let mut actions: Vec<Action> = Vec::new();
    let t0 = node.transport().clock().now_ms();
    let out = node.handle_packet(InterfaceId(net), &make_path_request(&dest_hash, 0xF1));
    actions.extend(out.actions);
    assert_eq!(node.transport().pending_local_path_request_count(), 1);

    node.transport().clock().set(t0 + 10);
    let out = node.handle_packet(InterfaceId(client2), &make_path_request(&dest_hash, 0xF2));
    actions.extend(out.actions);
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        1,
        "the local client's request takes the one pending slot"
    );

    node.transport().clock().set(t0 + PATH_REQUEST_GRACE_MS);
    let out = node.handle_timeout();
    actions.extend(out.actions);

    assert_eq!(
        emissions_reaching(&actions, net, &dest_hash),
        std::vec![CACHED_EMISSION_SECS],
        "positive control: the cached answer toward net went out exactly once"
    );
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        1,
        "the cached answer toward net must not consume an entry recorded for \
         another interface"
    );
}

/// LV-1251, the false branch of the interface check with two network
/// requesters: the request on `net2` (in duty hold) takes the pending slot
/// after the request on `net`. The cached answer that goes out toward `net`
/// must not consume the entry `net2`'s request holds, and `net` gets
/// exactly one announce.
#[test]
fn an_answer_to_another_interface_keeps_the_second_requesters_entry() {
    let (mut node, net, client) = make_shared_instance(true);
    let net2 = node
        .transport
        .register_interface(Box::new(MockInterface::new("net2", 2)));
    node.set_interface_name(net2, String::from("tcp_server/0.0.0.0:4243"));
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);
    // Retire the registration rebroadcast entry so the #170 held slot is free.
    for delta in [3_000, 3_000] {
        let now = node.transport().clock().now_ms();
        node.transport().clock().set(now + delta);
        let _ = node.handle_timeout();
    }

    let mut actions: Vec<Action> = Vec::new();
    let t0 = node.transport().clock().now_ms();
    let out = node.handle_packet(InterfaceId(net), &make_path_request(&dest_hash, 0xA2));
    actions.extend(out.actions);

    node.set_interface_duty_hold(net2, true);
    node.transport().clock().set(t0 + 100);
    let out = node.handle_packet(InterfaceId(net2), &make_path_request(&dest_hash, 0xA3));
    actions.extend(out.actions);
    assert_eq!(node.transport().pending_local_path_request_count(), 1);

    for t in [
        t0 + PATH_REQUEST_GRACE_MS,
        t0 + 100 + PATH_REQUEST_GRACE_MS,
        t0 + 100 + PATH_REQUEST_GRACE_MS + 10,
        t0 + 100 + PATH_REQUEST_GRACE_MS + 20,
    ] {
        node.transport().clock().set(t);
        let out = node.handle_timeout();
        actions.extend(out.actions);
    }

    let to_net = emissions_reaching(&actions, net, &dest_hash);
    let to_net2 = emissions_reaching(&actions, net2, &dest_hash);
    assert!(to_net2.is_empty(), "net2 is in duty hold: {to_net2:?}");
    assert_eq!(
        to_net,
        std::vec![CACHED_EMISSION_SECS],
        "the first requester gets its (restored) cached answer exactly once"
    );
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        1,
        "an answer sent toward net must not consume the entry net2's request holds"
    );
}

/// LV-1251: a cached answer that duty hold suppresses was not sent, so it
/// leaves the pending entry in place, and the requester later gets exactly
/// the client's fresh answer.
#[test]
fn a_cached_answer_suppressed_by_duty_hold_keeps_the_entry() {
    let (mut node, net, client) = make_shared_instance(true);
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let mut actions: Vec<Action> = Vec::new();
    node.set_interface_duty_hold(net, true);
    let t0 = node.transport().clock().now_ms();
    let out = node.handle_packet(InterfaceId(net), &make_path_request(&dest_hash, 0xA1));
    actions.extend(out.actions);
    assert_eq!(node.transport().pending_local_path_request_count(), 1);

    node.transport()
        .clock()
        .set(t0 + PATH_REQUEST_GRACE_MS + 50);
    let out = node.handle_timeout();
    actions.extend(out.actions);
    assert!(
        emissions_reaching(&actions, net, &dest_hash).is_empty(),
        "duty hold: nothing may reach the held interface"
    );
    assert_eq!(
        node.transport().pending_local_path_request_count(),
        1,
        "the cached answer was not sent, so it must not consume the entry"
    );

    node.set_interface_duty_hold(net, false);
    node.transport()
        .clock()
        .set(t0 + PATH_REQUEST_GRACE_MS + 100);
    let fresh = make_client_announce(&dest, FRESH_EMISSION_SECS, PacketContext::PathResponse);
    let out = node.handle_packet(InterfaceId(client), &fresh);
    actions.extend(out.actions);
    for delta in [10, 5_000] {
        let now = node.transport().clock().now_ms();
        node.transport().clock().set(now + delta);
        let out = node.handle_timeout();
        actions.extend(out.actions);
    }
    assert_eq!(
        emissions_reaching(&actions, net, &dest_hash),
        std::vec![FRESH_EMISSION_SECS],
        "after a suppressed cached answer the requester gets exactly the fresh one"
    );
}

/// A request arrives on a roaming-mode interface, whose grace is
/// `PATH_REQUEST_GRACE_MS + PATH_REQUEST_RG_MS`. A leviculum client answers
/// after `PATH_REQUEST_GRACE_MS` (node/mod.rs, Block A), so its answer lands
/// inside the roaming grace, before any cached answer was sent, and the
/// requester gets the fresh copy only. The condition is stated in the #171
/// comment in `handle_path_request` (transport.rs).
#[test]
fn a_roaming_requester_gets_a_leviculum_clients_answer_after_the_base_grace() {
    let (mut node, net, client) = make_shared_instance(true);
    node.set_interface_mode(net, crate::traits::InterfaceMode::Roaming);
    let dest = make_client_destination();
    let dest_hash = dest.hash().into_bytes();
    register_client_destination(&mut node, client, &dest);

    let mut actions: Vec<Action> = Vec::new();
    let t0 = node.transport().clock().now_ms();
    let out = node.handle_packet(InterfaceId(net), &make_path_request(&dest_hash, 0xB7));
    actions.extend(out.actions);
    assert_eq!(node.transport().pending_local_path_request_count(), 1);

    // Where a leviculum client answers: one base grace after the request.
    node.transport().clock().set(t0 + PATH_REQUEST_GRACE_MS + 1);
    let out = node.handle_timeout();
    actions.extend(out.actions);
    assert!(
        emissions_reaching(&actions, net, &dest_hash).is_empty(),
        "roaming grace not yet elapsed, nothing may have reached net"
    );
    let fresh = make_client_announce(&dest, FRESH_EMISSION_SECS, PacketContext::PathResponse);
    let out = node.handle_packet(InterfaceId(client), &fresh);
    actions.extend(out.actions);

    node.transport()
        .clock()
        .set(t0 + PATH_REQUEST_GRACE_MS + crate::constants::PATH_REQUEST_RG_MS + 10);
    let out = node.handle_timeout();
    actions.extend(out.actions);
    for delta in [10, 5_000] {
        let now = node.transport().clock().now_ms();
        node.transport().clock().set(now + delta);
        let out = node.handle_timeout();
        actions.extend(out.actions);
    }

    assert_eq!(
        emissions_reaching(&actions, net, &dest_hash),
        std::vec![FRESH_EMISSION_SECS],
        "roaming requester: the leviculum client's answer arrives inside the grace and replaces the cached one"
    );
}
