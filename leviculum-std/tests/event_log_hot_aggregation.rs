//! The event-log FILE counts the hot per-packet events instead of
//! writing a line per packet (order 2002).
//!
//! The miauhaus field log of 2026-11-22 grew 19 GB a day, and 98.6 % of
//! its lines were `PKT_TX`/`PKT_RX` (176,389 of 178,874 in the kept
//! sample) — per-packet detail for local-client traffic nobody was
//! investigating. A daemon whose event log is ON must write an amount
//! one can leave on for months: the journey events `PKT_RX`, `PKT_TX`,
//! `PKT_FORWARD` and `DEDUP_DROP` are counted and the file gets one
//! `PKT_COUNTS` line per window (and one on flush), unless the operator
//! sets `LEVICULUM_EVENT_LOG_PACKETS=1` for an investigation that needs
//! every packet.
//!
//! Driven through the real file sink from a second process
//! (`event-log-helper`), as the multiprocess and rotation tests do: the
//! aggregation lives between the tracing layer and the file, so only a
//! real `LEVICULUM_EVENT_LOG` run exercises it. Test captures keep every
//! line either way, which is why this cannot be asserted in-process.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Locate the compiled `event-log-helper`, building it if missing.
/// Deliberately the same resolution `event_log_multiprocess.rs` uses.
fn helper_bin() -> PathBuf {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.join("target"));
    let triple = std::env::var("CARGO_BUILD_TARGET")
        .unwrap_or_else(|_| "x86_64-unknown-linux-musl".to_string());

    let candidates = [
        target_dir
            .join(&triple)
            .join("debug")
            .join("event-log-helper"),
        target_dir.join("debug").join("event-log-helper"),
    ];
    for c in &candidates {
        if c.exists() {
            return c.clone();
        }
    }
    let status = Command::new(env!("CARGO"))
        .args(["build", "--bin", "event-log-helper", "-p", "leviculum-std"])
        .status()
        .expect("cargo build for event-log-helper");
    assert!(status.success(), "cargo build failed");
    candidates
        .iter()
        .find(|c| c.exists())
        .unwrap_or_else(|| panic!("event-log-helper not found after build"))
        .clone()
}

/// Run the helper in packet mode and return the event-log file's lines.
fn run_helper(packets: u64, per_packet_switch: bool) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!(
        "lev-hot-agg-{}-{}",
        std::process::id(),
        per_packet_switch
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let log = dir.join("events.log");
    let _ = std::fs::remove_file(&log);

    let mut cmd = Command::new(helper_bin());
    cmd.args(["0", "0"])
        .env("LEVICULUM_EVENT_LOG", &log)
        .env("LEVICULUM_EVENT_NODE", "hot-agg")
        .env("LEVICULUM_HELPER_PACKETS", packets.to_string());
    if per_packet_switch {
        cmd.env("LEVICULUM_EVENT_LOG_PACKETS", "1");
    }
    let status = cmd.status().expect("run event-log-helper");
    assert!(status.success(), "helper exited {status}");

    let text = std::fs::read_to_string(&log).expect("read event log");
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let _ = std::fs::remove_dir_all(&dir);
    lines
}

/// Default: the file carries no per-packet line, one `PKT_COUNTS` with
/// the window's counts (written by the shutdown flush here, since the
/// helper lives far less than a window), and the cold event untouched.
#[test]
fn hot_packet_events_become_one_counts_line() {
    let lines = run_helper(5, false);
    let pkt_rx = lines.iter().filter(|l| l.starts_with("PKT_RX ")).count();
    let counts: Vec<&String> = lines
        .iter()
        .filter(|l| l.starts_with("PKT_COUNTS "))
        .collect();
    assert_eq!(
        pkt_rx, 0,
        "no per-packet line may reach the file without the switch:\n{lines:#?}"
    );
    assert_eq!(
        counts.len(),
        1,
        "exactly one aggregate line for one short window:\n{lines:#?}"
    );
    assert!(
        counts[0].contains("pkt_rx=5"),
        "the aggregate carries the count: {}",
        counts[0]
    );
    assert!(
        lines.iter().any(|l| l.starts_with("HELPER_TICK ")),
        "cold events still get their line:\n{lines:#?}"
    );
}

/// `LEVICULUM_EVENT_LOG_PACKETS=1`: the investigation switch restores a
/// line per packet and writes no aggregate.
#[test]
fn the_packets_switch_restores_per_packet_lines() {
    let lines = run_helper(5, true);
    let pkt_rx = lines.iter().filter(|l| l.starts_with("PKT_RX ")).count();
    assert_eq!(
        pkt_rx, 5,
        "with the switch every packet keeps its line:\n{lines:#?}"
    );
    assert!(
        !lines.iter().any(|l| l.starts_with("PKT_COUNTS ")),
        "no aggregate beside the full detail:\n{lines:#?}"
    );
}
