//! mvr: one client path request, answered once (#479).
//!
//! ## The field failure this reproduces
//!
//! `hardware/lora_lnode_rncp_bidir_seq` on 36b77078 (2026-11-30, logs
//! `lora_lnode_rncp_bidir_seq_{alpha,beta}_debug_2026-11-30T18-28-11Z.log`):
//! the alpha host ran `rnpath` ONCE per destination (EXEC_ARGV), alpha's
//! board received ONE 67-byte path request over serial each time, and yet
//! beta answered 7 and 3 times. Every request beta answered had its own
//! packet hash, so beta's tag dedup could not merge them: they were
//! alpha's own `retry_pending_discoveries` re-originations, each with a
//! fresh random tag. The first of them fired 1 to 3 ms after the window
//! opened (`SER RX -> 1 actions` at t=30347, `timeout: 1 actions` at
//! t=30348; again at t=161425 / t=161427), because the retry throttle of
//! that time compared against a global `last_discovery_retry_ms`, which the
//! window's opening did not set and which was stale whenever no window had
//! been pending in the last `DISCOVERY_RETRY_INTERVAL_MS`.
//!
//! The second answer then sat in beta's LoRa queue in front of the rncp
//! link proof (beta t=185534, 2.7 s of airtime ahead of the proof at
//! t=188290).
//!
//! ## What is pinned
//!
//! Two boards, both sans-I/O. Alpha's serial (Gateway, a discovering
//! mode) asks once for a destination beta knows. Alpha's ticks run as the
//! board's loop runs them, the first one millisecond after the request.
//! Every path request alpha puts on LoRa inside the first second is
//! delivered to beta, beta is driven past its grace, and beta's targeted
//! answers on LoRa are counted. No loss can have happened in one
//! millisecond, so no retry is warranted there: one request, one answer.

extern crate std;

use std::boxed::Box;
use std::string::String;
use std::vec::Vec;

use rand_core::OsRng;

use crate::constants::{MTU, PATH_REQUEST_GRACE_MS, TRUNCATED_HASHBYTES};
use crate::destination::{Destination, DestinationType, Direction};
use crate::embedded_storage::EmbeddedStorage;
use crate::identity::Identity;
use crate::node::{NodeCore, NodeCoreBuilder};
use crate::packet::{
    HeaderType, Packet, PacketContext, PacketData, PacketFlags, PacketType, TransportType,
};
use crate::test_utils::{MockClock, MockInterface, TEST_TIME_MS};
use crate::traits::{Clock, InterfaceMode, Storage as _};
use crate::transport::{Action, InterfaceId, TickOutput};

type Board = NodeCore<OsRng, MockClock, EmbeddedStorage>;

/// The boards' index order (`leviculum-nrf/src/node_loop.rs`): serial 0,
/// LoRa 1.
const SERIAL: usize = 0;
const LORA: usize = 1;

/// A board as the rig ran it: transport on, serial and LoRa both Gateway
/// (`leviculum-nrf/src/node_loop.rs#build_node`).
fn make_board() -> Box<Board> {
    let mut node = NodeCoreBuilder::new().enable_transport(true).build_boxed(
        OsRng,
        MockClock::new(TEST_TIME_MS),
        EmbeddedStorage::new(),
    );
    for (name, id) in [("serial_usb", 0u8), ("lora_sx1262", 1u8)] {
        let idx = node
            .transport
            .register_interface(Box::new(MockInterface::new(name, id)));
        node.set_interface_name(idx, String::from(name));
    }
    node.set_interface_mode(SERIAL, InterfaceMode::Gateway);
    node.set_interface_mode(LORA, InterfaceMode::Gateway);
    node
}

/// Frames in `out` that reach `iface` (a `SendPacket` to it, or a
/// `Broadcast` not excluding it).
fn frames_onto(out: &TickOutput, iface: usize) -> Vec<Vec<u8>> {
    out.actions
        .iter()
        .filter_map(|a| match a {
            Action::SendPacket { iface: i, data, .. } if i.0 == iface => Some(data.clone()),
            Action::Broadcast {
                data,
                exclude_iface,
                ..
            } if *exclude_iface != Some(InterfaceId(iface)) => Some(data.clone()),
            _ => None,
        })
        .collect()
}

/// Path requests for `dest` among `frames`.
fn path_requests_for(
    pr_hash: &[u8; TRUNCATED_HASHBYTES],
    frames: Vec<Vec<u8>>,
    dest: &[u8; TRUNCATED_HASHBYTES],
) -> Vec<Vec<u8>> {
    frames
        .into_iter()
        .filter(|f| {
            Packet::unpack(f)
                .map(|p| {
                    p.flags.packet_type == PacketType::Data
                        && &p.destination_hash == pr_hash
                        && p.data.as_slice().len() >= TRUNCATED_HASHBYTES
                        && &p.data.as_slice()[..TRUNCATED_HASHBYTES] == dest
                })
                .unwrap_or(false)
        })
        .collect()
}

/// Targeted path responses for `dest` among `frames`.
fn path_responses_for(frames: Vec<Vec<u8>>, dest: &[u8; TRUNCATED_HASHBYTES]) -> usize {
    frames
        .iter()
        .filter(|f| {
            Packet::unpack(f)
                .map(|p| {
                    p.flags.packet_type == PacketType::Announce
                        && p.context == PacketContext::PathResponse
                        && &p.destination_hash == dest
                })
                .unwrap_or(false)
        })
        .count()
}

/// The host's one request, as Python rnsd forwards a local client's
/// `rnpath` onto the serial interface: 48-byte transport form, one tag.
fn host_request(pr_hash: &[u8; TRUNCATED_HASHBYTES], dest: &[u8; TRUNCATED_HASHBYTES]) -> Vec<u8> {
    let mut data = Vec::with_capacity(48);
    data.extend_from_slice(dest);
    data.extend_from_slice(&[0xA8; TRUNCATED_HASHBYTES]);
    data.extend_from_slice(&[0x47; TRUNCATED_HASHBYTES]);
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
        destination_hash: *pr_hash,
        context: PacketContext::None,
        data: PacketData::Owned(data),
    };
    let mut buf = [0u8; MTU];
    let len = packet.pack(&mut buf).unwrap();
    buf[..len].to_vec()
}

/// Beta learns D from its serial host and finishes D's own rebroadcast
/// first, so no pending entry (the #170 hold) plays into the answers.
fn beta_knowing(dest: &mut Destination) -> Box<Board> {
    let mut beta = make_board();
    let ts = beta.transport().clock().now_ms();
    let ann = dest.announce(None, &mut OsRng, ts, ts / 1000).unwrap();
    let mut buf = [0u8; MTU];
    let len = ann.pack(&mut buf).unwrap();
    let _ = beta.handle_packet(InterfaceId(SERIAL), &buf[..len]);
    let d = *dest.hash().as_bytes();
    assert!(
        beta.transport().storage().get_path(&d).is_some(),
        "premise: beta holds a path to D"
    );
    let t0 = beta.transport().clock().now_ms();
    let mut t = t0;
    while beta.transport().storage().get_announce(&d).is_some() {
        t += 1_000;
        assert!(t < t0 + 120_000, "premise: D's rebroadcast completes");
        beta.transport().clock().set(t);
        let _ = beta.handle_timeout();
    }
    beta
}

#[test]
fn one_host_request_is_answered_once() {
    let mut dest = Destination::new(
        Some(Identity::generate(&mut OsRng)),
        Direction::In,
        DestinationType::Single,
        "rnstransport",
        &["probe"],
    )
    .unwrap();
    let d = *dest.hash().as_bytes();
    let mut beta = beta_knowing(&mut dest);
    let mut alpha = make_board();
    let pr_hash = *alpha.transport().path_request_hash();

    // The host asks once; the board's loop ticks a millisecond later and
    // then every 100 ms, up to one second: far inside any retry interval.
    let t0 = alpha.transport().clock().now_ms();
    let out = alpha.handle_packet(InterfaceId(SERIAL), &host_request(&pr_hash, &d));
    let mut onto_lora = path_requests_for(&pr_hash, frames_onto(&out, LORA), &d);
    let mut t = t0 + 1;
    while t < t0 + 1_000 {
        alpha.transport().clock().set(t);
        let out = alpha.handle_timeout();
        onto_lora.extend(path_requests_for(&pr_hash, frames_onto(&out, LORA), &d));
        t += 100;
    }
    assert!(
        !onto_lora.is_empty(),
        "premise: alpha re-originates the request onto LoRa"
    );

    // Everything alpha aired reaches beta; beta runs past its grace.
    let tb = beta.transport().clock().now_ms();
    let mut answers = 0;
    for frame in &onto_lora {
        let out = beta.handle_packet(InterfaceId(LORA), frame);
        answers += path_responses_for(frames_onto(&out, LORA), &d);
    }
    let mut t = tb;
    while t <= tb + PATH_REQUEST_GRACE_MS + 2_000 {
        t += 100;
        beta.transport().clock().set(t);
        let out = beta.handle_timeout();
        answers += path_responses_for(frames_onto(&out, LORA), &d);
    }

    assert_eq!(
        (onto_lora.len(), answers),
        (1, 1),
        "one host request within one second must put ONE path request on \
         LoRa and draw ONE answer; the field run (#479) aired a fresh-tag \
         retry 1 ms after the window opened, beta answered both, and the \
         surplus answer sat in front of the link proof"
    );
}
