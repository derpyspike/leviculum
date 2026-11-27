//! A mailbox on a computer without lnsd (1354): `loquax mailbox run`
//! decides by `loquax::home::upstream` and, with no daemon answering on its
//! shared instance, runs on a node of its own that dials the entry servers,
//! as the phone's mailbox does (`DaemonUpstream::Mesh`). Here against two
//! entry nodes, the second taking over when the first is gone, across a
//! restart that decides the same way again. The phone's own decision is
//! loquax-android's and untouched: its `home_reach` runs the same harness.

use std::time::Duration;

use loquax::home::upstream::{self, Way};

#[path = "support/reach.rs"]
mod reach;

use reach::{active, entry, four_steps, four_steps_again, logs, wait_until, Mailbox, Phone, Relay};

/// The rule as `mailbox run` asks it, against an instance name no daemon
/// on this host listens on.
fn decided(home: &std::path::Path) -> (Way, &'static str) {
    let config = loquax::config::load(home).expect("the config");
    let instance = format!("mailbox-mesh-test-{}", std::process::id());
    upstream::decide(&config, || {
        leviculum_std::interfaces::SharedInstanceTransport::default().answers(&instance)
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn without_lnsd_the_mailbox_runs_mesh_on_two_entries_and_a_restart_keeps_it() {
    logs();
    let one = Relay::start(&[]).await;
    let two = Relay::start(&[]).await;
    let dir = tempfile::tempdir().expect("mailbox dir");
    // Only the entry list: no `mailbox_upstream`, so no daemon decides it.
    std::fs::write(
        dir.path().join(loquax::config::CONFIG_FILE),
        format!(
            "mailbox_servers = {}, {}\n",
            entry(one.peer),
            entry(two.peer)
        ),
    )
    .expect("the config");
    let servers = vec![entry(one.peer), entry(two.peer)];
    let mesh = Way::Mesh {
        servers: servers.clone(),
        from: "config",
    };
    assert_eq!(decided(dir.path()), (mesh.clone(), "no-lnsd"));

    let mailbox = Mailbox::start_in(dir, servers.clone(), true).await;
    let home = mailbox.home();
    let phone = Phone::start(vec![entry(one.ap), entry(two.ap)], &mailbox, true).await;
    let node = phone.attached.node();
    wait_until("the mailbox on entry one", 15, || one.node.has_path(&home)).await;
    wait_until("the phone's path through entry one", 10, || {
        active(&phone.attached) == Some(entry(one.ap)) && node.has_path(&home)
    })
    .await;
    four_steps(&phone, &mailbox, Duration::from_secs(30)).await;

    // A restart under the same config, with entry one gone meanwhile: the
    // same way again, and the node comes up on entry two.
    let dir = mailbox.stop_keeping().await;
    assert_eq!(decided(dir.path()), (mesh, "no-lnsd"));
    one.stop().await;
    let mailbox = Mailbox::start_in(dir, servers, false).await;
    wait_until("the phone on entry two", 15, || {
        active(&phone.attached) == Some(entry(two.ap))
    })
    .await;
    wait_until("the restarted mailbox on entry two", 20, || {
        two.node.has_path(&home) && node.has_path(&home)
    })
    .await;
    std::fs::remove_file(phone.dir.path().join(loquax::home::client::CURSOR_FILE)).ok();
    four_steps_again(&phone, &mailbox).await;

    drop(node);
    phone.attached.stop().await;
    mailbox.stop().await;
    two.stop().await;
}

/// The red of 2026-11-24 (order 2057, harness run at 643f480d) on demand.
/// There the restarted mailbox bound its screens' listener on port 0 right
/// after entry one stopped, the kernel handed it the port entry one's peer
/// listener had just freed, and the mailbox's own node dialled entry one,
/// reached its own screens' server, and called the rotation up on entry
/// one: `HOME_RENDEZVOUS port=<one.peer> state="up" entry=0` 0.1 s after the
/// restart, no `connection lost` after it, and entry two never dialled.
/// Here the screens are put on that port on purpose. Red until the fix
/// order; that order removes the `#[ignore]` and the census line.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "order 2057: red until the fix order; run with --ignored"]
async fn a_restarted_mailbox_whose_screens_get_the_gone_entrys_port_reaches_entry_two() {
    logs();
    let one = Relay::start(&[]).await;
    let two = Relay::start(&[]).await;
    let servers = vec![entry(one.peer), entry(two.peer)];
    let mailbox = Mailbox::start(servers.clone()).await;
    let home = mailbox.home();
    wait_until("the mailbox on entry one", 15, || one.node.has_path(&home)).await;

    let dir = mailbox.stop_keeping().await;
    let (peer, _) = one.stop().await;
    let screens = bind_again(peer).await;
    let mailbox = Mailbox::start_with_screens(dir, servers, false, screens).await;
    wait_until("the restarted mailbox on entry two", 20, || {
        two.node.has_path(&home)
    })
    .await;

    mailbox.stop().await;
    two.stop().await;
}

/// Bind `addr` once the stopped relay's listener has let it go: the node's
/// runtime closes it in the background after `stop` returns.
async fn bind_again(addr: std::net::SocketAddr) -> std::net::TcpListener {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match std::net::TcpListener::bind(addr) {
            Ok(listener) => return listener,
            Err(error) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{addr} not free again within 5 s: {error}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}
