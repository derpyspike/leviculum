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
