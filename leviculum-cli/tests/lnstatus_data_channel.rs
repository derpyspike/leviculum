//! `lnstatus` asks for a shared instance on the RPC channel, never on the
//! data channel (LV-1166).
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
/// too. `lnstatus` must reach the RPC channel at least twice (the probe and
/// the query) and the data channel never, so nothing it renders can count
/// itself. The RPC recorder closes each connection, so the query fails; the
/// test counts connects, not output.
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
        rpc_connects >= 2,
        "the probe and the query must both reach the RPC channel, saw {rpc_connects}"
    );
    assert_eq!(
        connects_seen(&data),
        0,
        "lnstatus connected to the data channel rns/{name} on the answering path"
    );
}
