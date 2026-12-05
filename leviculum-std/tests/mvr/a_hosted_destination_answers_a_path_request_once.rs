//! mvr: a destination hosted on a shared-instance client answers one path
//! request with one announce (LV-1251, oracle O2).
//!
//! ## The failure
//!
//! A daemon with transport on answers a network path request for a
//! destination its local client hosts from the cache, after the
//! path-request grace (`leviculum-core/src/transport.rs`, case 2b), and
//! forwards the request to the client (#171) so the client's fresh answer
//! can replace the cached one. Our own client waits the same grace before
//! answering (`leviculum-core/src/node/mod.rs`, the fresh path response it
//! schedules at `now + PATH_REQUEST_GRACE_MS`), so its answer reaches the
//! daemon one IPC round trip after the cached answer went out. The pending
//! entry was still there, and the late answer left as a second announce on
//! every interface. Observed at node C of `lxmf_pn_chain_sync_lora` in five
//! of five retry windows (E23); Python-RNS answers once.
//!
//! ## Topology
//!
//! ```text
//!   client (connect_to_shared_instance, hosts the destination)
//!        │  abstract unix socket
//!        v
//!   daemon (share_instance, transport, TCP server) <── raw TCP: requester
//! ```
//!
//! No hand timing: both grace timers are the stacks' own, so the lateness
//! is structural. **Acceptance**: one announce for the destination on the
//! requester's socket within 3 s of its path request (red at two: one with
//! context PATH_RESPONSE, one with context NONE).

use std::time::{Duration, Instant};

use leviculum_core::constants::{MTU, TRUNCATED_HASHBYTES};
use leviculum_core::framing::hdlc::{frame, DeframeResult, Deframer};
use leviculum_core::identity::Identity;
use leviculum_core::packet::{
    HeaderType, Packet, PacketContext, PacketData, PacketFlags, PacketType, TransportType,
};
use leviculum_core::{Destination, DestinationType, Direction};
use leviculum_std::driver::ReticulumNodeBuilder;
use rand_core::OsRng;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// RNS.Destination.hash(None, "rnstransport", "path", "request"), the same
/// KAT the core #171 tests use.
const PATH_REQUEST_DEST: [u8; TRUNCATED_HASHBYTES] = [
    0x6b, 0x9f, 0x66, 0x01, 0x4d, 0x98, 0x53, 0xfa, 0xab, 0x22, 0x0f, 0xba, 0x47, 0xd0, 0x27, 0x61,
];

/// A path request from a non-transport peer: dest hash plus a random tag.
fn path_request(target: &[u8; TRUNCATED_HASHBYTES]) -> Vec<u8> {
    use rand_core::RngCore as _;
    let mut tag = [0u8; TRUNCATED_HASHBYTES];
    OsRng.fill_bytes(&mut tag);
    let mut data = target.to_vec();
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
        destination_hash: PATH_REQUEST_DEST,
        context: PacketContext::None,
        data: PacketData::Owned(data),
    };
    let mut buf = [0u8; MTU];
    let len = packet.pack(&mut buf).expect("pack path request");
    let mut framed = Vec::new();
    frame(&buf[..len], &mut framed);
    framed
}

/// Read the socket for `window`, or until `stop_after` announces arrived,
/// and return the context of every announce for `dest` seen.
async fn announces_for(
    sock: &mut tokio::net::TcpStream,
    deframer: &mut Deframer,
    dest: &[u8; TRUNCATED_HASHBYTES],
    window: Duration,
    stop_after: usize,
) -> Vec<PacketContext> {
    let end = Instant::now() + window;
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() || seen.len() >= stop_after {
            return seen;
        }
        let n = match tokio::time::timeout(left, sock.read(&mut buf)).await {
            Err(_) => return seen,
            Ok(read) => read.expect("requester socket read"),
        };
        assert!(n > 0, "the daemon closed the requester's connection");
        for result in deframer.process(&buf[..n]) {
            if let DeframeResult::Frame(raw) = result {
                if let Ok(p) = Packet::unpack(&raw) {
                    if p.flags.packet_type == PacketType::Announce && p.destination_hash == *dest {
                        seen.push(p.context);
                    }
                }
            }
        }
    }
}

/// THE pin: one path request, one announce toward the requester.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hosted_destination_answers_a_path_request_once() {
    let instance = format!("mvr_onceanswer_{}", std::process::id());
    let daemon_dir = tempfile::tempdir().expect("daemon dir");
    let mut daemon = ReticulumNodeBuilder::new()
        .enable_transport(true)
        .share_instance(true)
        .instance_name(instance.clone())
        .add_tcp_server(crate::ports::LOOPBACK_ANY_PORT)
        .storage_path(daemon_dir.path().join("storage"))
        .build()
        .await
        .expect("build daemon");
    daemon.start().await.expect("start daemon");
    let daemon_tcp = crate::ports::bound_tcp_addr(&daemon.tcp_listen_addrs());

    let client_storage = tempfile::tempdir().expect("client storage");
    let mut client = ReticulumNodeBuilder::new()
        .enable_transport(false)
        .connect_to_shared_instance(instance.clone())
        .storage_path(client_storage.path().to_path_buf())
        .build()
        .await
        .expect("build client");
    client.start().await.expect("start client");

    let dest = Destination::new(
        Some(Identity::generate(&mut OsRng)),
        Direction::In,
        DestinationType::Single,
        "mvronceanswer",
        &["hosted"],
    )
    .expect("destination");
    let dest_hash = *dest.hash();
    let dest_bytes = dest_hash.into_bytes();
    client.register_destination(dest);
    client
        .announce_destination(&dest_hash, Some(b"hosted"))
        .await
        .expect("announce");

    // Positive control: the daemon holds the path, so a request takes the
    // cached-answer branch and the #171 forward.
    let end = Instant::now() + Duration::from_secs(10);
    while !daemon.has_path(&dest_hash) && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        daemon.has_path(&dest_hash),
        "baseline: the daemon must learn the client's destination"
    );

    // The requester connects and lets the registration announce pass (the
    // daemon's rebroadcast of it, at most one), then a quiet window shows
    // nothing else is in flight, so the last window holds only what the
    // request causes.
    let mut sock = tokio::net::TcpStream::connect(daemon_tcp)
        .await
        .expect("requester connect");
    let mut deframer = Deframer::new();
    let before = announces_for(
        &mut sock,
        &mut deframer,
        &dest_bytes,
        Duration::from_secs(6),
        1,
    )
    .await;
    eprintln!("announces before the request: {before:?}");
    let quiet = announces_for(
        &mut sock,
        &mut deframer,
        &dest_bytes,
        Duration::from_secs(2),
        usize::MAX,
    )
    .await;
    assert!(
        quiet.is_empty(),
        "control: the requester's socket must be quiet before the request: {quiet:?}"
    );

    sock.write_all(&path_request(&dest_bytes))
        .await
        .expect("send path request");
    let answers = announces_for(
        &mut sock,
        &mut deframer,
        &dest_bytes,
        Duration::from_secs(3),
        usize::MAX,
    )
    .await;
    assert_eq!(
        answers.len(),
        1,
        "one path request, one announce toward the requester (LV-1251); \
         contexts received: {answers:?}"
    );

    drop(sock);
    client.stop().await.expect("stop client");
    daemon.stop().await.expect("stop daemon");
}
