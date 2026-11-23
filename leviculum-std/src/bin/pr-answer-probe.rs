//! Path-request answer cost probe (order 2002 step 4).
//!
//! miauhaus measured about 1 ms of lnsd CPU per path request answered
//! from the cache. This probe prices exactly that span on the real
//! `leviculum-core` transport: a local-client interface asks for a
//! destination whose path and cached announce the daemon holds (the arm
//! the mailbox hit 765 times a second), and every `process_incoming` of
//! one request is timed.
//!
//! ```sh
//! pr-answer-probe <rounds> <out-file>
//! ```
//!
//! With `LEVICULUM_EVENT_LOG` set the structured event-log subscriber is
//! installed first, so the same binary prices the answer with and
//! without the sink — and with `LEVICULUM_EVENT_LOG_PACKETS=1` it prices
//! the pre-aggregation behaviour, a journey line per packet. Run all
//! three to tell the answer's own cost from the log's.
//!
//! Reports `ANSWER_US <round> <micros>` per answered request plus a
//! `SUMMARY` line with mean, p50, p95 and max, to `<out-file>`, out of
//! band of the sink under test.

/// The one allocator of every Leviculum program (1805,
/// docs/src/architecture.md "Memory allocator"); `leviculum_alloc::start()`
/// runs first in `main`.
#[global_allocator]
static ALLOC: leviculum_alloc::Global = leviculum_alloc::GLOBAL;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use leviculum_core::constants::{RANDOM_HASHBYTES, TRUNCATED_HASHBYTES};
use leviculum_core::packet::{
    HeaderType, Packet, PacketContext, PacketData, PacketFlags, PacketType, TransportType,
};
use leviculum_core::transport::{Transport, TransportConfig};
use leviculum_core::{Clock, Destination, DestinationType, Direction, Identity, MemoryStorage};
use leviculum_std::event_log::install_global_subscriber;

use rand_core::OsRng;

/// The shared-instance socket the requests arrive on.
const IFACE: usize = 0;

/// Monotonic clock over `Instant`, as `announce-stall-probe`'s — plus an
/// offset the probe advances to roll the per-interface answer-budget
/// window (order 2002) between waves, so every request is ANSWERED and
/// the span under measurement is the answer, not the withholding.
#[derive(Clone)]
struct ProbeClock {
    start: Instant,
    offset_ms: Arc<AtomicU64>,
}

impl Clock for ProbeClock {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64 + self.offset_ms.load(Ordering::Relaxed)
    }
}

/// A valid signed announce on the wire, one fresh destination per call.
fn make_announce_raw(aspect: &str) -> (Vec<u8>, [u8; TRUNCATED_HASHBYTES]) {
    let identity = Identity::generate(&mut OsRng);
    let dest = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "answerprobe",
        &[aspect],
    )
    .expect("destination");
    let id = dest.identity().expect("identity");
    let random_hash = [0x42u8; RANDOM_HASHBYTES];

    let mut payload = Vec::new();
    payload.extend_from_slice(&id.public_key_bytes());
    payload.extend_from_slice(dest.name_hash());
    payload.extend_from_slice(&random_hash);

    let app_data = b"probe";
    let mut signed = Vec::new();
    signed.extend_from_slice(dest.hash().as_bytes());
    signed.extend_from_slice(&id.public_key_bytes());
    signed.extend_from_slice(dest.name_hash());
    signed.extend_from_slice(&random_hash);
    signed.extend_from_slice(app_data);
    let signature = id.sign(&signed).expect("sign");
    payload.extend_from_slice(&signature);
    payload.extend_from_slice(app_data);

    let packet = Packet {
        flags: PacketFlags {
            ifac_flag: false,
            header_type: HeaderType::Type1,
            context_flag: false,
            transport_type: TransportType::Broadcast,
            dest_type: DestinationType::Single,
            packet_type: PacketType::Announce,
        },
        hops: 1,
        transport_id: None,
        destination_hash: dest.hash().into_bytes(),
        context: PacketContext::None,
        data: PacketData::Owned(payload),
    };
    let mut buf = [0u8; 500];
    let len = packet.pack(&mut buf).expect("pack");
    (buf[..len].to_vec(), dest.hash().into_bytes())
}

/// One path request on the wire: requested(16) + tag(16), fresh tag.
fn make_path_request_raw(
    path_request_hash: [u8; TRUNCATED_HASHBYTES],
    requested: [u8; TRUNCATED_HASHBYTES],
    tag_seed: u64,
) -> Vec<u8> {
    let mut data = Vec::with_capacity(32);
    data.extend_from_slice(&requested);
    let mut tag = [0u8; TRUNCATED_HASHBYTES];
    tag[..8].copy_from_slice(&tag_seed.to_be_bytes());
    data.extend_from_slice(&tag);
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
        destination_hash: path_request_hash,
        context: PacketContext::None,
        data: PacketData::Owned(data),
    };
    let mut buf = [0u8; 500];
    let len = packet.pack(&mut buf).expect("pack");
    buf[..len].to_vec()
}

fn main() {
    leviculum_alloc::start();
    let mut args = std::env::args().skip(1);
    let rounds: usize = args
        .next()
        .and_then(|s| s.parse().ok())
        .expect("usage: pr-answer-probe <rounds> <out-file>");
    let out_path = args
        .next()
        .expect("usage: pr-answer-probe <rounds> <out-file>");
    if std::env::var("LEVICULUM_EVENT_LOG").is_ok() {
        install_global_subscriber("info");
    }

    let offset_ms = Arc::new(AtomicU64::new(0));
    let clock = ProbeClock {
        start: Instant::now(),
        offset_ms: Arc::clone(&offset_ms),
    };
    let identity = Identity::generate(&mut OsRng);
    let config = TransportConfig {
        enable_transport: true,
        ..TransportConfig::default()
    };
    let mut transport = Transport::new(config, clock, MemoryStorage::with_defaults(), identity);
    transport.set_interface_ingress_control(IFACE, false);
    transport.set_local_client(IFACE, true);

    // The daemon holds the destination: path entry + cached announce.
    let (announce_raw, requested) = make_announce_raw("pn");
    transport
        .process_incoming(IFACE, &announce_raw)
        .expect("learn announce");
    let _ = transport.drain_events();
    let _ = transport.drain_actions();

    let path_request_hash = *transport.path_request_hash();
    let requests: Vec<Vec<u8>> = (0..rounds)
        .map(|i| make_path_request_raw(path_request_hash, requested, i as u64))
        .collect();

    let mut samples: Vec<u128> = Vec::with_capacity(rounds);
    let mut answered = 0usize;
    let mut report = String::new();
    for (i, raw) in requests.iter().enumerate() {
        // A fresh budget window every wave, so the budget never withholds.
        if i % 50 == 0 {
            offset_ms.fetch_add(10_001, Ordering::Relaxed);
        }
        let started = Instant::now();
        transport
            .process_incoming(IFACE, raw)
            .expect("process path request");
        let took_us = started.elapsed().as_micros();
        answered += transport.drain_actions().len();
        transport.drain_events();
        samples.push(took_us);
        report.push_str(&format!("ANSWER_US {i} {took_us}\n"));
    }

    let mut sorted = samples.clone();
    sorted.sort_unstable();
    let mean: u128 = samples.iter().sum::<u128>() / samples.len().max(1) as u128;
    let p = |q: usize| sorted[(sorted.len() * q / 100).min(sorted.len() - 1)];
    report.push_str(&format!(
        "SUMMARY rounds={rounds} answered={answered} mean_us={mean} p50_us={} p95_us={} max_us={}\n",
        p(50),
        p(95),
        sorted[sorted.len() - 1],
    ));

    std::fs::write(&out_path, report).expect("write report");
}
