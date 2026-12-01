//! `lnstatus` in its local modes asks for a shared instance on the RPC
//! channel, never on the data channel (LV-1166); `-R`, which attaches to the
//! data channel anyway, asks there and needs no RPC channel.
//!
//! A connect on the data channel `rns/<instance>` is a program attaching:
//! Python `rnsd` counts it in the Shared Instance's `clients`, and its
//! teardown lowers that count only after the interface row is gone, so an
//! `lnstatus` that dialled the data channel to see whether a daemon is there
//! could read back a "Serving: 1 program" that was itself. The test puts a
//! listener in place of the data socket that records every connect, runs
//! `lnstatus` against the instance, and counts what the listener saw.
//!
//! Linux only: the listener binds the abstract socket name the daemons use.

#![cfg(target_os = "linux")]

use std::io::Write;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener};
use std::path::Path;
use std::process::Command;

fn write_config(dir: &Path, name: &str) {
    let mut f = std::fs::File::create(dir.join("config")).expect("write config");
    writeln!(
        f,
        "[reticulum]\n  enable_transport = False\n  share_instance = Yes\n  instance_name = {name}\n[logging]\n  loglevel = 4\n[interfaces]"
    )
    .expect("write config body");
}

/// Every connection waiting in `listener`'s backlog, accepted and counted.
fn connects_seen(listener: &UnixListener) -> usize {
    listener.set_nonblocking(true).expect("nonblocking");
    let mut n = 0;
    while listener.accept().is_ok() {
        n += 1;
    }
    n
}

#[test]
fn lnstatus_opens_no_connection_on_the_data_channel() {
    let name = format!("lnstdata{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);

    let addr = SocketAddr::from_abstract_name(format!("rns/{name}")).expect("abstract name");
    let data = UnixListener::bind_addr(&addr).expect("bind the data channel");

    // Positive control: the recorder counts a connect on the data channel.
    std::os::unix::net::UnixStream::connect_addr(&addr).expect("control connect");
    assert_eq!(connects_seen(&data), 1, "the recorder must see a connect");

    let out = Command::new(env!("CARGO_BIN_EXE_lnstatus"))
        .arg("--config")
        .arg(dir.path())
        .arg("--instance-name")
        .arg(&name)
        .arg("--no-start")
        .output()
        .expect("run lnstatus");
    println!(
        "lnstatus exit={:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        connects_seen(&data),
        0,
        "lnstatus connected to the data channel rns/{name}: a daemon counts \
         that as a program, and lnstatus would render itself"
    );
}

/// The answering path: the RPC channel accepts, the directory has a
/// transport identity to key the query with, and the data channel is held
/// too. `lnstatus` must reach the RPC channel at least three times (the
/// probe, the query, and the failure hint's key check) and the data channel
/// never, so nothing it renders can count itself. The query and the hint
/// alone make two, so only a third proves the find itself asked RPC. The RPC
/// recorder closes each connection, so the query fails; each client connect
/// waits for that close, so every connect is counted before `lnstatus`
/// exits. The hint under the failed query names the RPC socket it dialled.
#[test]
fn lnstatus_with_an_answering_rpc_channel_opens_no_data_connection() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let name = format!("lnstrpc{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);
    std::fs::create_dir_all(dir.path().join("storage")).expect("storage dir");
    std::fs::write(dir.path().join("storage/transport_identity"), [7u8; 64])
        .expect("transport identity");

    let data_addr = SocketAddr::from_abstract_name(format!("rns/{name}")).expect("data name");
    let data = UnixListener::bind_addr(&data_addr).expect("bind the data channel");
    let rpc_addr = SocketAddr::from_abstract_name(format!("rns/{name}/rpc")).expect("rpc name");
    let rpc = UnixListener::bind_addr(&rpc_addr).expect("bind the RPC channel");
    let rpc_seen = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&rpc_seen);
    std::thread::spawn(move || {
        while let Ok((stream, _)) = rpc.accept() {
            counter.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });

    let out = Command::new(env!("CARGO_BIN_EXE_lnstatus"))
        .arg("--config")
        .arg(dir.path())
        .arg("--instance-name")
        .arg(&name)
        .arg("--no-start")
        .output()
        .expect("run lnstatus");
    println!(
        "lnstatus exit={:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let rpc_connects = rpc_seen.load(Ordering::SeqCst);
    assert!(
        rpc_connects >= 3,
        "the probe, the query and the hint must each reach the RPC channel, \
         saw {rpc_connects}"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!("socket @rns/{name}/rpc")),
        "the hint must name the RPC socket the query dialled: {err}"
    );
    assert_eq!(
        connects_seen(&data),
        0,
        "lnstatus connected to the data channel rns/{name} on the answering path"
    );
}

/// `-R` attaches to the data channel as a program and queries a remote node
/// over a link; it needs no RPC channel. With the data channel held and
/// nothing on `rns/<name>/rpc` (an rnsd still bringing up its interfaces, or
/// a daemon whose RPC bind failed), the find must take the data channel,
/// start nothing, and reach `-R`'s own checks: here the missing management
/// identity, exit 20. Run once with and once without `--no-start`.
#[test]
fn remote_mode_finds_the_instance_on_the_data_channel() {
    let name = format!("lnstremote{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);
    let addr = SocketAddr::from_abstract_name(format!("rns/{name}")).expect("data name");
    let _data = UnixListener::bind_addr(&addr).expect("bind the data channel");

    for no_start in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lnstatus"));
        cmd.env("LEVICULUM_LNSD", "/nonexistent/lnsd-must-not-run")
            .arg("--config")
            .arg(dir.path())
            .arg("--instance-name")
            .arg(&name)
            .arg("-R")
            .arg("00112233445566778899aabbccddeeff");
        if no_start {
            cmd.arg("--no-start");
        }
        let out = cmd.output().expect("run lnstatus");
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(20),
            "-R with --no-start={no_start} must reach its identity check; stderr: {err}"
        );
        assert!(
            !dir.path().join("lnsd.log").exists(),
            "a start was tried with --no-start={no_start}"
        );
    }
}

/// A local status with the data channel held and the RPC channel silent:
/// nothing is started, nothing rendered, and the hint under the error names
/// the channel that failed, the RPC socket, not the data socket.
#[test]
fn a_silent_rpc_channel_is_named_in_the_hint() {
    let name = format!("lnstsilent{}", std::process::id());
    let dir = tempfile::tempdir().expect("temp dir");
    write_config(dir.path(), &name);
    let addr = SocketAddr::from_abstract_name(format!("rns/{name}")).expect("data name");
    let data = UnixListener::bind_addr(&addr).expect("bind the data channel");

    let out = Command::new(env!("CARGO_BIN_EXE_lnstatus"))
        .env("LEVICULUM_LNSD", "/nonexistent/lnsd-must-not-run")
        .arg("--config")
        .arg(dir.path())
        .arg("--instance-name")
        .arg(&name)
        .output()
        .expect("run lnstatus");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {err}");
    assert!(out.stdout.is_empty(), "a status was rendered");
    assert!(
        err.contains(&format!("socket @rns/{name}/rpc")),
        "the hint must name the RPC socket that did not answer: {err}"
    );
    assert_eq!(connects_seen(&data), 1, "the data channel is asked once");
    assert!(!dir.path().join("lnsd.log").exists(), "a start was tried");
}
