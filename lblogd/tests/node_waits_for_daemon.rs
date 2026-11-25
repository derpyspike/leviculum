//! The page node must survive being started before the shared-instance
//! daemon is listening (Codeberg #311).
//!
//! On a fresh install and on every boot, `lblogd.service` and the daemon
//! start in the same transaction and the daemon's IPC socket is not bound
//! yet when lblogd dials it: `lnsd` is `Type=simple`, so systemd calls it
//! started the moment it is exec'd, seconds before it listens, and on a
//! package install the two `systemctl start` calls are not ordered against
//! each other at all. The reported gap was three seconds.
//!
//! Both tests run a real daemon over a real abstract Unix socket; nothing
//! here is mocked, because the condition under test is exactly "is that
//! socket accepting yet".

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use leviculum_std::driver::ReticulumNodeBuilder;

use lblogd::content::{Reloader, Sources};
use lblogd::node::{BlogNode, BlogNodeConfig};
use lblogd::render::BlogMeta;

fn fixture_meta() -> BlogMeta {
    BlogMeta {
        title: "wait test blog".to_string(),
        language: "en".to_string(),
        ..BlogMeta::default()
    }
}

/// A daemon built but not started: its shared-instance socket is not bound
/// until `start()` is awaited, which is the window the bug lives in.
fn build_daemon(instance_name: &str, storage: &std::path::Path) -> leviculum_std::ReticulumNode {
    // `:0`: the kernel picks the port, nothing dials this server; the test
    // is wired entirely over the shared instance.
    let daemon_tcp: SocketAddr = "127.0.0.1:0".parse().unwrap();
    ReticulumNodeBuilder::new()
        .enable_transport(true)
        .share_instance(true)
        .instance_name(instance_name.to_string())
        .add_tcp_server(daemon_tcp)
        .storage_path(storage.to_path_buf())
        .build_sync()
        .expect("build daemon")
}

fn blog_config(instance_name: &str, data_dir: &std::path::Path) -> BlogNodeConfig {
    BlogNodeConfig {
        instance_name: instance_name.to_string(),
        data_dir: data_dir.to_path_buf(),
        display_name: "wait test blog".to_string(),
        announce_interval: Duration::from_secs(3600),
    }
}

/// Content over an empty posts directory, with that directory; hold the
/// second for the test's duration. It used to be leaked, which kept it in
/// /tmp for good (730).
fn empty_content() -> (lblogd::content::SnapshotRx, tempfile::TempDir) {
    let posts_dir = tempfile::tempdir().expect("posts dir");
    let (reloader, content) =
        Reloader::new(fixture_meta(), Sources::new(posts_dir.path())).expect("initial content");
    // The reloader owns the watch channel's sender; keep it alive for the
    // test's duration so the receiver does not see it drop.
    Box::leak(Box::new(reloader));
    (content, posts_dir)
}

/// The bug: a daemon that is merely a couple of seconds late must not cost
/// the node its start.
#[tokio::test]
async fn start_waiting_survives_a_daemon_that_is_not_up_yet() {
    let instance_name = format!("lblogd-311-late-{}", std::process::id());
    let daemon_storage = tempfile::tempdir().expect("daemon storage");
    let mut daemon = build_daemon(&instance_name, daemon_storage.path());

    // The daemon comes up two seconds after the blog node dials it — a
    // little under the three seconds the issue reported from a PineNote.
    let daemon_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        daemon.start().await.expect("start daemon");
        // Hold the daemon (and its socket) for the rest of the test.
        tokio::time::sleep(Duration::from_secs(30)).await;
    });

    let data_dir = tempfile::tempdir().expect("data dir");
    let started = Instant::now();
    let (content, _posts) = empty_content();
    let blog = BlogNode::start_waiting(
        blog_config(&instance_name, data_dir.path()),
        content,
        Duration::from_secs(20),
    )
    .await
    .expect("the node must wait for the daemon instead of exiting");
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "the node cannot have connected before the daemon was listening"
    );
    assert!(
        !blog.destination_hash().as_bytes().is_empty(),
        "a node that started has a destination"
    );

    daemon_task.abort();
}

/// The wait is bounded, so an `instance_name` no daemon will ever serve
/// still fails the start instead of leaving the unit `active` and mute.
#[tokio::test]
async fn start_waiting_still_fails_when_no_daemon_ever_appears() {
    let instance_name = format!("lblogd-311-absent-{}", std::process::id());
    let data_dir = tempfile::tempdir().expect("data dir");

    // Two polls' worth, and written as a multiple of `node::DAEMON_POLL`
    // rather than as a round number of its own: long enough that a wait
    // which did not actually wait shows up in the clock, short enough not
    // to cost the suite a minute. At the previous 250 ms poll this read
    // 600 ms, and a one-second poll turns that into a wait that gives up
    // before its first sleep — measured at 838 µs, which is exactly what
    // the floor below is here to catch. The production bound is
    // `node::DAEMON_WAIT`.
    let started = Instant::now();
    let (content, _posts) = empty_content();
    let result = BlogNode::start_waiting(
        blog_config(&instance_name, data_dir.path()),
        content,
        Duration::from_millis(2500),
    )
    .await;

    let err = result.err().expect("no daemon means no node");
    assert!(
        err.to_string().contains("is lnsd or rnsd running?"),
        "the failure must still name the absent daemon, got: {err}"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(1500),
        "it must have actually waited before giving up (took {:?})",
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the wait is bounded, not endless (took {:?})",
        started.elapsed()
    );
}

/// The fail-fast start writes nothing before it asks for the daemon (order
/// 1998). The build mints a transport identity and fsyncs it before the
/// first connect; under a local 1 KB/s io.max throttle that fsync took
/// 4.06 s. The forge's red was 1.213 s in total, and its steps were not
/// measured there. An untouched data dir is the same contract with no clock
/// and no load sensitivity.
#[tokio::test]
async fn plain_start_touches_no_disk_when_the_daemon_is_absent() {
    let instance_name = format!("lblogd-1998-notrace-{}", std::process::id());
    let data_dir = tempfile::tempdir().expect("data dir");
    let (content, _posts) = empty_content();

    let result = BlogNode::start(blog_config(&instance_name, data_dir.path()), content).await;

    assert!(result.is_err(), "no daemon means no node");
    let leftovers: Vec<_> = std::fs::read_dir(data_dir.path())
        .expect("read data dir")
        .map(|entry| entry.expect("dir entry").file_name())
        .collect();
    assert!(
        leftovers.is_empty(),
        "a start that failed on the absent daemon must not have written \
         anything first, found {leftovers:?}"
    );
}

/// A storage path that cannot be created is a permanent fault. With no
/// daemon present it must still be the reported error, not a wait that ends
/// in "is lnsd or rnsd running?".
#[tokio::test]
async fn audit_storage_fault_is_not_hidden_behind_the_daemon_wait() {
    let instance_name = format!("lblogd-audit-fault-{}", std::process::id());
    let data_dir = tempfile::tempdir().expect("data dir");
    std::fs::write(data_dir.path().join("storage"), b"not a directory")
        .expect("plant a file where the storage directory belongs");
    let (content, _posts) = empty_content();

    let started = Instant::now();
    let result = BlogNode::start_waiting(
        blog_config(&instance_name, data_dir.path()),
        content,
        Duration::from_secs(3),
    )
    .await;

    let err = result.err().expect("a broken storage path cannot start");
    let message = err.to_string();
    assert!(
        message.contains("storage error"),
        "the permanent storage fault must be the reported error, got: {message}"
    );
    assert!(
        !message.contains("is lnsd or rnsd running?"),
        "the storage fault was reported as an absent daemon: {message}"
    );
    // Under the first `DAEMON_POLL`: the wait never slept.
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "a permanent fault must not wait (took {:?})",
        started.elapsed()
    );
}

/// A transport identity the build would refuse is the same permanent fault,
/// and looking at it must not rewrite it.
#[tokio::test]
async fn a_corrupt_transport_identity_is_not_hidden_behind_the_daemon_wait() {
    let instance_name = format!("lblogd-2027-identity-{}", std::process::id());
    let data_dir = tempfile::tempdir().expect("data dir");
    let storage = data_dir.path().join("storage");
    std::fs::create_dir(&storage).expect("storage dir");
    let identity = storage.join("transport_identity");
    std::fs::write(&identity, b"short").expect("plant a corrupt identity");
    let (content, _posts) = empty_content();

    let result = BlogNode::start_waiting(
        blog_config(&instance_name, data_dir.path()),
        content,
        Duration::from_secs(3),
    )
    .await;

    let message = result.err().expect("no node").to_string();
    assert!(
        message.contains("storage error") && message.contains("wrong size"),
        "the corrupt identity must be the reported error, got: {message}"
    );
    assert_eq!(
        std::fs::read(&identity).expect("identity still there"),
        b"short",
        "the check must leave the file as it found it"
    );
}

/// The plain `start` keeps its fail-fast contract: `lncp`, `lnstatus` and
/// `--print-hash` want an absent daemon reported at once, not waited on.
/// Since order 1998 the window this clocks holds one refused connect and a
/// read-only storage check, no disk write (the test above pins that), so the
/// one-second bound is a loose backstop, not a budget the build has to fit.
#[tokio::test]
async fn plain_start_still_fails_fast() {
    let instance_name = format!("lblogd-311-fast-{}", std::process::id());
    let data_dir = tempfile::tempdir().expect("data dir");
    let (content, _posts) = empty_content();

    let started = Instant::now();
    let result = BlogNode::start(blog_config(&instance_name, data_dir.path()), content).await;

    assert!(result.is_err(), "no daemon means no node");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "start must not have waited (took {:?})",
        started.elapsed()
    );
}

/// 2071: a directory where the transport identity belongs is a storage
/// fault, reported at once by the plain start, not an absent daemon.
#[tokio::test]
async fn a_directory_at_the_transport_identity_is_a_storage_fault() {
    let instance_name = format!("lblogd-2071-identity-dir-{}", std::process::id());
    let data_dir = tempfile::tempdir().expect("data dir");
    let storage = data_dir.path().join("storage");
    std::fs::create_dir_all(storage.join("transport_identity")).expect("plant a directory");
    let (content, _posts) = empty_content();

    let started = Instant::now();
    let result = BlogNode::start(blog_config(&instance_name, data_dir.path()), content).await;

    let message = result.err().expect("no node").to_string();
    assert!(
        message.contains("storage error"),
        "the directory must be reported as a storage fault, got: {message}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "a permanent fault must not wait (took {:?})",
        started.elapsed()
    );
}
