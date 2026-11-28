//! LV-1014: an idle non-transport daemon grows by every destination the
//! network announces to it, until the desktop ceilings stop it.
//!
//! ## What was measured
//!
//! A release lnsd of master (a7c214277), `enable_transport = False`, one
//! TCP client interface to leviculum.network:4242, one shared-instance
//! client (`loquax tui`), census on SIGUSR1 every minute for 9 minutes:
//! anonymous memory 2.3 MB to 5.0 MB, about 345 kB/min or 20.7 MB/h, the
//! rate LV-1014 reports for the nightly of 2026-11-06. The same window
//! without the client grew 290 kB/min with the same table counts, so the
//! client is not what feeds it. What grows is one entry per newly heard
//! destination, about 65 a minute, in `known_identities`,
//! `announce_cache` (the whole raw announce, in memory), `path_table` and
//! `remembered_at`, beside the packet hash and path request tag caches.
//! None of these has a ceiling below `TableCaps::desktop` (50 000
//! identities and destinations, 32 768 paths), which the daemon sizes
//! from an eighth of the host's RAM, so the fill runs for about 13 hours
//! at that rate before it levels off.
//!
//! ## The two pins
//!
//! The first test is the growth: N heard destinations leave every holder
//! at N, and the tracked bytes grow with N. The second is its bound: with
//! a ceiling of C below N, every holder stands at C. What C a daemon
//! that forwards nothing should hold is the decision of the next order;
//! this file pins the mechanism the measurement named.
//!
//! Sans-I/O: 1 node, 1 mock interface, deterministic, sub-second.

extern crate std;

use std::string::String;
use std::vec::Vec;

use rand_core::OsRng;

use crate::constants::MTU;
use crate::destination::{Destination, DestinationType, Direction};
use crate::identity::Identity;
use crate::memory_storage::{MemoryStorage, TableCaps};
use crate::node::{NodeCore, NodeCoreBuilder};
use crate::test_utils::{MockClock, MockInterface, TEST_TIME_MS};
use crate::traits::{Clock, Storage};
use crate::transport::InterfaceId;

type Node = NodeCore<OsRng, MockClock, MemoryStorage>;

/// The tables one heard destination adds an entry to on a leaf node.
const HOLDERS: [&str; 3] = ["known_identities", "announce_cache", "path_table"];

/// A leaf node as lnsd runs it on a desktop: no transport, the given caps.
fn make_leaf_node(storage: MemoryStorage) -> (Node, usize) {
    let clock = MockClock::new(TEST_TIME_MS);
    let mut node = NodeCoreBuilder::new()
        .enable_transport(false)
        .build(OsRng, clock, storage);
    let idx = node
        .transport
        .register_interface(std::boxed::Box::new(MockInterface::new("tcp", 0)));
    node.set_interface_name(idx, String::from("tcp"));
    (node, idx)
}

/// One announce of a destination the node has never heard.
fn fresh_announce(n: usize) -> Vec<u8> {
    let identity = Identity::generate(&mut OsRng);
    let suffix = std::format!("d{n}");
    let mut dest = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "lv1014",
        &[suffix.as_str()],
    )
    .unwrap();
    let ann = dest
        .announce(None, &mut OsRng, TEST_TIME_MS, TEST_TIME_MS / 1000)
        .unwrap();
    let mut buf = [0u8; MTU];
    let len = ann.pack(&mut buf).unwrap();
    buf[..len].to_vec()
}

/// The network's announces, one new destination a second, as on the wire.
fn hear(node: &mut Node, iface: usize, count: usize) {
    for n in 0..count {
        let now = node.transport().clock().now_ms();
        node.transport().clock().set(now + 1_000);
        let _ = node.handle_packet(InterfaceId(iface), &fresh_announce(n));
        let _ = node.handle_timeout();
    }
}

fn entries(node: &Node, name: &str) -> usize {
    node.transport()
        .storage()
        .collection_counts()
        .into_iter()
        .find(|c| c.name == name)
        .map(|c| c.entries)
        .unwrap_or_else(|| panic!("the storage names {name}"))
}

fn tracked_bytes(node: &Node) -> u64 {
    node.transport().storage().diagnostic_dump().1
}

/// THE growth: every heard destination stays, in every holder, under the
/// desktop ceilings lnsd runs with.
#[test]
fn every_heard_destination_stays_in_each_holder_under_desktop_caps() {
    let (mut node, iface) = make_leaf_node(MemoryStorage::with_defaults());

    hear(&mut node, iface, 32);
    let bytes_32 = tracked_bytes(&node);
    hear(&mut node, iface, 32);
    let bytes_64 = tracked_bytes(&node);

    for name in HOLDERS {
        assert_eq!(
            entries(&node, name),
            64,
            "{name}: one entry per heard destination, none let go"
        );
    }
    // The tracked bytes grow with the destinations: the second 32 cost
    // about what the first 32 did, more than a raw announce apiece.
    let per_destination = (bytes_64 - bytes_32) / 32;
    assert!(
        per_destination > 500,
        "each heard destination pins its identity, its announce and its path: \
         {per_destination} tracked bytes"
    );
}

/// THE bound: the same stream stops at the ceiling and stays there.
#[test]
fn heard_destinations_stop_at_the_ceiling() {
    const CAP: usize = 16;
    let caps = TableCaps {
        identity_cap: CAP,
        destination_cap: CAP,
        path_cap: CAP,
        ..TableCaps::desktop()
    };
    let (mut node, iface) = make_leaf_node(MemoryStorage::with_caps(caps));

    hear(&mut node, iface, 4 * CAP);
    let bytes_at_cap = tracked_bytes(&node);
    hear(&mut node, iface, 2 * CAP);

    for name in HOLDERS {
        assert_eq!(entries(&node, name), CAP, "{name} holds at its ceiling");
    }
    let bytes_later = tracked_bytes(&node);
    assert!(
        bytes_later <= bytes_at_cap + bytes_at_cap / 4,
        "past the ceiling the tables stop growing: {bytes_at_cap} then {bytes_later}"
    );
}
