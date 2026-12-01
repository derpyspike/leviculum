//! `leviculum_std::instance::find_or_start` against the real lnsd
//! (zero-config step 4, #471): it starts one where none answers, finds one
//! where one does, the started daemon goes with its owner, and of two
//! callers that start at once one starts the daemon and the other finds it.
//!
//! Every test names its own instance, keyed by pid and test, so it never
//! meets a daemon of the host or of a parallel test; a named instance
//! without a configured port is asked on AF_UNIX only.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use leviculum_std::instance::{find_or_start, Instance, Probe, Report, Request, DAEMON_LOG};
use leviculum_std::interfaces::SharedInstanceTransport;

fn lnsd() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_lnsd"))
}

fn write_config(dir: &Path, name: &str) {
    let mut f = std::fs::File::create(dir.join("config")).expect("write config");
    writeln!(
        f,
        "[reticulum]\n  enable_transport = False\n  share_instance = Yes\n  instance_name = {name}\n[logging]\n  loglevel = 4\n[interfaces]"
    )
    .expect("write config body");
}

fn request(dir: &Path, name: &str) -> Request {
    let mut r = Request::new(dir, name);
    r.lnsd = Some(lnsd());
    r.report = Report::Quiet;
    r
}

fn answers(name: &str) -> bool {
    SharedInstanceTransport::default().answers(name)
}

fn gone_within(name: &str, bound: Duration) -> bool {
    let deadline = Instant::now() + bound;
    while Instant::now() < deadline {
        if !answers(name) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn a_tool_without_a_daemon_starts_one_and_it_goes_with_the_tool() {
    let name = format!("fosstart{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);
    assert!(!answers(&name), "nothing may answer before the start");

    let instance = find_or_start(&request(dir.path(), &name)).expect("find_or_start");
    println!("{}", instance.line());
    assert!(
        instance.started(),
        "expected a start, got {}",
        instance.line()
    );
    assert!(answers(&name), "the started lnsd answers");
    assert!(
        dir.path().join(DAEMON_LOG).is_file(),
        "the daemon's output goes to the config directory"
    );

    drop(instance);
    assert!(
        gone_within(&name, Duration::from_secs(5)),
        "the daemon outlived its owner"
    );
}

#[test]
fn a_running_daemon_is_found_and_no_second_one_starts() {
    let name = format!("fosfind{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);
    let first = find_or_start(&request(dir.path(), &name)).expect("first");
    assert!(first.started());

    let second = find_or_start(&request(dir.path(), &name)).expect("second");
    println!("{}", second.line());
    assert!(
        matches!(second, Instance::Found { .. }),
        "the second caller must find the first's daemon, got {}",
        second.line()
    );
    assert_eq!(second.line(), "INSTANCE found=yes via=unix pid=none");
}

#[test]
fn two_callers_at_once_start_one_daemon() {
    let name = format!("fosrace{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);

    let barrier = Arc::new(Barrier::new(2));
    let callers: Vec<_> = (0..2)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            let dir = dir.path().to_path_buf();
            let name = name.clone();
            std::thread::spawn(move || {
                barrier.wait();
                find_or_start(&request(&dir, &name))
            })
        })
        .collect();
    let results: Vec<Instance> = callers
        .into_iter()
        .map(|c| c.join().expect("caller thread").expect("find_or_start"))
        .collect();
    for r in &results {
        println!("{}", r.line());
    }
    let started = results.iter().filter(|r| r.started()).count();
    assert_eq!(started, 1, "exactly one caller starts the daemon");
    assert!(answers(&name));
}

// A fresh directory (no file, instance `default`) is the cells' case,
// `zero_config_tool_starts_the_daemon` in periculum: binding `rns/default`
// here would collide with the host's own daemon and with other lanes.

/// The RPC probe (LV-1166), as lnstatus asks: a request keyed for it.
fn rpc_request(dir: &Path, name: &str) -> Request {
    let mut r = request(dir, name);
    r.probe = Probe::Rpc;
    r
}

#[test]
fn the_rpc_probe_finds_a_running_daemon_with_its_key() {
    let name = format!("fosrpc{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);
    let first = find_or_start(&request(dir.path(), &name)).expect("first");
    assert!(first.started());

    let mut ask = rpc_request(dir.path(), &name);
    ask.no_start = true;
    let second = find_or_start(&ask).expect("the RPC probe must find the daemon");
    assert_eq!(second.line(), "INSTANCE found=yes via=unix pid=none");
}

/// A directory without the daemon's identity asks with a key the daemon
/// refuses; the refusal is the daemon answering, so it is found, not started.
#[test]
fn the_rpc_probe_takes_an_authentication_refusal_as_an_instance() {
    let name = format!("fosrpckey{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);
    let first = find_or_start(&request(dir.path(), &name)).expect("first");
    assert!(first.started());

    let stranger = tempfile::tempdir().expect("temp dir");
    write_config(stranger.path(), &name);
    let mut ask = rpc_request(stranger.path(), &name);
    ask.no_start = true;
    let second = find_or_start(&ask).expect("a refused key still finds the daemon");
    assert_eq!(second.line(), "INSTANCE found=yes via=unix pid=none");
}

/// A first start: no identity before the daemon writes one, so the probe
/// asks with no key until it can read one, and the start is seen.
#[test]
fn the_rpc_probe_sees_a_first_start() {
    let name = format!("fosrpcstart{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);
    let instance = find_or_start(&rpc_request(dir.path(), &name)).expect("find_or_start");
    assert!(
        instance.started(),
        "expected a start, got {}",
        instance.line()
    );
    assert!(answers(&name), "the started lnsd answers");
}

/// Nothing on the RPC channel is no instance, whatever the data channel says:
/// the probe never dials it.
#[cfg(target_os = "linux")]
#[test]
fn the_rpc_probe_ignores_a_data_channel_alone() {
    use std::os::linux::net::SocketAddrExt;
    let name = format!("fosrpcdata{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(format!("rns/{name}"))
        .expect("abstract name");
    let _data = std::os::unix::net::UnixListener::bind_addr(&addr).expect("bind data");
    assert!(answers(&name), "control: the data probe sees the listener");

    let mut ask = rpc_request(dir.path(), &name);
    ask.no_start = true;
    match find_or_start(&ask) {
        Err(leviculum_std::instance::InstanceError::NotFound { .. }) => {}
        other => panic!("expected NotFound, got {other:?}"),
    }
}

/// A daemon that holds the data channel but whose RPC channel does not
/// accept yet (rnsd binds RPC only after it brought up every interface,
/// `reference/Reticulum/RNS/Reticulum.py:696` against `:359`): the RPC probe
/// finds nothing, and a start would put a second lnsd beside it. The data
/// channel is asked before a start, and a holder there ends the find with
/// an error that says so; nothing is started.
#[cfg(target_os = "linux")]
#[test]
fn the_rpc_probe_starts_nothing_while_the_data_channel_is_held() {
    use std::os::linux::net::SocketAddrExt;
    let name = format!("fosrpcheld{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(format!("rns/{name}"))
        .expect("abstract name");
    let _data = std::os::unix::net::UnixListener::bind_addr(&addr).expect("bind data");

    let mut ask = rpc_request(dir.path(), &name);
    ask.start_bound = Duration::from_secs(3);
    let result = find_or_start(&ask);
    assert!(
        !dir.path().join(DAEMON_LOG).exists(),
        "a second lnsd was started beside a daemon that holds the name: {result:?}"
    );
    let message = match result {
        Err(e) => e.to_string(),
        Ok(i) => panic!("expected an error, got {}", i.line()),
    };
    println!("{message}");
    assert!(
        message.contains(&format!("@rns/{name}/rpc")) && message.contains("does not answer"),
        "the error must say an instance holds the name but its RPC channel does not answer: \
         {message}"
    );
}

/// With `--no-start` nothing would be started, so the data channel is never
/// asked: a recorder there sees no connect.
#[cfg(target_os = "linux")]
#[test]
fn with_no_start_the_rpc_probe_opens_no_data_connection() {
    use std::os::linux::net::SocketAddrExt;
    let name = format!("fosrpcnostart{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(format!("rns/{name}"))
        .expect("abstract name");
    let data = std::os::unix::net::UnixListener::bind_addr(&addr).expect("bind data");
    data.set_nonblocking(true).expect("nonblocking");
    let seen = |l: &std::os::unix::net::UnixListener| {
        let mut n = 0;
        while l.accept().is_ok() {
            n += 1;
        }
        n
    };
    // Positive control: the recorder counts a connect.
    std::os::unix::net::UnixStream::connect_addr(&addr).expect("control connect");
    assert_eq!(seen(&data), 1, "the recorder must see a connect");

    let mut ask = rpc_request(dir.path(), &name);
    ask.no_start = true;
    let result = find_or_start(&ask);
    assert!(result.is_err(), "nothing answers RPC: {result:?}");
    assert_eq!(seen(&data), 0, "--no-start dialled the data channel");
}
