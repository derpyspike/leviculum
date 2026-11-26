//! lnprobe - Reticulum Probe Utility
//!
//! Standalone binary for probing the reachability of a destination,
//! compatible with Python's rnprobe (RNS/Utilities/rnprobe.py, 1.3.5).
//! Connects to a running daemon (lnsd or rnsd) via shared instance IPC,
//! sends probe packets and reports round-trip time and hop count from
//! the delivery proofs the probed destination returns.

/// The one allocator of every Leviculum program (1805,
/// docs/src/architecture.md "Memory allocator"); `leviculum_alloc::start()`
/// runs first in `main`.
#[global_allocator]
static ALLOC: leviculum_alloc::Global = leviculum_alloc::GLOBAL;

use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::{ArgAction, Parser};
use tracing_subscriber::EnvFilter;

use leviculum_core::constants::DEFAULT_PER_HOP_TIMEOUT;
use leviculum_std::config_dir::ConfigDirChoice;
use leviculum_std::driver::{EventReceiver, ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::{Destination, DestinationHash, DestinationType, Direction, NodeEvent};

// Shared with lnstest and lnpath; each binary uses its own subset.
#[allow(dead_code)]
mod client_fmt;
#[allow(dead_code)]
mod daemon_rpc;

use client_fmt::{hex_decode, hex_encode, parse_destination_hash, prettyhexrep, Spinner};

/// rnprobe.py:41
const DEFAULT_PROBE_SIZE: usize = 16;
/// rnprobe.py:42
const DEFAULT_TIMEOUT: f64 = 12.0;

/// rnprobe exit codes: 1 = no path, 2 = loss > 0, 3 = probe exceeds MTU.
const EXIT_NO_PATH: i32 = 1;
const EXIT_LOSS: i32 = 2;
const EXIT_TOO_LARGE: i32 = 3;

#[derive(Parser, Debug)]
#[command(name = "lnprobe", version = env!("LEVICULUM_VERSION"), about = "Reticulum Probe Utility")]
struct Args {
    /// Path to alternative Reticulum config directory
    #[arg(long)]
    config: Option<PathBuf>,

    /// Size of probe packet payload in bytes
    #[arg(short, long)]
    size: Option<usize>,

    /// Number of probes to send
    #[arg(short = 'n', long, default_value = "1")]
    probes: u64,

    /// Timeout before giving up
    #[arg(short, long, value_name = "seconds")]
    timeout: Option<f64>,

    /// Time between each probe
    #[arg(short, long, value_name = "seconds", default_value = "0")]
    wait: f64,

    /// Increase verbosity
    #[arg(short, long, action = ArgAction::Count)]
    verbose: u8,

    /// Fail when no shared instance answers instead of starting lnsd as a
    /// child (zero-config, #471)
    #[arg(long)]
    no_start: bool,

    /// Full destination name in dotted notation
    full_name: Option<String>,

    /// Hexadecimal hash of the destination
    destination_hash: Option<String>,
}

/// Python `str(round(v, ndigits))`: shortest decimal form of the rounded
/// value, but always at least one digit after the point (`12.0`, `530.9`).
fn py_round_str(v: f64, ndigits: usize) -> String {
    let mut s = format!("{v:.ndigits$}");
    while s.ends_with('0') {
        s.pop();
    }
    if s.ends_with('.') {
        s.push('0');
    }
    s
}

/// Python `RNS.Destination.app_and_aspects_from_name` (Destination.py:88):
/// the first dotted component is the app name, the rest are aspects.
fn app_and_aspects(full_name: &str) -> Result<(String, Vec<String>), String> {
    let mut parts = full_name.split('.').map(str::to_string);
    let app_name = parts
        .next()
        .filter(|p| !p.is_empty())
        .ok_or("Invalid destination name")?;
    Ok((app_name, parts.collect()))
}

/// Map -v to a tracing filter. rnprobe consumes the first -v for its own
/// extra per-probe output (via/on, rnprobe.py:69-74) and raises the log
/// level with the rest; the client default is quiet like lncp's.
fn log_filter(verbose: u8) -> &'static str {
    match verbose {
        0 | 1 => "warn",
        2 => "info",
        3 => "debug",
        _ => "trace",
    }
}

fn main() {
    leviculum_alloc::start();
    let args = Args::parse();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let code = runtime.block_on(run(args));
    std::process::exit(code);
}

async fn run(args: Args) -> i32 {
    // Diagnostics on stderr, stdout reserved for the reply lines a caller
    // pipes — the same split as `event_log::install_global_subscriber`.
    tracing_subscriber::fmt()
        .compact()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new(log_filter(args.verbose))),
        )
        .with_writer(std::io::stderr)
        .init();

    let Some(destination_hexhash) = args.destination_hash.as_deref() else {
        // rnprobe prints its help when the hash is missing (rnprobe.py:231).
        use clap::CommandFactory;
        println!();
        let _ = Args::command().print_help();
        println!();
        return EXIT_NO_PATH;
    };
    let Some(full_name) = args.full_name.as_deref() else {
        // Unreachable through clap's positional ordering, but stated like
        // the reference (rnprobe.py:46-48).
        println!("The full destination name including application name aspects must be specified for the destination");
        return EXIT_NO_PATH;
    };
    let (app_name, aspects) = match app_and_aspects(full_name) {
        Ok(parsed) => parsed,
        Err(e) => {
            println!("{e}");
            return EXIT_NO_PATH;
        }
    };

    // rnprobe.py:58-64: 32 hex characters, 16 bytes.
    let dest_hash = match parse_destination_hash(destination_hexhash) {
        Ok(hash) => hash,
        Err(e) => {
            println!("{e}");
            return EXIT_NO_PATH;
        }
    };

    let size = args.size.unwrap_or(DEFAULT_PROBE_SIZE);
    let more_output = args.verbose > 0;

    // Which directory, and why: every failure below names it (order 1675).
    let choice = ConfigDirChoice::resolve(args.config.as_deref());
    let config_dir = choice.dir.clone();
    let config = daemon_rpc::load_config(&config_dir);
    let instance_name = daemon_rpc::resolve_instance_name(None, config.as_ref());
    // Find the shared instance, or start lnsd as our child (#471 step 4),
    // held to the end of `run`: the daemon it started goes with us. A
    // started lnsd wrote its first-start file into an empty directory, so
    // the config is read again.
    let _instance = match leviculum_std::instance::for_tool(
        &config_dir,
        &instance_name,
        args.no_start,
        leviculum_std::instance::Report::from_verbose(args.verbose > 0),
    ) {
        Ok(instance) => instance,
        Err(e) => {
            eprintln!("lnprobe: {e}\n{}", choice.hint_for(&instance_name));
            return EXIT_NO_PATH;
        }
    };
    let config = config.or_else(|| daemon_rpc::load_config(&config_dir));
    // The authkey is only needed for the informational RPC verbs
    // (first_hop_timeout, next_hop); probing itself runs over the packet
    // path. Missing identity file degrades those verbs, never the probe.
    let authkey = daemon_rpc::resolve_authkey(&config_dir, config.as_ref())
        .ok()
        .map(|(key, _)| key);

    let storage_path = daemon_rpc::resolve_storage_path(&config_dir, config.as_ref());
    let mut node = match build_client(&instance_name, &storage_path).await {
        Ok(node) => node,
        Err(e) => {
            eprintln!("{e}\n{}", choice.hint_for(&instance_name));
            return EXIT_NO_PATH;
        }
    };
    let Some(mut events) = node.take_event_receiver() else {
        eprintln!("Internal error: event receiver unavailable");
        return EXIT_NO_PATH;
    };

    let code = probe(
        &node,
        &mut events,
        &dest_hash,
        &app_name,
        &aspects,
        size,
        args.probes,
        args.timeout,
        args.wait,
        more_output,
        &instance_name,
        authkey.as_deref(),
    )
    .await;
    let _ = node.stop().await;
    code
}

async fn build_client(
    instance_name: &str,
    storage_path: &std::path::Path,
) -> Result<ReticulumNode, String> {
    let mut node = ReticulumNodeBuilder::new()
        .enable_transport(false)
        .connect_to_shared_instance(instance_name)
        // Same sharing rationale as lncp: a transportless client writes no
        // paths or announces to storage. The directory is the daemon's,
        // resolved from the config rather than derived from the config
        // directory (Codeberg #241).
        .storage_path(storage_path.to_path_buf())
        .build_sync()
        .map_err(|e| connect_error(instance_name, &e))?;
    node.start()
        .await
        .map_err(|e| connect_error(instance_name, &e))?;
    Ok(node)
}

fn connect_error(instance_name: &str, error: &dyn std::fmt::Display) -> String {
    format!(
        "Could not connect to a running Reticulum daemon on rns/{instance_name}.\n\
         Start lnsd or rnsd first.\nDetail: {error}"
    )
}

/// Python `reticulum.get_first_hop_timeout(dest)`: over the shared
/// instance this is an RPC to the daemon (Reticulum.py); the daemon
/// scales it with the next-hop interface bitrate. Falls back to the flat
/// `DEFAULT_PER_HOP_TIMEOUT` when the daemon does not answer, which is
/// also what both daemons answer while no path is known.
async fn first_hop_timeout(
    instance_name: &str,
    authkey: Option<&[u8]>,
    dest_hash: &DestinationHash,
) -> f64 {
    let Some(authkey) = authkey else {
        return DEFAULT_PER_HOP_TIMEOUT as f64;
    };
    match leviculum_std::rpc_query_hash_param(
        instance_name,
        authkey,
        "first_hop_timeout",
        "destination_hash",
        dest_hash.as_bytes(),
    )
    .await
    {
        Ok(value) => first_hop_secs_from_answer(&value),
        Err(_) => DEFAULT_PER_HOP_TIMEOUT as f64,
    }
}

/// The daemon's `first_hop_timeout` answer in seconds, decoded and bounded
/// by the one rule for it ([`leviculum_std::first_hop_timeout_ms_from_answer`]),
/// the flat `DEFAULT_PER_HOP_TIMEOUT` for an answer that is not a duration.
fn first_hop_secs_from_answer(value: &serde_json::Value) -> f64 {
    leviculum_std::first_hop_timeout_ms_from_answer(value)
        .map_or(DEFAULT_PER_HOP_TIMEOUT as f64, |ms| ms as f64 / 1000.0)
}

/// How long a path or proof wait lasts: the `-t` timeout, else the default
/// plus the daemon's first-hop answer (rnprobe.py:84, :134).
fn wait_budget(timeout: Option<f64>, first_hop_secs: f64) -> Duration {
    Duration::from_secs_f64(timeout.unwrap_or(DEFAULT_TIMEOUT + first_hop_secs).max(0.0))
}

/// The `-v` "via `<hash>` on `<ifname>`" suffix (rnprobe.py:124-128), asked of
/// the daemon like Python's `get_next_hop` / `get_next_hop_if_name` RPCs.
async fn via_suffix(
    instance_name: &str,
    authkey: Option<&[u8]>,
    dest_hash: &DestinationHash,
) -> String {
    let Some(authkey) = authkey else {
        return String::new();
    };
    let mut more = String::new();
    if let Ok(value) = leviculum_std::rpc_query_hash_param(
        instance_name,
        authkey,
        "next_hop",
        "destination_hash",
        dest_hash.as_bytes(),
    )
    .await
    {
        if let Some(hex) = value.as_str() {
            if let Ok(bytes) = hex_decode(hex) {
                more.push_str(&format!(" via {}", prettyhexrep(&bytes)));
            }
        }
    }
    if let Ok(value) = leviculum_std::rpc_query_hash_param(
        instance_name,
        authkey,
        "next_hop_if_name",
        "destination_hash",
        dest_hash.as_bytes(),
    )
    .await
    {
        if let Some(name) = value.as_str() {
            if name != "None" {
                more.push_str(&format!(" on {name}"));
            }
        }
    }
    more
}

#[allow(clippy::too_many_arguments)]
async fn probe(
    node: &ReticulumNode,
    events: &mut EventReceiver,
    dest_hash: &DestinationHash,
    app_name: &str,
    aspects: &[String],
    size: usize,
    probes: u64,
    timeout: Option<f64>,
    wait: f64,
    more_output: bool,
    instance_name: &str,
    authkey: Option<&[u8]>,
) -> i32 {
    // rnprobe.py:79-95: no path -> request one and wait, bounded by the
    // timeout (or the default plus the daemon's first-hop timeout).
    if !node.has_path(dest_hash) {
        if let Err(e) = node.request_path(dest_hash).await {
            eprintln!("{e}");
            return EXIT_NO_PATH;
        }
        print!(
            "Path to {} requested   ",
            prettyhexrep(dest_hash.as_bytes())
        );
        let _ = std::io::stdout().flush();

        let first_hop_secs = first_hop_timeout(instance_name, authkey, dest_hash).await;
        let deadline = Instant::now() + wait_budget(timeout, first_hop_secs);
        let mut spinner = Spinner::new();
        while !node.has_path(dest_hash) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
            spinner.tick();
        }
        if !node.has_path(dest_hash) {
            println!("\r{:58}\rPath request timed out", "");
            return EXIT_NO_PATH;
        }
    }

    // rnprobe.py:97-105: recall the announced identity and address the
    // probe at the destination derived from the full name and it.
    let Some(server_identity) = node.get_identity(dest_hash) else {
        eprintln!(
            "Identity for {} not found (no announce received)",
            hex_encode(dest_hash.as_bytes())
        );
        return EXIT_NO_PATH;
    };
    let aspect_refs: Vec<&str> = aspects.iter().map(String::as_str).collect();
    let request_dest = match Destination::new(
        Some(server_identity.clone()),
        Direction::Out,
        DestinationType::Single,
        app_name,
        &aspect_refs,
    ) {
        Ok(dest) => dest,
        Err(e) => {
            println!("{e}");
            return EXIT_NO_PATH;
        }
    };
    let probe_dest_hash = *request_dest.hash();
    if probe_dest_hash != *dest_hash {
        // A wrong full name derives a different hash; like Python, the
        // probe then goes to that derived destination (and times out
        // unless it happens to exist). The recalled identity is what
        // encrypts either way.
        node.remember_identity(probe_dest_hash, server_identity);
    }

    let mut sent: u64 = 0;
    let mut replies: u64 = 0;
    let mut remaining = probes;
    while remaining > 0 {
        if sent > 0 && wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }

        let mut payload = vec![0u8; size];
        {
            use rand_core::RngCore;
            rand_core::OsRng.fill_bytes(&mut payload);
        }

        let sent_at = Instant::now();
        let packet_hash = match node.send_single_packet(&probe_dest_hash, &payload).await {
            Ok(hash) => hash,
            Err(leviculum_std::Error::Send(leviculum_core::SendError::TooLarge)) => {
                println!(
                    "Error: Probe packet size of {} bytes exceed MTU of {} bytes",
                    size,
                    leviculum_core::constants::MTU
                );
                return EXIT_TOO_LARGE;
            }
            Err(e) => {
                eprintln!("{e}");
                return EXIT_NO_PATH;
            }
        };
        sent += 1;

        let more = if more_output {
            via_suffix(instance_name, authkey, dest_hash).await
        } else {
            String::new()
        };
        print!(
            "\rSent probe {} ({} bytes) to {}{}   ",
            sent,
            size,
            prettyhexrep(dest_hash.as_bytes()),
            more
        );
        let _ = std::io::stdout().flush();

        // rnprobe.py:134-142: wait for the proof, bounded like the path wait.
        let first_hop_secs = first_hop_timeout(instance_name, authkey, dest_hash).await;
        let deadline = Instant::now() + wait_budget(timeout, first_hop_secs);
        let mut spinner = Spinner::new();
        let delivered = loop {
            let now = Instant::now();
            if now >= deadline {
                break None;
            }
            match tokio::time::timeout(Duration::from_millis(100), events.recv()).await {
                Ok(Some(NodeEvent::PacketDeliveryConfirmed { packet_hash: ph }))
                    if ph == packet_hash =>
                {
                    break Some(sent_at.elapsed());
                }
                Ok(Some(NodeEvent::DeliveryFailed {
                    packet_hash: ph, ..
                })) if ph == packet_hash => {
                    break None;
                }
                Ok(Some(_)) => {}
                Ok(None) => break None,
                Err(_) => spinner.tick(),
            }
        };

        match delivered {
            None => {
                println!("\r{:64}\rProbe timed out", "");
            }
            Some(rtt) => {
                println!("\u{8}\u{8} ");
                let _ = std::io::stdout().flush();
                replies += 1;
                let hops = node.hops_to(dest_hash).unwrap_or(1);
                let ms = if hops != 1 { "s" } else { "" };
                let rtt_secs = rtt.as_secs_f64();
                let rttstring = if rtt_secs >= 1.0 {
                    format!("{} seconds", py_round_str(rtt_secs, 3))
                } else {
                    format!("{} milliseconds", py_round_str(rtt_secs * 1000.0, 3))
                };
                println!(
                    "Valid reply from {}\nRound-trip time is {} over {} hop{}\n",
                    prettyhexrep(probe_dest_hash.as_bytes()),
                    rttstring,
                    hops,
                    ms
                );
            }
        }

        remaining -= 1;
    }

    let loss = (1.0 - (replies as f64 / sent as f64)) * 100.0;
    println!(
        "Sent {}, received {}, packet loss {}%",
        sent,
        replies,
        py_round_str(loss, 2)
    );
    if loss > 0.0 {
        EXIT_LOSS
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audit 2086: the daemon's `first_hop_timeout` answer is untrusted. An
    /// absurd one such as `1e300` s must give a finite wait within the
    /// shared ceiling, not a `Duration::from_secs_f64` panic.
    #[test]
    fn audit2086_an_absurd_first_hop_answer_gives_a_finite_budget() {
        use leviculum_core::constants::{ESTABLISHMENT_TIMEOUT_PER_HOP_MS, MAX_FIRST_HOP_EXTRA_MS};
        let ceiling_secs = DEFAULT_TIMEOUT
            + (MAX_FIRST_HOP_EXTRA_MS + ESTABLISHMENT_TIMEOUT_PER_HOP_MS) as f64 / 1000.0;
        for answer in [1e300, f64::MAX] {
            let first_hop = first_hop_secs_from_answer(&serde_json::json!(answer));
            let budget = std::panic::catch_unwind(|| wait_budget(None, first_hop));
            let budget = budget.unwrap_or_else(|_| panic!("answer {answer}: the wait panicked"));
            assert!(
                budget.as_secs_f64() <= ceiling_secs,
                "answer {answer}: wait {budget:?} exceeds the ceiling {ceiling_secs} s"
            );
        }
        // Control: a sane answer is waited for as the reference does.
        let sane = first_hop_secs_from_answer(&serde_json::json!(8.276));
        let wait = wait_budget(None, sane).as_secs_f64();
        assert!((wait - 20.276).abs() < 0.001, "sane wait {wait} s");
    }

    #[test]
    fn full_names_split_like_app_and_aspects_from_name() {
        let (app, aspects) = app_and_aspects("rnstransport.probe").unwrap();
        assert_eq!(app, "rnstransport");
        assert_eq!(aspects, vec!["probe".to_string()]);

        let (app, aspects) = app_and_aspects("example_utilities").unwrap();
        assert_eq!(app, "example_utilities");
        assert!(aspects.is_empty());

        assert!(app_and_aspects("").is_err());
    }

    #[test]
    fn float_rendering_matches_python_str_of_round() {
        // str(round(12.0, 3)) == "12.0"
        assert_eq!(py_round_str(12.0, 3), "12.0");
        // str(round(530.9004, 3)) == "530.9"
        assert_eq!(py_round_str(530.9004, 3), "530.9");
        // str(round(0.531, 3)) == "0.531"
        assert_eq!(py_round_str(0.531, 3), "0.531");
        // Loss: str(round(0.0, 2)) == "0.0", str(round(33.333.., 2)) == "33.33"
        assert_eq!(py_round_str(0.0, 2), "0.0");
        assert_eq!(py_round_str(100.0 / 3.0, 2), "33.33");
        assert_eq!(py_round_str(100.0, 2), "100.0");
    }
}
