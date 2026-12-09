//! How long the event loop holds the core lock at its head, against a full
//! announce table and a steady packet stream (LV-1454).
//!
//! Compiled only with the `lock-probe` feature, which also compiles in the
//! probes in `run_event_loop` (`super::super::lock_probe`). Run it in release
//! and read the `LOCK_PROBE` lines:
//!
//! ```text
//! cargo test -p leviculum-std --release --features lock-probe --lib \
//!     lock_probe_bench -- --nocapture --test-threads=1
//! ```
//!
//! Each run builds a fresh transport node, fills its announce table with
//! `announces` entries whose retransmit lies an hour away (walked by every
//! `next_deadline()`, never acted on inside the run), starts the real event
//! loop, and feeds `PACKETS_PER_SEC` distinct DATA packets a second for
//! `FEED_SECS` seconds through the interface's incoming channel. The DATA
//! packets go to a destination the node has no path for, so the core drops
//! each after its checks; the stream is the same on every run.

use super::*;
use crate::driver::lock_probe;
use std::sync::atomic::Ordering;

const PACKETS_PER_SEC: u64 = 1_000;
const FEED_SECS: u64 = 10;
/// The positive control's busy-wait inside the head's lock.
const CONTROL_SPIN_NS: usize = 20_000;

/// One DATA packet, header type 1, broadcast, single, to a destination no
/// path names; `seq` makes each packet hash distinct.
fn data_packet(seq: u64) -> Vec<u8> {
    let mut raw = vec![0x00, 0x00];
    raw.extend_from_slice(&[0xEE; TRUNCATED_HASHBYTES]);
    raw.push(0x00);
    raw.extend_from_slice(&seq.to_be_bytes());
    raw.extend_from_slice(&[0x5A; 56]);
    raw
}

fn fill_announce_table(core: &Arc<Mutex<StdNodeCore>>, announces: usize) {
    let mut guard = core.lock_recover();
    let now = guard.now_ms();
    let far = now + 3_600_000;
    for i in 0..announces {
        let mut hash = [0u8; TRUNCATED_HASHBYTES];
        hash[..8].copy_from_slice(&(i as u64).to_be_bytes());
        hash[8] = 0xA1;
        StorageTrait::set_announce(
            guard.storage_mut(),
            hash,
            leviculum_core::storage_types::AnnounceEntry {
                timestamp_ms: now,
                hops: 2,
                retries: 0,
                retransmit_at_ms: Some(far + i as u64),
                raw_packet: vec![0x11; 167],
                receiving_interface_index: 0,
                target_interface: None,
                local_rebroadcasts: 0,
                block_rebroadcasts: false,
            },
        );
    }
}

fn announce_count(core: &Arc<Mutex<StdNodeCore>>) -> usize {
    let guard = core.lock_recover();
    let mut n = 0;
    StorageTrait::for_each_announce(guard.storage(), &mut |_, _| n += 1);
    n
}

fn take(samples: &std::sync::Mutex<Vec<u64>>) -> Vec<u64> {
    samples
        .lock()
        .map(|mut s| std::mem::take(&mut *s))
        .unwrap_or_default()
}

fn quantile(sorted: &[u64], q: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[idx]
}

struct Spans {
    n: usize,
    p50: u64,
    p95: u64,
    max: u64,
    sum: u64,
}

fn spans(mut v: Vec<u64>) -> Spans {
    v.sort_unstable();
    Spans {
        n: v.len(),
        p50: quantile(&v, 0.50),
        p95: quantile(&v, 0.95),
        max: v.last().copied().unwrap_or(0),
        sum: v.iter().sum(),
    }
}

async fn run(label: &str, announces: usize, spin_ns: usize) {
    let (core, _td) = shared_test_core();
    fill_announce_table(&core, announces);
    let cached_before = announce_count(&core);

    let mut harness = spawn_flush_loop(Arc::clone(&core), 3600);
    let mut out_rx = std::mem::replace(&mut harness.out_rx, mpsc::channel(1).1);
    let drain = tokio::spawn(async move { while out_rx.recv().await.is_some() {} });
    tokio::time::sleep(Duration::from_millis(200)).await;
    lock_probe::HEAD_SPIN_NS.store(spin_ns, Ordering::Relaxed);
    let _ = take(&lock_probe::HEAD_NS);
    let _ = take(&lock_probe::PACKET_NS);

    let total = PACKETS_PER_SEC * FEED_SECS;
    let mut tick = tokio::time::interval(Duration::from_micros(1_000_000 / PACKETS_PER_SEC));
    let started = std::time::Instant::now();
    for seq in 0..total {
        tick.tick().await;
        harness
            ._in_tx
            .send(crate::interfaces::IncomingPacket {
                data: data_packet(seq),
                peer: None,
                radio: None,
            })
            .await
            .expect("loop is live");
    }
    let fed_secs = started.elapsed().as_secs_f64();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while lock_probe::PACKET_NS.lock().map(|s| s.len()).unwrap_or(0) < total as usize
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let handled_secs = started.elapsed().as_secs_f64();
    let head = spans(take(&lock_probe::HEAD_NS));
    let packet = spans(take(&lock_probe::PACKET_NS));
    lock_probe::HEAD_SPIN_NS.store(0, Ordering::Relaxed);
    let cached_after = announce_count(&core);

    harness.shutdown_tx.send(true).expect("loop is live");
    harness.loop_handle.await.expect("loop exits cleanly");
    drain.abort();

    let per_packet_ns = if packet.n == 0 {
        0
    } else {
        (head.sum + packet.sum) / packet.n as u64
    };
    println!(
        "LOCK_PROBE run={label} announces_before={cached_before} announces_after={cached_after} \
         spin_ns={spin_ns} rate_pps={PACKETS_PER_SEC} fed={total} fed_secs={fed_secs:.2} \
         handled={} handled_pps={:.0} head_turns={} \
         head_p50_ns={} head_p95_ns={} head_max_ns={} head_mean_ns={} \
         packet_p50_ns={} packet_p95_ns={} packet_max_ns={} packet_mean_ns={} \
         lock_ns_per_packet={per_packet_ns}",
        packet.n,
        packet.n as f64 / handled_secs,
        head.n,
        head.p50,
        head.p95,
        head.max,
        head.sum / head.n.max(1) as u64,
        packet.p50,
        packet.p95,
        packet.max,
        packet.sum / packet.n.max(1) as u64,
    );
    assert_eq!(packet.n as u64, total, "{label}: every fed packet handled");
    assert_eq!(cached_before, announces, "{label}: announce table filled");
    assert_eq!(
        cached_after, announces,
        "{label}: announce table unchanged by the run"
    );
}

/// The measurement: 1000 and 5000 cached announces, then the positive
/// control (a busy-wait of `CONTROL_SPIN_NS` inside the head's lock at 1000)
/// which must move the head's span by about that much.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn head_lock_span_under_steady_packet_input() {
    run("a1000", 1_000, 0).await;
    run("a5000", 5_000, 0).await;
    run("a1000-control", 1_000, CONTROL_SPIN_NS).await;
}
