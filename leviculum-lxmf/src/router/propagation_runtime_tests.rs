use super::*;
use alloc::{
    collections::{BTreeSet, VecDeque},
    rc::Rc,
    vec,
};
use core::cell::Cell;

use leviculum_core::{
    storage_types::PathEntry, Action, Destination, DestinationType, Direction, Identity,
    InterfaceId, MemoryStorage, NodeCoreBuilder, NodeEvent, ProofStrategy, RequestError,
    RequestPolicy, ResourceError, TickOutput,
};
use rand_core::OsRng;

use crate::{
    node::{LxmfNodeConfig, APP_NAME, DELIVERY_ASPECT},
    propagation::PropagationNodeAnnounce,
    propagation_client::{
        PropagationRequestKind, PropagationTransportEvent, PropagationUploadFailure,
        PROPAGATION_ASPECT,
    },
    router::RouterConfig,
    LxmfNode, Message, Verification, MESSAGE_GET_PATH,
};

const NOW_UNIX: f64 = 1_700_000_000.0;

/// Shared with the test through [`node_and_clock`]: `NodeCore` owns its clock
/// and offers no way back to it, so a test that steps time keeps the handle.
struct TestClock(Rc<Cell<u64>>);

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.get()
    }
    /// The router resolves every wall-clock field through
    /// `Transport::emission_secs` (Codeberg #182), so the test seam for LXMF
    /// time is the platform clock, not a parameter.
    fn wall_unix_secs(&self) -> Option<u64> {
        Some(NOW_UNIX as u64)
    }
}

type TestNode = NodeCore<OsRng, TestClock, MemoryStorage>;

fn node() -> TestNode {
    node_and_clock().0
}

fn node_and_clock() -> (TestNode, Rc<Cell<u64>>) {
    let clock = Rc::new(Cell::new(1_000));
    let node = NodeCoreBuilder::new().build(
        OsRng,
        TestClock(Rc::clone(&clock)),
        MemoryStorage::with_defaults(),
    );
    (node, clock)
}

fn identity(seed: u8) -> Identity {
    let mut private = [0u8; 64];
    for (index, byte) in private.iter_mut().enumerate() {
        *byte = seed.wrapping_add(index as u8);
    }
    Identity::from_private_key_bytes(&private).expect("deterministic identity")
}

fn identity_copy(identity: &Identity) -> Identity {
    Identity::from_private_key_bytes(
        &identity
            .private_key_bytes()
            .expect("test identity has private keys"),
    )
    .expect("identity copy")
}

fn public_identity(identity: &Identity) -> Identity {
    Identity::from_public_key_bytes(&identity.public_key_bytes()).expect("public identity")
}

fn take_packets(actions: Vec<Action>) -> Vec<Vec<u8>> {
    actions
        .into_iter()
        .map(|action| match action {
            Action::SendPacket { data, .. } | Action::Broadcast { data, .. } => data,
        })
        .collect()
}

struct ClientHarness {
    node: TestNode,
    router: LxmfRouter,
    events: Vec<RouterEvent>,
}

impl ClientHarness {
    fn absorb_core(&mut self, core: TickOutput) -> Vec<Vec<u8>> {
        let mut actions = core.actions;
        let mut events: VecDeque<NodeEvent> = core.events.into();
        while let Some(event) = events.pop_front() {
            let follow_up = self
                .router
                .handle_event(&mut self.node, &event)
                .expect("client handles NodeCore event");
            self.events.extend(follow_up.events);
            actions.extend(follow_up.core.actions);
            events.extend(follow_up.core.events);
        }
        take_packets(actions)
    }

    fn absorb_router(&mut self, output: RouterOutput) -> Vec<Vec<u8>> {
        self.events.extend(output.events);
        self.absorb_core(output.core)
    }

    fn receive(&mut self, packets: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        let mut outbound = Vec::new();
        for packet in packets {
            let core = self.node.handle_packet(InterfaceId(0), &packet);
            outbound.extend(self.absorb_core(core));
        }
        outbound
    }
}

/// Every `MessageState` reported for one message, in order.
fn reported_states(client: &ClientHarness, id: &[u8; 32]) -> Vec<super::super::MessageState> {
    client
        .events
        .iter()
        .filter_map(|event| match event {
            RouterEvent::MessageState { message_id, state } if message_id == id => Some(*state),
            _ => None,
        })
        .collect()
}

struct MailboxServer {
    node: TestNode,
    propagation_destination: DestinationHash,
    mailbox: BTreeSet<TransientId>,
    already_have: TransientId,
    fresh: TransientId,
    fresh_bytes: Vec<u8>,
    identified: Option<[u8; 16]>,
    list_requests: usize,
    download_requests: usize,
    acknowledgement_requests: usize,
    purge_rounds: Vec<Vec<TransientId>>,
    response_used_resource: bool,
    /// Answer `/get` the way the reference node does
    /// (`reference/LXMF/LXMF/LXMRouter.py:1482-1556`): purge confirmed
    /// `haves`, serve each wanted message still held once, and accept any
    /// phase in any order. Off, the server asserts the exact exchange the
    /// end-to-end drain expects.
    reference_node: bool,
    /// Message bodies served across all `/get` answers.
    served: usize,
    /// `LinkIdentified` events the node has seen.
    identifications: usize,
    /// How many of the next List answers never reach the client: each one is
    /// moved to [`Self::withheld`] instead of being sent.
    lose_list_responses: usize,
    /// The same for the answers to download requests.
    lose_get_responses: usize,
    /// Answers taken off the air by the two fields above, in order, so a test
    /// can still deliver one late.
    withheld: Vec<Vec<u8>>,
}

struct UploadSink {
    node: TestNode,
    uploads: Vec<Vec<u8>>,
}

impl UploadSink {
    fn absorb_core(&mut self, core: TickOutput) -> Vec<Vec<u8>> {
        for event in core.events {
            match event {
                NodeEvent::LinkDataReceived { data, .. }
                | NodeEvent::ResourceCompleted {
                    data,
                    is_sender: false,
                    ..
                } => self.uploads.push(data),
                _ => {}
            }
        }
        take_packets(core.actions)
    }

    fn receive(&mut self, packets: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        let mut outbound = Vec::new();
        for packet in packets {
            let core = self.node.handle_packet(InterfaceId(0), &packet);
            outbound.extend(self.absorb_core(core));
        }
        outbound
    }
}

impl MailboxServer {
    fn respond(&mut self, link_id: LinkId, request_id: [u8; 16], data: &[u8]) -> TickOutput {
        if self.reference_node {
            return self.respond_as_reference(link_id, request_id, data);
        }
        let request = MessageGetRequest::decode(data).expect("valid client /get request");
        let (response, expect_resource) = match (
            request.wants.as_deref(),
            request.haves.as_deref(),
            request.transfer_limit_kb,
        ) {
            (None, None, None) => {
                self.list_requests += 1;
                (
                    MessageListResponse::TransientIds(self.mailbox.iter().copied().collect())
                        .encode()
                        .expect("list response"),
                    false,
                )
            }
            (Some(wants), Some(haves), Some(TransferLimit::Integer(1_000))) => {
                self.download_requests += 1;
                assert_eq!(wants, &[self.fresh]);
                assert_eq!(haves, &[self.already_have]);
                self.purge_rounds.push(haves.to_vec());
                for transient_id in haves {
                    self.mailbox.remove(transient_id);
                }
                // A conforming node normally returns each wanted message
                // once. Repeating it here exercises the client's durable
                // transient-ID duplicate accounting without adding server
                // behaviour to production code.
                (
                    MessageGetResponse::Messages(vec![
                        self.fresh_bytes.clone(),
                        self.fresh_bytes.clone(),
                    ])
                    .encode()
                    .expect("download response"),
                    true,
                )
            }
            (None, Some(haves), None) => {
                self.acknowledgement_requests += 1;
                assert_eq!(haves, &[self.fresh, self.fresh]);
                self.purge_rounds.push(haves.to_vec());
                for transient_id in haves {
                    self.mailbox.remove(transient_id);
                }
                (
                    MessageGetResponse::Messages(Vec::new())
                        .encode()
                        .expect("acknowledgement response"),
                    false,
                )
            }
            unexpected => panic!("unexpected /get phase: {unexpected:?}"),
        };

        match self.node.send_response(&link_id, &request_id, &response) {
            Ok(output) => {
                assert!(!expect_resource, "large mailbox response fit a Link packet");
                output
            }
            Err(RequestError::PayloadTooLarge) => {
                assert!(
                    expect_resource,
                    "small mailbox response required a Resource"
                );
                self.response_used_resource = true;
                self.node
                    .send_response_resource(&link_id, &request_id, &response)
                    .expect("send mailbox response Resource")
                    .1
            }
            Err(error) => panic!("mailbox response failed: {error:?}"),
        }
    }

    fn respond_as_reference(
        &mut self,
        link_id: LinkId,
        request_id: [u8; 16],
        data: &[u8],
    ) -> TickOutput {
        let request = MessageGetRequest::decode(data).expect("valid client /get request");
        let response = if request.wants.is_none() && request.haves.is_none() {
            self.list_requests += 1;
            MessageListResponse::TransientIds(self.mailbox.iter().copied().collect())
                .encode()
                .expect("list response")
        } else {
            if request.wants.is_some() {
                self.download_requests += 1;
            } else {
                self.acknowledgement_requests += 1;
            }
            let haves = request.haves.unwrap_or_default();
            if !haves.is_empty() {
                self.purge_rounds.push(haves.clone());
            }
            for transient_id in &haves {
                self.mailbox.remove(transient_id);
            }
            let mut messages = Vec::new();
            for transient_id in request.wants.unwrap_or_default() {
                if transient_id == self.fresh && self.mailbox.contains(&transient_id) {
                    messages.push(self.fresh_bytes.clone());
                }
            }
            self.served += messages.len();
            MessageGetResponse::Messages(messages)
                .encode()
                .expect("download response")
        };
        match self.node.send_response(&link_id, &request_id, &response) {
            Ok(output) => output,
            Err(RequestError::PayloadTooLarge) => {
                self.response_used_resource = true;
                self.node
                    .send_response_resource(&link_id, &request_id, &response)
                    .expect("send mailbox response Resource")
                    .1
            }
            Err(error) => panic!("mailbox response failed: {error:?}"),
        }
    }

    fn absorb_core(&mut self, core: TickOutput) -> Vec<Vec<u8>> {
        let mut actions = core.actions;
        let mut events: VecDeque<NodeEvent> = core.events.into();
        while let Some(event) = events.pop_front() {
            match event {
                NodeEvent::LinkIdentified { identity_hash, .. } => {
                    self.identified = Some(identity_hash);
                    self.identifications += 1;
                }
                NodeEvent::RequestReceived {
                    link_id,
                    request_id,
                    path,
                    data,
                    ..
                } => {
                    assert_eq!(path, MESSAGE_GET_PATH);
                    assert!(
                        self.identified.is_some(),
                        "client must identify before its first mailbox request"
                    );
                    let request = MessageGetRequest::decode(&data).expect("valid /get");
                    let lose = if request.wants.is_some() {
                        core::mem::take(&mut self.lose_get_responses).checked_sub(1)
                    } else if request.haves.is_none() {
                        core::mem::take(&mut self.lose_list_responses).checked_sub(1)
                    } else {
                        None
                    };
                    let response = self.respond(link_id, request_id, &data);
                    if let Some(remaining) = lose {
                        if request.wants.is_some() {
                            self.lose_get_responses = remaining;
                        } else {
                            self.lose_list_responses = remaining;
                        }
                        self.withheld.extend(take_packets(response.actions));
                    } else {
                        actions.extend(response.actions);
                    }
                    events.extend(response.events);
                }
                _ => {}
            }
        }
        take_packets(actions)
    }

    fn receive(&mut self, packets: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
        let mut outbound = Vec::new();
        for packet in packets {
            let core = self.node.handle_packet(InterfaceId(0), &packet);
            outbound.extend(self.absorb_core(core));
        }
        outbound
    }
}

fn pump(
    client: &mut ClientHarness,
    server: &mut MailboxServer,
    mut to_server: Vec<Vec<u8>>,
    mut to_client: Vec<Vec<u8>>,
) {
    for _ in 0..512 {
        if !to_server.is_empty() {
            to_client.extend(server.receive(core::mem::take(&mut to_server)));
        }
        if !to_client.is_empty() {
            to_server.extend(client.receive(core::mem::take(&mut to_client)));
        }
        if to_server.is_empty() && to_client.is_empty() {
            return;
        }
    }
    panic!("propagation client exchange did not quiesce");
}

fn pump_upload(
    client: &mut ClientHarness,
    sink: &mut UploadSink,
    mut to_sink: Vec<Vec<u8>>,
    mut to_client: Vec<Vec<u8>>,
) {
    for _ in 0..512 {
        if !to_sink.is_empty() {
            to_client.extend(sink.receive(core::mem::take(&mut to_sink)));
        }
        if !to_client.is_empty() {
            to_sink.extend(client.receive(core::mem::take(&mut to_client)));
        }
        if to_sink.is_empty() && to_client.is_empty() {
            return;
        }
    }
    panic!("propagation upload did not quiesce");
}

fn propagation_announce() -> Vec<u8> {
    PropagationNodeAnnounce {
        legacy_support: false,
        timebase: 1_700_000_000,
        enabled: true,
        transfer_limit_kb: 256,
        sync_limit_kb: 10_240,
        stamp_cost: 0,
        stamp_cost_flexibility: 3,
        peering_cost: 18,
        metadata: Vec::new(),
    }
    .encode()
    .expect("propagation announce")
}

#[test]
fn propagation_client_requires_the_delivery_identity() {
    let delivery_identity = identity(1);
    let delivery_hash = *delivery_identity.hash();
    let delivery =
        LxmfNode::delivery_destination(identity_copy(&delivery_identity)).expect("delivery");
    let propagation = PropagationTransport::destination(identity(2)).expect("propagation client");
    let mut core = node();
    let lxmf = LxmfNode::register(&mut core, delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut core, propagation)
        .expect("register propagation client");
    let mut router = LxmfRouter::new(lxmf, delivery_hash, RouterConfig::default());

    assert_eq!(
        router.enable_propagation_client(propagation, PropagationClientConfig::default()),
        Err(RouterError::IdentityMismatch)
    );
}

#[test]
fn configured_propagation_node_without_a_path_is_selected_and_requested() {
    let client_identity = identity(3);
    let client_identity_hash = *client_identity.hash();
    let delivery =
        LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("delivery");
    let delivery_hash = *delivery.hash();
    let propagation = PropagationTransport::destination(identity_copy(&client_identity))
        .expect("propagation client");
    let recipient_identity = identity(4);
    let recipient =
        LxmfNode::delivery_destination(identity_copy(&recipient_identity)).expect("recipient");
    let recipient_hash = *recipient.hash();
    let preferred = DestinationHash::new([0x42; 16]);

    let mut core = node();
    core.remember_identity(recipient_hash, public_identity(&recipient_identity));
    let lxmf = LxmfNode::register(&mut core, delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut core, propagation)
        .expect("register propagation client");
    let mut router = LxmfRouter::new(lxmf, client_identity_hash, RouterConfig::default());
    router
        .enable_propagation_client(propagation, PropagationClientConfig::default())
        .expect("matching propagation identity");

    assert!(!core.has_path(&preferred));
    let _ = router
        .select_outbound_propagation_node(&mut core, Some(preferred))
        .expect("configured node is selectable before path discovery");
    assert_eq!(router.outbound_propagation_node(), Some(preferred));

    let message = Message::create(
        recipient_hash.into_bytes(),
        delivery_hash.into_bytes(),
        &client_identity,
        NOW_UNIX,
        Vec::new(),
        b"discover propagation path".to_vec(),
        Vec::new(),
        DeliveryMethod::Propagated,
    )
    .expect("signed LXMF message");
    let message_id = message.message_id;
    let _ = router
        .enqueue(&core, message)
        .expect("queue before propagation path exists");

    let output = router
        .tick(&mut core)
        .expect("request missing propagation path");
    assert!(
        !output.core.actions.is_empty(),
        "a path request must be emitted"
    );
    assert_eq!(
        router
            .outbound()
            .get(&message_id)
            .expect("message remains queued during discovery")
            .attempts,
        1,
    );
}

/// Until order 2002 a missing cached announce made an orphan even with the
/// identity present, which on a path-capped client became a request ring
/// (now `order2034_an_idle_capped_client_sends_no_path_requests`). The
/// metadata is whole without the cached announce — the
/// [`KnownPropagationNode`] holds the decoded announce itself — so the node
/// stays known and nothing is asked.
#[test]
fn propagation_metadata_without_cached_announce_stays_known_and_quiet() {
    let client_identity = identity(7);
    let client_identity_hash = *client_identity.hash();
    let delivery =
        LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("delivery");
    let propagation = PropagationTransport::destination(identity_copy(&client_identity))
        .expect("propagation client");
    let server_identity = identity(8);
    let server_destination = Destination::new(
        Some(identity_copy(&server_identity)),
        Direction::In,
        DestinationType::Single,
        APP_NAME,
        &[PROPAGATION_ASPECT],
    )
    .expect("server propagation destination");
    let server_hash = *server_destination.hash();

    let mut core = node();
    core.remember_identity(server_hash, public_identity(&server_identity));
    let lxmf = LxmfNode::register(&mut core, delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut core, propagation)
        .expect("register propagation client");
    let mut router = LxmfRouter::new(lxmf, client_identity_hash, RouterConfig::default());
    router
        .enable_propagation_client(propagation, PropagationClientConfig::default())
        .expect("matching propagation identity");
    assert!(router.restore_known_propagation_node(KnownPropagationNode {
        destination: server_hash,
        announce: PropagationNodeAnnounce::decode(&propagation_announce())
            .expect("propagation metadata"),
    }));
    assert!(core
        .storage()
        .get_identity(server_hash.as_bytes())
        .is_some());
    assert!(core
        .storage()
        .get_announce_cache(server_hash.as_bytes())
        .is_none());

    let first = router.tick(&mut core).expect("tick with whole metadata");
    assert!(
        first.core.actions.is_empty(),
        "a known node whose identity is present asks the network for nothing"
    );
    assert!(router.known_propagation_node(&server_hash).is_some());

    let second = router.tick(&mut core).expect("still quiet");
    assert!(second.core.actions.is_empty(), "and stays quiet");
    assert!(router.known_propagation_node(&server_hash).is_some());
}

#[test]
fn incomplete_restored_propagation_path_is_removed_before_recovery_request() {
    let client_identity = identity(13);
    let client_identity_hash = *client_identity.hash();
    let delivery =
        LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("delivery");
    let delivery_hash = *delivery.hash();
    let propagation = PropagationTransport::destination(identity_copy(&client_identity))
        .expect("propagation client");
    let recipient_identity = identity(14);
    let recipient =
        LxmfNode::delivery_destination(identity_copy(&recipient_identity)).expect("recipient");
    let recipient_hash = *recipient.hash();
    let preferred = DestinationHash::new([0x62; 16]);

    let mut core = node();
    core.remember_identity(recipient_hash, public_identity(&recipient_identity));
    let path_expiry = core.now_ms() + 60_000;
    core.storage_mut().set_path(
        preferred.into_bytes(),
        PathEntry {
            hops: 1,
            expires_ms: path_expiry,
            interface_index: 0,
            random_blobs: Vec::new(),
            next_hop: None,
            via_peer: None,
        },
    );
    let lxmf = LxmfNode::register(&mut core, delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut core, propagation)
        .expect("register propagation client");
    let mut router = LxmfRouter::new(lxmf, client_identity_hash, RouterConfig::default());
    router
        .enable_propagation_client(propagation, PropagationClientConfig::default())
        .expect("matching propagation identity");
    let _ = router
        .select_outbound_propagation_node(&mut core, Some(preferred))
        .expect("configured node is selectable from its restored path");

    let message = Message::create(
        recipient_hash.into_bytes(),
        delivery_hash.into_bytes(),
        &client_identity,
        NOW_UNIX,
        Vec::new(),
        b"recover propagation metadata".to_vec(),
        Vec::new(),
        DeliveryMethod::Propagated,
    )
    .expect("signed LXMF message");
    let _ = router
        .enqueue(&core, message)
        .expect("queue with incomplete restored propagation state");

    assert!(core.has_path(&preferred));
    let output = router
        .tick(&mut core)
        .expect("replace incomplete path and request a fresh announce");

    assert!(!core.has_path(&preferred));
    assert!(
        !output.core.actions.is_empty(),
        "recovery must emit a fresh path request"
    );
}

#[test]
fn configured_inbound_sync_without_a_path_matches_python_path_requested_state() {
    let client_identity = identity(5);
    let client_identity_hash = *client_identity.hash();
    let delivery =
        LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("delivery");
    let propagation = PropagationTransport::destination(identity_copy(&client_identity))
        .expect("propagation client");
    let preferred = DestinationHash::new([0x52; 16]);

    let mut core = node();
    let lxmf = LxmfNode::register(&mut core, delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut core, propagation)
        .expect("register propagation client");
    let mut router = LxmfRouter::new(lxmf, client_identity_hash, RouterConfig::default());
    router
        .enable_propagation_client(propagation, PropagationClientConfig::default())
        .expect("matching propagation identity");
    let _ = router
        .select_outbound_propagation_node(&mut core, Some(preferred))
        .expect("select configured propagation node");

    let requested = router
        .request_messages_from_propagation_node(&mut core, None)
        .expect("start mailbox synchronisation without a route");
    assert!(!requested.core.actions.is_empty());
    assert_eq!(
        router.propagation_client_state(),
        Some(PropagationClientState::PathRequested)
    );
}

#[test]
fn malformed_list_fails_without_a_response_received_transition() {
    let client_identity = identity(1);
    let client_identity_hash = *client_identity.hash();
    let delivery =
        LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("delivery");
    let propagation = PropagationTransport::destination(identity_copy(&client_identity))
        .expect("propagation client");
    let mut core = node();
    let lxmf = LxmfNode::register(&mut core, delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut core, propagation)
        .expect("register propagation client");
    let router = LxmfRouter::new(lxmf, client_identity_hash, RouterConfig::default());
    let mut runtime = PropagationRuntime::new(propagation, PropagationClientConfig::default());
    runtime.client.state = PropagationClientState::RequestSent;
    let mut output = RouterOutput::default();

    runtime
        .handle_list_response(&router, &mut core, &[0xc1], &mut output)
        .expect("malformed response is a transfer failure");

    assert_eq!(runtime.client.state, PropagationClientState::TransferFailed);
    assert_eq!(
        output.events,
        vec![RouterEvent::PropagationSyncState(PropagationSyncStatus {
            state: PropagationClientState::TransferFailed,
            progress: 0.0,
            transfer_size: None,
        })]
    );
}

#[test]
fn receiving_progress_emits_updated_sync_status_without_a_state_change() {
    let client_identity = identity(2);
    let client_identity_hash = *client_identity.hash();
    let delivery =
        LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("delivery");
    let propagation = PropagationTransport::destination(identity_copy(&client_identity))
        .expect("propagation client");
    let mut core = node();
    let lxmf = LxmfNode::register(&mut core, delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut core, propagation)
        .expect("register propagation client");
    let mut router = LxmfRouter::new(lxmf, client_identity_hash, RouterConfig::default());
    let mut runtime = PropagationRuntime::new(propagation, PropagationClientConfig::default());
    runtime.client.state = PropagationClientState::RequestSent;
    let link_id = LinkId::new([0x43; 16]);
    let mut output = RouterOutput::default();

    for progress in [0.25, 0.5] {
        runtime
            .handle_transport_event(
                &mut router,
                &mut core,
                PropagationTransportEvent::RequestProgress {
                    link_id,
                    kind: PropagationRequestKind::Get,
                    progress,
                    transfer_size: 4_096,
                },
                NOW_UNIX,
                &mut output,
            )
            .expect("handle mailbox progress");
    }

    assert_eq!(
        output.events,
        vec![
            RouterEvent::PropagationSyncState(PropagationSyncStatus {
                state: PropagationClientState::Receiving,
                progress: 0.25,
                transfer_size: Some(4_096),
            }),
            RouterEvent::PropagationSyncState(PropagationSyncStatus {
                state: PropagationClientState::Receiving,
                progress: 0.5,
                transfer_size: Some(4_096),
            }),
        ]
    );
}

#[test]
fn router_encrypts_stamps_uploads_and_awaits_collection_of_a_propagated_message() {
    let client_identity = identity(10);
    let client_identity_hash = *client_identity.hash();
    let client_delivery =
        LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("delivery");
    let client_delivery_hash = *client_delivery.hash();
    let client_propagation =
        PropagationTransport::destination(identity_copy(&client_identity)).expect("client PN");

    let recipient_identity = identity(20);
    let recipient_delivery =
        LxmfNode::delivery_destination(identity_copy(&recipient_identity)).expect("recipient");
    let recipient_hash = *recipient_delivery.hash();

    let mut client_node = node();
    client_node.remember_identity(recipient_hash, public_identity(&recipient_identity));
    let lxmf = LxmfNode::register(&mut client_node, client_delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut client_node, client_propagation)
        .expect("register propagation client");
    let mut router = LxmfRouter::new(lxmf, client_identity_hash, RouterConfig::default());
    router
        .enable_propagation_client(propagation, PropagationClientConfig::default())
        .expect("matching propagation identity");
    let mut client = ClientHarness {
        node: client_node,
        router,
        events: Vec::new(),
    };

    let mut server_node = node();
    let mut server_destination = Destination::new(
        Some(identity(30)),
        Direction::In,
        DestinationType::Single,
        APP_NAME,
        &[PROPAGATION_ASPECT],
    )
    .expect("server propagation destination");
    server_destination.set_accepts_links(true);
    server_destination.set_proof_strategy(ProofStrategy::All);
    let server_hash = *server_destination.hash();
    server_node.register_destination(server_destination);
    let mut sink = UploadSink {
        node: server_node,
        uploads: Vec::new(),
    };

    let announced = sink
        .node
        .announce_destination(&server_hash, Some(&propagation_announce()))
        .expect("announce propagation node");
    pump_upload(
        &mut client,
        &mut sink,
        Vec::new(),
        take_packets(announced.actions),
    );
    assert!(client.router.known_propagation_node(&server_hash).is_some());

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(server_hash))
        .expect("select propagation node");
    assert!(client.absorb_router(selected).is_empty());

    let message = Message::create(
        recipient_hash.into_bytes(),
        client_delivery_hash.into_bytes(),
        &client_identity,
        NOW_UNIX,
        b"origin upload".to_vec(),
        b"recipient encrypted".to_vec(),
        Vec::new(),
        DeliveryMethod::Propagated,
    )
    .expect("signed LXMF message");
    let message_id = message.message_id;
    let queued = client
        .router
        .enqueue(&client.node, message)
        .expect("queue propagated message");
    assert!(client.absorb_router(queued).is_empty());

    let prepared = client
        .router
        .tick(&mut client.node)
        .expect("prepare upload");
    let to_sink = client.absorb_router(prepared);
    let request = client
        .events
        .iter()
        .find_map(|event| match event {
            RouterEvent::PropagationStampPending(request) if request.message_id == message_id => {
                Some(*request)
            }
            _ => None,
        })
        .expect("detached propagation stamp request");
    assert_eq!(request.target_cost, 0);
    pump_upload(&mut client, &mut sink, to_sink, Vec::new());

    // Re-emitting the same detached work lets a host recover after an
    // interrupted calculation, but advancing that derived retry cursor alone
    // must not request another identical durable checkpoint.
    client.router.persistence_dirty = false;
    client.router.next_job_ms = client.node.now_ms();
    client
        .router
        .outbound
        .get_mut(&message_id)
        .expect("queued message")
        .next_attempt_ms = client.node.now_ms();
    let repeated = client
        .router
        .tick(&mut client.node)
        .expect("re-emit detached propagation stamp request");
    assert!(repeated.events.iter().any(|event| matches!(
        event,
        RouterEvent::PropagationStampPending(repeated) if *repeated == request
    )));
    assert!(!repeated
        .events
        .iter()
        .any(|event| matches!(event, RouterEvent::PersistenceRequested)));

    let propagation_stamp = [0x5a; 32];
    let stamped = client
        .router
        .set_outbound_propagation_stamp(&message_id, propagation_stamp, client.node.now_ms())
        .expect("attach propagation stamp");
    assert!(client.absorb_router(stamped).is_empty());
    let attempts_before_link = client
        .router
        .outbound()
        .get(&message_id)
        .expect("queued message")
        .attempts;
    let connecting = client
        .router
        .tick(&mut client.node)
        .expect("establish propagation link");
    assert_eq!(
        client
            .router
            .outbound()
            .get(&message_id)
            .expect("connecting message")
            .attempts,
        attempts_before_link + 1,
        "establishing the propagation link charges exactly one logical attempt"
    );
    let to_sink = client.absorb_router(connecting);
    pump_upload(&mut client, &mut sink, to_sink, Vec::new());

    let attempts_before_submission = client
        .router
        .outbound()
        .get(&message_id)
        .expect("connected message")
        .attempts;
    let submitted = client.router.tick(&mut client.node).expect("submit upload");
    assert_eq!(
        client
            .router
            .outbound()
            .get(&message_id)
            .expect("submitted message")
            .attempts,
        attempts_before_submission,
        "submitting on an established propagation link is part of the charged attempt"
    );
    let to_sink = client.absorb_router(submitted);
    pump_upload(&mut client, &mut sink, to_sink, Vec::new());

    assert!(!client.router.outbound().contains_key(&message_id));
    // The node accepted it; the recipient has not collected it. Reporting
    // `Sent` here would be indistinguishable from a direct delivery that
    // reached the recipient's own destination.
    assert!(client.events.iter().any(|event| matches!(
        event,
        RouterEvent::MessageState {
            message_id: completed,
            state: super::super::MessageState::AwaitingCollection,
        } if completed == &message_id
    )));
    assert!(
        !client.events.iter().any(|event| matches!(
            event,
            RouterEvent::MessageState {
                message_id: completed,
                state: super::super::MessageState::Sent,
            } if completed == &message_id
        )),
        "an upload to a propagation node is never reported as sent to the recipient"
    );
    // The message's own two moments, in order and once each. The link they
    // rode on is narrated separately, by `PropagationSyncState`, which cannot
    // say which message was on it.
    assert_eq!(
        reported_states(&client, &message_id),
        vec![
            super::super::MessageState::Sending,
            super::super::MessageState::AwaitingCollection
        ],
        "an upload reports its submission and then its verdict: {:?}",
        client.events
    );
    assert_eq!(sink.uploads.len(), 1);

    let upload = &sink.uploads[0];
    let mut position = 0;
    assert_eq!(crate::msgpack::array_len(upload, &mut position), Ok(2));
    assert_eq!(
        crate::msgpack::read_f64(upload, &mut position),
        Ok(NOW_UNIX)
    );
    assert_eq!(crate::msgpack::array_len(upload, &mut position), Ok(1));
    let stamped_transient =
        crate::msgpack::read_bin(upload, &mut position).expect("stamped transient bytes");
    assert_eq!(position, upload.len());
    let stamp_offset = stamped_transient.len() - propagation_stamp.len();
    let (unstamped, outer_stamp) = stamped_transient.split_at(stamp_offset);
    assert_eq!(outer_stamp, propagation_stamp);
    assert_eq!(&unstamped[..16], recipient_hash.as_bytes());
    assert_eq!(full_hash(unstamped), request.transient_id);
    // 1395: the proven upload names the id the node stores it under, for
    // the sender's `/lev/status` question.
    assert!(
        client.events.iter().any(|event| event
            == &RouterEvent::PropagationUploaded {
                message_id,
                transient_id: full_hash(unstamped),
            }),
        "the proven upload names its transient id: {:?}",
        client.events
    );

    let clear_tail = recipient_delivery
        .decrypt(&unstamped[16..])
        .expect("recipient decrypts upload");
    let mut packed = Vec::with_capacity(16 + clear_tail.len());
    packed.extend_from_slice(recipient_hash.as_bytes());
    packed.extend_from_slice(&clear_tail);
    let decoded = Message::unpack(
        &packed,
        None,
        Some(&public_identity(&client_identity)),
        DeliveryMethod::Propagated,
    )
    .expect("recipient decodes clear LXMF message");
    assert_eq!(decoded.message_id, message_id);
    assert_eq!(decoded.verification, Verification::Valid);
    assert_eq!(decoded.content, b"recipient encrypted");
}

fn assert_upload_failure_closes_link(reason: PropagationUploadFailure) {
    let client_identity = identity(40);
    let client_identity_hash = *client_identity.hash();
    let client_delivery =
        LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("delivery");
    let client_delivery_hash = *client_delivery.hash();
    let client_propagation =
        PropagationTransport::destination(identity_copy(&client_identity)).expect("client PN");

    let mut client_node = node();
    let lxmf = LxmfNode::register(&mut client_node, client_delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut client_node, client_propagation)
        .expect("register propagation client");
    let mut router = LxmfRouter::new(lxmf, client_identity_hash, RouterConfig::default());
    router
        .enable_propagation_client(propagation, PropagationClientConfig::default())
        .expect("matching propagation identity");
    let mut client = ClientHarness {
        node: client_node,
        router,
        events: Vec::new(),
    };

    let mut server_node = node();
    let mut server_destination = Destination::new(
        Some(identity(41)),
        Direction::In,
        DestinationType::Single,
        APP_NAME,
        &[PROPAGATION_ASPECT],
    )
    .expect("server propagation destination");
    server_destination.set_accepts_links(true);
    server_destination.set_proof_strategy(ProofStrategy::All);
    let server_hash = *server_destination.hash();
    server_node.register_destination(server_destination);
    let mut sink = UploadSink {
        node: server_node,
        uploads: Vec::new(),
    };

    let announced = sink
        .node
        .announce_destination(&server_hash, Some(&propagation_announce()))
        .expect("announce propagation node");
    pump_upload(
        &mut client,
        &mut sink,
        Vec::new(),
        take_packets(announced.actions),
    );
    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(server_hash))
        .expect("select propagation node");
    assert!(client.absorb_router(selected).is_empty());

    let connecting = client
        .router
        .propagation
        .as_mut()
        .expect("propagation runtime")
        .transport
        .ensure_link(&mut client.node, server_hash)
        .expect("start propagation link");
    let to_sink = client.absorb_core(connecting.core);
    pump_upload(&mut client, &mut sink, to_sink, Vec::new());
    let link_id = client
        .router
        .propagation
        .as_ref()
        .and_then(|runtime| runtime.transport.active_link(&server_hash))
        .expect("established propagation link");
    assert!(client
        .node
        .link(&link_id)
        .is_some_and(|link| link.is_active()));

    let message = Message::create(
        client_delivery_hash.into_bytes(),
        client_delivery_hash.into_bytes(),
        &client_identity,
        NOW_UNIX,
        b"retry teardown".to_vec(),
        Vec::new(),
        Vec::new(),
        DeliveryMethod::Propagated,
    )
    .expect("signed LXMF message");
    let message_id = message.message_id;
    let queued = client
        .router
        .enqueue(&client.node, message)
        .expect("queue propagated message");
    assert!(client.absorb_router(queued).is_empty());
    {
        let entry = client
            .router
            .outbound
            .get_mut(&message_id)
            .expect("queued message");
        entry.set_state(
            super::super::MessageState::Sending,
            &mut client.router.build_epochs,
        );
        entry.attempts = 1;
        entry.progress = 0.75;
    }

    let mut runtime = client
        .router
        .propagation
        .take()
        .expect("propagation runtime");
    let mut output = RouterOutput::default();
    runtime
        .handle_transport_event(
            &mut client.router,
            &mut client.node,
            PropagationTransportEvent::UploadFailed {
                link_id,
                message_id,
                reason,
            },
            NOW_UNIX,
            &mut output,
        )
        .expect("handle upload failure");
    client.router.propagation = Some(runtime);

    let entry = client
        .router
        .outbound()
        .get(&message_id)
        .expect("message scheduled for retry");
    assert_eq!(entry.state(), super::super::MessageState::Outbound);
    assert_eq!(
        entry.attempts, 1,
        "failure does not charge a second attempt"
    );
    assert_eq!(
        entry.next_attempt_ms,
        client
            .node
            .now_ms()
            .saturating_add(super::super::DELIVERY_RETRY_WAIT_MS)
    );
    assert_eq!(entry.progress, 0.01);
    // 1330: the retry says why, as a direct attempt's does.
    assert!(
        output.events.contains(&RouterEvent::AttemptFailed {
            message_id,
            reason: super::super::AttemptFailure::Upload(reason),
        }),
        "{:?}",
        output.events
    );
    assert!(
        !output.core.actions.is_empty(),
        "failed upload emits a Link close packet before retry"
    );
    assert!(output.core.events.iter().any(
        |event| matches!(event, NodeEvent::LinkClosed { link_id: closed, .. } if *closed == link_id)
    ));
    assert!(client.node.link(&link_id).is_none());
}

#[test]
fn packet_and_resource_upload_failures_close_the_link_before_retry() {
    assert_upload_failure_closes_link(PropagationUploadFailure::PacketTimeout);
    assert_upload_failure_closes_link(PropagationUploadFailure::Resource(ResourceError::Timeout));
}

/// A client and an in-memory mailbox node, both real `NodeCore`s, holding one
/// message the client already has and one it does not. The `/get` answer for
/// the second is deliberately larger than a Link packet, so the node replies
/// with a Resource: that transfer is what the abandoned-round mvr below needs
/// in flight, and what the end-to-end drain needs to complete.
struct MailboxPair {
    client: ClientHarness,
    server: MailboxServer,
    client_identity_hash: [u8; 16],
    content: Vec<u8>,
    message_id: [u8; 32],
    client_clock: Rc<Cell<u64>>,
    server_clock: Rc<Cell<u64>>,
}

fn mailbox_pair() -> MailboxPair {
    mailbox_pair_with(PropagationClientConfig::default())
}

/// The message source every mailbox fixture signs with.
fn mailbox_source() -> (Identity, DestinationHash) {
    let source = identity(101);
    let source_hash = Destination::compute_destination_hash(
        &Destination::compute_name_hash(APP_NAME, &[DELIVERY_ASPECT]),
        source.hash(),
    );
    (source, source_hash)
}

/// A mailbox client on the fixture's delivery identity, on a node of its
/// own. Called twice, it gives two devices sharing one identity.
fn mailbox_client(config: PropagationClientConfig) -> (ClientHarness, Rc<Cell<u64>>) {
    let client_identity = identity(1);
    let client_identity_hash = *client_identity.hash();
    let client_delivery =
        LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("delivery");
    let client_propagation =
        PropagationTransport::destination(identity_copy(&client_identity)).expect("client PN");

    let (mut client_node, client_clock) = node_and_clock();
    let lxmf = LxmfNode::register(&mut client_node, client_delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut client_node, client_propagation)
        .expect("register propagation client");
    let mut router = LxmfRouter::new(lxmf, client_identity_hash, RouterConfig::default());
    router
        .enable_propagation_client(propagation, config)
        .expect("matching propagation identity");

    let (source, source_hash) = mailbox_source();
    client_node.remember_identity(source_hash, public_identity(&source));
    let client = ClientHarness {
        node: client_node,
        router,
        events: Vec::new(),
    };
    (client, client_clock)
}

fn mailbox_pair_with(config: PropagationClientConfig) -> MailboxPair {
    let client_identity = identity(1);
    let client_identity_hash = *client_identity.hash();
    let client_delivery_hash = *LxmfNode::delivery_destination(identity_copy(&client_identity))
        .expect("delivery")
        .hash();
    let (mut client, client_clock) = mailbox_client(config);
    let (source, source_hash) = mailbox_source();

    let (mut server_node, server_clock) = node_and_clock();
    let server_identity = identity(51);
    let mut server_destination = Destination::new(
        Some(server_identity),
        Direction::In,
        DestinationType::Single,
        APP_NAME,
        &[PROPAGATION_ASPECT],
    )
    .expect("server propagation destination");
    server_destination.set_accepts_links(true);
    let server_destination_hash = *server_destination.hash();
    server_node.register_destination(server_destination);
    server_node.register_request_handler(
        server_destination_hash,
        MESSAGE_GET_PATH,
        RequestPolicy::AllowAll,
    );
    server_node.remember_identity(client_delivery_hash, public_identity(&client_identity));

    let content: Vec<u8> = (0..2_048)
        .map(|index| ((index * 73 + 19) & 0xff) as u8)
        .collect();
    let message = Message::create(
        client_delivery_hash.into_bytes(),
        source_hash.into_bytes(),
        &source,
        NOW_UNIX,
        b"propagation e2e".to_vec(),
        content.clone(),
        Vec::new(),
        DeliveryMethod::Direct,
    )
    .expect("signed LXMF message");
    assert!(message.stamp.is_none());
    let packed = message.pack();
    let encrypted = server_node
        .encrypt_for_destination(&client_delivery_hash, &packed[16..])
        .expect("destination encryption");
    let mut propagated = Vec::with_capacity(16 + encrypted.len());
    propagated.extend_from_slice(client_delivery_hash.as_bytes());
    propagated.extend_from_slice(&encrypted);
    let fresh = full_hash(&propagated);
    let already_have = [0x42; 32];

    let mut mailbox = BTreeSet::new();
    mailbox.insert(already_have);
    mailbox.insert(fresh);
    let server = MailboxServer {
        node: server_node,
        propagation_destination: server_destination_hash,
        mailbox,
        already_have,
        fresh,
        fresh_bytes: propagated,
        identified: None,
        list_requests: 0,
        download_requests: 0,
        acknowledgement_requests: 0,
        purge_rounds: Vec::new(),
        response_used_resource: false,
        reference_node: false,
        served: 0,
        identifications: 0,
        lose_list_responses: 0,
        lose_get_responses: 0,
        withheld: Vec::new(),
    };
    client
        .router
        .insert_bounded_id(already_have, NOW_UNIX - 1.0, false);
    client
        .router
        .insert_bounded_id(already_have, NOW_UNIX - 1.0, true);
    MailboxPair {
        client,
        server,
        client_identity_hash,
        content,
        message_id: message.message_id,
        client_clock,
        server_clock,
    }
}

#[test]
fn in_memory_mailbox_client_discovers_downloads_delivers_and_purges() {
    let MailboxPair {
        mut client,
        mut server,
        client_identity_hash,
        content,
        message_id,
        ..
    } = mailbox_pair();
    let already_have = server.already_have;
    let fresh = server.fresh;

    // Discovery is real NodeCore announce processing, not direct state
    // injection into PropagationTransport.
    let announce = server
        .node
        .announce_destination(
            &server.propagation_destination,
            Some(&propagation_announce()),
        )
        .expect("announce propagation node");
    pump(
        &mut client,
        &mut server,
        Vec::new(),
        take_packets(announce.actions),
    );
    assert!(client.node.has_path(&server.propagation_destination));
    assert!(client
        .router
        .propagation
        .as_ref()
        .and_then(|runtime| runtime
            .transport
            .known_node(&server.propagation_destination))
        .is_some());

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(server.propagation_destination))
        .expect("select propagation node");
    let mut to_server = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("request mailbox");
    to_server.extend(client.absorb_router(requested));
    pump(&mut client, &mut server, to_server, Vec::new());

    assert_eq!(server.identified, Some(client_identity_hash));
    assert_eq!(server.list_requests, 1);
    assert_eq!(server.download_requests, 1);
    assert_eq!(server.acknowledgement_requests, 1);
    assert!(server.response_used_resource);
    assert!(server.mailbox.is_empty());
    assert_eq!(
        server.purge_rounds,
        vec![vec![already_have], vec![fresh, fresh]]
    );

    let delivered: Vec<&Message> = client
        .events
        .iter()
        .filter_map(|event| match event {
            RouterEvent::MessageReceived(message) => Some(message.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].message_id, message_id);
    assert_eq!(delivered[0].content, content);
    assert_eq!(delivered[0].verification, Verification::Valid);
    assert_eq!(delivered[0].method, DeliveryMethod::Propagated);
    assert!(client
        .events
        .iter()
        .any(|event| matches!(event, RouterEvent::Duplicate(id) if *id == fresh)));
    assert!(client.events.iter().any(|event| matches!(
        event,
        RouterEvent::PropagationSyncComplete(PropagationSyncResult {
            received: 2,
            duplicates: 1,
        })
    )));
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::Complete)
    );
    assert!(client
        .router
        .propagation_client_transfer_size()
        .is_some_and(|size| size > 0));
    assert!(client
        .router
        .propagation
        .as_ref()
        .and_then(|runtime| runtime
            .transport
            .active_link(&server.propagation_destination))
        .is_some());
    assert!(client.router.processed_ids.contains_key(&already_have));
    assert!(client.router.processed_ids.contains_key(&fresh));
    assert!(client.router.delivered_ids.contains_key(&already_have));
    assert!(client.router.has_message(&fresh));
    assert!(client.router.delivered_ids.contains_key(&message_id));
}

/// Discover the mailbox server by its announce, select it and drain once.
fn discover_and_drain(client: &mut ClientHarness, server: &mut MailboxServer) {
    let announce = server
        .node
        .announce_destination(
            &server.propagation_destination,
            Some(&propagation_announce()),
        )
        .expect("announce propagation node");
    pump(client, server, Vec::new(), take_packets(announce.actions));
    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(server.propagation_destination))
        .expect("select propagation node");
    let to_server = client.absorb_router(selected);
    pump(client, server, to_server, Vec::new());
    drain(client, server);
}

fn drain(client: &mut ClientHarness, server: &mut MailboxServer) {
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("request mailbox");
    let to_server = client.absorb_router(requested);
    pump(client, server, to_server, Vec::new());
}

fn received_ids(client: &ClientHarness) -> Vec<[u8; 32]> {
    client
        .events
        .iter()
        .filter_map(|event| match event {
            RouterEvent::MessageReceived(message) => Some(message.message_id),
            _ => None,
        })
        .collect()
}

/// mvr for 1098 (Refs #232): `retain_synced_on_node` keeps a downloaded
/// message on the node, so a second device on the same identity receives it
/// too, and the first device does not fetch it again.
///
/// The reference client honours the flag only in its have-list
/// (`reference/LXMF/LXMF/LXMRouter.py:1581-1583`) and acknowledges every
/// download unconditionally (`:1623-1638`, "TODO: Add option to keep
/// messages on node"), which purges it on the node (`:1508-1519`). Red
/// before the fix: the acknowledgement emptied the mailbox and the second
/// device found nothing.
#[test]
fn retain_synced_on_node_leaves_a_download_for_a_second_device() {
    let retain = PropagationClientConfig {
        retain_synced_on_node: true,
        ..PropagationClientConfig::default()
    };
    let MailboxPair {
        mut client,
        mut server,
        message_id,
        ..
    } = mailbox_pair_with(retain);
    server.reference_node = true;
    let fresh = server.fresh;
    let already_have = server.already_have;

    discover_and_drain(&mut client, &mut server);
    assert_eq!(received_ids(&client), vec![message_id]);
    assert_eq!(server.served, 1);
    assert_eq!(server.acknowledgement_requests, 0);
    assert!(server.purge_rounds.is_empty());
    assert!(server.mailbox.contains(&fresh));
    assert!(server.mailbox.contains(&already_have));

    // The retained message is in the router's store now, so the have-path
    // filters it: a second drain of the same device fetches nothing.
    drain(&mut client, &mut server);
    assert_eq!(received_ids(&client), vec![message_id]);
    assert_eq!(server.list_requests, 2);
    assert_eq!(server.served, 1);
    assert_eq!(server.acknowledgement_requests, 0);
    assert!(server.mailbox.contains(&fresh));

    // A second device on the same identity finds the message still there.
    let (mut second, _clock) = mailbox_client(retain);
    discover_and_drain(&mut second, &mut server);
    assert_eq!(received_ids(&second), vec![message_id]);
    assert_eq!(server.served, 2);
    assert_eq!(server.acknowledgement_requests, 0);
}

/// The counterpart of the mvr above: without the flag the download is
/// acknowledged and the node purges it, so a second device finds nothing.
#[test]
fn without_retain_a_download_is_acknowledged_and_purged() {
    let MailboxPair {
        mut client,
        mut server,
        message_id,
        ..
    } = mailbox_pair();
    server.reference_node = true;
    let fresh = server.fresh;
    let already_have = server.already_have;

    discover_and_drain(&mut client, &mut server);
    assert_eq!(received_ids(&client), vec![message_id]);
    assert_eq!(server.served, 1);
    assert_eq!(server.acknowledgement_requests, 1);
    assert_eq!(server.purge_rounds, vec![vec![already_have], vec![fresh]]);
    assert!(server.mailbox.is_empty());

    let (mut second, _clock) = mailbox_client(PropagationClientConfig::default());
    discover_and_drain(&mut second, &mut server);
    assert!(received_ids(&second).is_empty());
    assert_eq!(server.served, 1);
}

/// mvr for leviculum#699: a drain whose first path request is lost still
/// reaches the node inside the path window.
///
/// `loquax fetch` right after its daemon starts sent its one path request in
/// the same second the daemon's TCP interface reconnected to the node; the
/// daemon had no interface to send it on, dropped it, and the client waited
/// out the whole window for an answer to a request nobody received, then
/// reported `NoPath`. Here the first request is simply never delivered, and
/// the clock is stepped through the window the way the router's tick sees it.
#[test]
fn a_drain_survives_losing_its_first_path_request() {
    let MailboxPair {
        mut client,
        mut server,
        client_clock,
        server_clock,
        ..
    } = mailbox_pair();
    // The node has announced before, so it can answer a path request for
    // itself, but the client has never heard that announce.
    let _ = server
        .node
        .announce_destination(
            &server.propagation_destination,
            Some(&propagation_announce()),
        )
        .expect("announce propagation node");
    assert!(!client.node.has_path(&server.propagation_destination));

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(server.propagation_destination))
        .expect("select propagation node");
    let _ = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("request mailbox");
    let lost = client.absorb_router(requested);
    assert_eq!(lost.len(), 1, "the drain opens with one path request");
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::PathRequested)
    );

    // Step both clocks through the path window a tick at a time, delivering
    // everything either side sends from here on. The first request stays
    // lost. The node answers a path request with a deferred announce, so it
    // is ticked as well.
    let start = client_clock.get();
    let mut repeats = 0;
    while client_clock.get() < start + PROPAGATION_PATH_TIMEOUT_MS {
        client_clock.set(client_clock.get() + 250);
        server_clock.set(server_clock.get() + 250);
        let ticked = client.router.tick(&mut client.node).expect("router tick");
        let to_server = client.absorb_router(ticked);
        if !to_server.is_empty() {
            repeats += 1;
        }
        let timeout = server.node.handle_timeout();
        let to_client = server.absorb_core(timeout);
        pump(&mut client, &mut server, to_server, to_client);
        if client.node.has_path(&server.propagation_destination) {
            break;
        }
    }
    assert_eq!(repeats, 1, "the lost request is repeated exactly once");
    assert!(
        client.node.has_path(&server.propagation_destination),
        "the repeated request found the node inside the path window"
    );

    // The rest of the round runs as it would have from the first request.
    let ticked = client.router.tick(&mut client.node).expect("router tick");
    let to_server = client.absorb_router(ticked);
    pump(&mut client, &mut server, to_server, Vec::new());
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::Complete)
    );
    assert_eq!(server.list_requests, 1);
}

/// leviculum#719: with a budget of its own, a drain keeps asking for the path
/// until that budget ends, not for a fixed two requests.
///
/// A 60 s `loquax fetch` sent its requests at 0 and 7 s and reported `NoPath`
/// at 14 s with 46 s unused. Here the first three requests (0, 7, 14 s) are
/// lost and the fourth, at 21 s, is answered inside a 60 s budget.
#[test]
fn a_drain_with_a_budget_keeps_asking_until_its_fourth_request_is_answered() {
    let MailboxPair {
        mut client,
        mut server,
        client_clock,
        server_clock,
        ..
    } = mailbox_pair();
    let _ = server
        .node
        .announce_destination(
            &server.propagation_destination,
            Some(&propagation_announce()),
        )
        .expect("announce propagation node");
    client
        .router
        .set_propagation_path_timeout_ms(60_000)
        .expect("propagation client enabled");

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(server.propagation_destination))
        .expect("select propagation node");
    let _ = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("request mailbox");
    let first = client.absorb_router(requested);
    assert_eq!(first.len(), 1, "the drain opens with one path request");
    let start = client_clock.get();

    let mut sent_at = vec![start];
    while client_clock.get() < start + 60_000 {
        client_clock.set(client_clock.get() + 250);
        server_clock.set(server_clock.get() + 250);
        let ticked = client.router.tick(&mut client.node).expect("router tick");
        let mut to_server = client.absorb_router(ticked);
        if !to_server.is_empty() {
            sent_at.push(client_clock.get());
            if sent_at.len() <= 3 {
                to_server.clear();
            }
        }
        let timeout = server.node.handle_timeout();
        let to_client = server.absorb_core(timeout);
        pump(&mut client, &mut server, to_server, to_client);
        if client.node.has_path(&server.propagation_destination) {
            break;
        }
    }
    assert_eq!(
        sent_at,
        vec![start, start + 7_000, start + 14_000, start + 21_000],
        "one request every PATH_REQUEST_WAIT_MS, the fourth answered"
    );
    assert!(client.node.has_path(&server.propagation_destination));

    let ticked = client.router.tick(&mut client.node).expect("router tick");
    let to_server = client.absorb_router(ticked);
    pump(&mut client, &mut server, to_server, Vec::new());
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::Complete)
    );
    // The phase ends on the tick that sees the path, after the node's
    // deferred announce answered the fourth request and before a fifth fell
    // due.
    let answered_after = client_clock.get() - start;
    assert!(
        (21_000..28_000).contains(&answered_after),
        "{answered_after}"
    );
    assert_eq!(
        client.router.propagation_client_path_attempts(&client.node),
        Some(PropagationPathAttempts {
            requests: 4,
            waited_ms: answered_after,
        })
    );
}

/// leviculum#719: the budget, not `PROPAGATION_PATH_TIMEOUT_MS`, ends the path
/// phase. A 10 s budget holds exactly two requests (0 and 7 s) and reports
/// `NoPath` at 10 s, four seconds before the default window would.
#[test]
fn a_drain_budget_shorter_than_the_default_window_ends_the_path_phase() {
    let MailboxPair {
        mut client,
        mut server,
        client_clock,
        ..
    } = mailbox_pair();
    client
        .router
        .set_propagation_path_timeout_ms(10_000)
        .expect("propagation client enabled");

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(server.propagation_destination))
        .expect("select propagation node");
    let _ = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("request mailbox");
    let first = client.absorb_router(requested);
    assert_eq!(first.len(), 1, "the drain opens with one path request");
    let start = client_clock.get();

    let mut requests = 1;
    let mut no_path_at = None;
    while client_clock.get() < start + PROPAGATION_PATH_TIMEOUT_MS + 7_000 {
        client_clock.set(client_clock.get() + 250);
        let ticked = client.router.tick(&mut client.node).expect("router tick");
        if !client.absorb_router(ticked).is_empty() {
            requests += 1;
        }
        if no_path_at.is_none()
            && client.router.propagation_client_state() == Some(PropagationClientState::NoPath)
        {
            no_path_at = Some(client_clock.get() - start);
        }
    }
    // Nothing is ever delivered to the node; it exists only to be absent.
    let _ = &mut server;
    assert_eq!(requests, 2, "requests at 0 and 7 s, none after the budget");
    assert_eq!(no_path_at, Some(10_000));
    assert_eq!(
        client.router.propagation_client_path_attempts(&client.node),
        Some(PropagationPathAttempts {
            requests: 2,
            waited_ms: 10_000,
        })
    );
}

/// mvr for Codeberg #393: the round that asked for a transfer owns it.
///
/// `request_messages_from_propagation_node` replaces the client state, so a
/// round still running is abandoned there. Its `/get` answer rides on the Link
/// as an inbound Resource, and the Link is not torn down — so nothing told the
/// transfer that the reason it exists is gone, and its own watchdog went on
/// issuing part requests: `RESOURCE_MAX_RETRIES` 16 at a progressive
/// `PER_RETRY_DELAY_MS` 500 is ~60 s of backoff before any per-part time of
/// flight, which is the 93 s measured in #390. Those requests contend with the
/// round that replaced them, on the same link.
///
/// One carrier only: this drives two `NodeCore`s packet by packet over a test
/// clock, so no medium is under test and no radio is involved.
#[test]
fn a_replaced_sync_round_takes_its_inbound_transfer_with_it() {
    let MailboxPair {
        mut client,
        mut server,
        ..
    } = mailbox_pair();

    let announce = server
        .node
        .announce_destination(
            &server.propagation_destination,
            Some(&propagation_announce()),
        )
        .expect("announce propagation node");
    pump(
        &mut client,
        &mut server,
        Vec::new(),
        take_packets(announce.actions),
    );
    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(server.propagation_destination))
        .expect("select propagation node");
    let mut to_server = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("request mailbox");
    to_server.extend(client.absorb_router(requested));

    // Stop the exchange the moment the response Resource is live on the
    // client's link: that is the state an abandoned round leaves behind.
    let link_id = pump_until_incoming_resource(&mut client, &mut server, to_server);
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::Receiving)
    );

    // The application starts another round against the same node — a retry
    // after its own deadline ran out, which is how #390 hit this.
    let restarted = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("second mailbox request");
    let _ = client.absorb_router(restarted);

    // The part requests come from that Resource object and nowhere else, so
    // "the receiver stops" is exactly "the link no longer carries it".
    assert!(
        client
            .node
            .link(&link_id)
            .is_none_or(|link| !link.has_incoming_resource()),
        "the abandoned round left its inbound Resource requesting on the link"
    );
}

/// Run the exchange packet by packet until the client's propagation Link
/// carries the inbound response Resource, and return that link. Stopping
/// mid-transfer is the point: the round has to be abandoned while the
/// transfer it started is still live.
fn pump_until_incoming_resource(
    client: &mut ClientHarness,
    server: &mut MailboxServer,
    to_server: Vec<Vec<u8>>,
) -> LinkId {
    let destination = server.propagation_destination;
    let mut to_server: VecDeque<Vec<u8>> = to_server.into();
    let mut to_client: VecDeque<Vec<u8>> = VecDeque::new();
    for _ in 0..4096 {
        let live = client
            .router
            .propagation
            .as_ref()
            .and_then(|runtime| runtime.transport.active_link(&destination))
            .filter(|link_id| {
                client
                    .node
                    .link(link_id)
                    .is_some_and(|link| link.has_incoming_resource())
            });
        // Both conditions: the Resource has to be on the link AND actually
        // flowing, which is what moves the round to `Receiving`. Stopping on
        // the advertisement alone would abandon a round that had not yet
        // started the transfer under test.
        if let Some(link_id) = live {
            if client.router.propagation_client_state() == Some(PropagationClientState::Receiving) {
                return link_id;
            }
        }
        if let Some(packet) = to_client.pop_front() {
            to_server.extend(client.receive(vec![packet]));
        } else if let Some(packet) = to_server.pop_front() {
            to_client.extend(server.receive(vec![packet]));
        } else {
            panic!("the exchange quiesced before the response Resource reached the client");
        }
    }
    panic!("the response Resource never reached the client");
}

// ---------------------------------------------------------------------------
// Codeberg #196 / PR #212, batch B2: the deferred upload build and its epoch.
// U7-U9 from the plan at
// `~/.local/state/leviculum/attachments/pr212-plan.md` section 6a.
// ---------------------------------------------------------------------------

fn upload_sink(seed: u8) -> (UploadSink, DestinationHash) {
    let mut server_node = node();
    let mut server_destination = Destination::new(
        Some(identity(seed)),
        Direction::In,
        DestinationType::Single,
        APP_NAME,
        &[PROPAGATION_ASPECT],
    )
    .expect("server propagation destination");
    server_destination.set_accepts_links(true);
    server_destination.set_proof_strategy(ProofStrategy::All);
    let server_hash = *server_destination.hash();
    server_node.register_destination(server_destination);
    (
        UploadSink {
            node: server_node,
            uploads: Vec::new(),
        },
        server_hash,
    )
}

struct DeferredUploadHarness {
    client: ClientHarness,
    sink: UploadSink,
    server_hash: DestinationHash,
    message_id: [u8; 32],
}

impl DeferredUploadHarness {
    fn builds_pending(&self) -> usize {
        self.client
            .events
            .iter()
            .filter(|event| {
                matches!(event, RouterEvent::ResourceBuildPending(id) if *id == self.message_id)
            })
            .count()
    }
}

/// Drive a deferring client to the point where its next tick captures the
/// upload build: propagation node announced and selected, a message large
/// enough for the Resource representation queued, outer stamp attached, link
/// established (which makes the entry due again).
fn deferred_upload_harness(
    client_seed: u8,
    server_seed: u8,
    recipient_seed: u8,
) -> DeferredUploadHarness {
    let client_identity = identity(client_seed);
    let client_identity_hash = *client_identity.hash();
    let client_delivery =
        LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("delivery");
    let client_delivery_hash = *client_delivery.hash();
    let client_propagation =
        PropagationTransport::destination(identity_copy(&client_identity)).expect("client PN");

    let recipient_identity = identity(recipient_seed);
    let recipient_delivery =
        LxmfNode::delivery_destination(identity_copy(&recipient_identity)).expect("recipient");
    let recipient_hash = *recipient_delivery.hash();

    let mut client_node = node();
    client_node.remember_identity(recipient_hash, public_identity(&recipient_identity));
    let lxmf = LxmfNode::register(&mut client_node, client_delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut client_node, client_propagation)
        .expect("register propagation client");
    let mut router = LxmfRouter::new(
        lxmf,
        client_identity_hash,
        RouterConfig {
            defer_resource_builds: true,
            ..RouterConfig::default()
        },
    );
    router
        .enable_propagation_client(propagation, PropagationClientConfig::default())
        .expect("matching propagation identity");
    let mut client = ClientHarness {
        node: client_node,
        router,
        events: Vec::new(),
    };

    let (mut sink, server_hash) = upload_sink(server_seed);
    let announced = sink
        .node
        .announce_destination(&server_hash, Some(&propagation_announce()))
        .expect("announce propagation node");
    pump_upload(
        &mut client,
        &mut sink,
        Vec::new(),
        take_packets(announced.actions),
    );
    assert!(client.router.known_propagation_node(&server_hash).is_some());
    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(server_hash))
        .expect("select propagation node");
    assert!(client.absorb_router(selected).is_empty());

    // A body this size puts the encoded upload above the Link-packet
    // boundary, which is the only representation the deferral covers.
    let message = Message::create(
        recipient_hash.into_bytes(),
        client_delivery_hash.into_bytes(),
        &client_identity,
        NOW_UNIX,
        b"deferred upload".to_vec(),
        vec![0x6b; 2_048],
        Vec::new(),
        DeliveryMethod::Propagated,
    )
    .expect("signed LXMF message");
    let message_id = message.message_id;
    let queued = client
        .router
        .enqueue(&client.node, message)
        .expect("queue propagated message");
    assert!(client.absorb_router(queued).is_empty());

    // First tick prepares the envelope and asks for the outer stamp.
    let prepared = client
        .router
        .tick(&mut client.node)
        .expect("prepare upload");
    let to_sink = client.absorb_router(prepared);
    pump_upload(&mut client, &mut sink, to_sink, Vec::new());
    assert!(client.events.iter().any(|event| matches!(
        event,
        RouterEvent::PropagationStampPending(request) if request.message_id == message_id
    )));
    let stamped = client
        .router
        .set_outbound_propagation_stamp(&message_id, [0x5a; 32], client.node.now_ms())
        .expect("attach propagation stamp");
    assert!(client.absorb_router(stamped).is_empty());

    // This tick establishes the propagation link; the establishment event
    // makes the queued upload due again.
    let connecting = client
        .router
        .tick(&mut client.node)
        .expect("establish propagation link");
    let to_sink = client.absorb_router(connecting);
    pump_upload(&mut client, &mut sink, to_sink, Vec::new());

    DeferredUploadHarness {
        client,
        sink,
        server_hash,
        message_id,
    }
}

/// U7 — two ticks at one instant queue one upload build.
///
/// The first tick captures and pushes the retry deadline out (C3a closes
/// D2's per-tick re-encode); the second tick at the same instant finds the
/// entry not due. The third phase forces the entry due again — as it is
/// after a retry interval — and the outstanding-build marker (C8) refuses a
/// second capture while the first is unreturned.
#[test]
fn two_ticks_at_one_instant_queue_one_upload_build() {
    let mut harness = deferred_upload_harness(60, 61, 62);
    let message_id = harness.message_id;

    let first = harness
        .client
        .router
        .tick(&mut harness.client.node)
        .expect("deferring tick");
    assert!(
        harness.client.absorb_router(first).is_empty(),
        "the deferring tick must not put the upload on the wire"
    );
    assert_eq!(harness.builds_pending(), 1, "the first tick captures");

    let second = harness
        .client
        .router
        .tick(&mut harness.client.node)
        .expect("second tick at the same instant");
    assert!(harness.client.absorb_router(second).is_empty());

    harness
        .client
        .router
        .outbound
        .get_mut(&message_id)
        .expect("queued message")
        .next_attempt_ms = harness.client.node.now_ms();
    let third = harness
        .client
        .router
        .tick(&mut harness.client.node)
        .expect("due tick with a build outstanding");
    assert!(harness.client.absorb_router(third).is_empty());

    assert_eq!(
        harness.builds_pending(),
        1,
        "the router announced more than one build for one message"
    );
    assert_eq!(
        harness.client.router.take_resource_builds().len(),
        1,
        "the build queue grew past one build for one message"
    );
    assert!(
        harness.sink.uploads.is_empty(),
        "nothing may reach the node before a commit"
    );
}

/// U9 — a recipient stamp that lands mid-build rewrites the message and
/// clears the prepared envelope (S1 on the upload path), so the handed-out
/// upload must come back `StaleBuild` and never reach the node.
#[test]
fn a_late_recipient_stamp_invalidates_a_propagated_build() {
    let mut harness = deferred_upload_harness(63, 64, 65);
    let message_id = harness.message_id;

    let deferring = harness
        .client
        .router
        .tick(&mut harness.client.node)
        .expect("deferring tick");
    assert!(harness.client.absorb_router(deferring).is_empty());
    let mut builds = harness.client.router.take_resource_builds();
    assert_eq!(builds.len(), 1, "exactly one upload build was handed out");
    assert_eq!(builds[0].message_id(), message_id);
    let built = builds
        .remove(0)
        .build(&mut OsRng)
        .expect("build off the caller's lock");

    let stamped = harness
        .client
        .router
        .set_outbound_stamp(&message_id, vec![0xa5; 32], harness.client.node.now_ms())
        .expect("attach the recipient stamp mid-build");
    let _ = harness.client.absorb_router(stamped);
    assert!(
        harness.client.router.outbound()[&message_id]
            .propagation()
            .is_none(),
        "the recipient stamp must clear the prepared envelope"
    );

    let refused = harness
        .client
        .router
        .commit_resource_build(&mut harness.client.node, built)
        .expect_err("a build from before the recipient stamp must not commit");
    assert_eq!(
        refused,
        RouterError::StaleBuild,
        "a build from before the recipient stamp is stale"
    );
    assert!(
        harness.sink.uploads.is_empty(),
        "nothing may reach the propagation node"
    );
    assert!(
        harness.client.router.outbound().contains_key(&message_id),
        "the refusal leaves the entry queued for a fresh build"
    );
}

/// U8 — a propagation-node switch re-targets every prepared envelope (S3), so
/// a build made against the old node's link must come back `StaleBuild`.
///
/// The switch is the router's own, so the first node is its own choice here:
/// a node the caller named is never swapped (1332, the test below).
#[test]
fn a_propagation_node_switch_invalidates_a_build_for_the_old_node() {
    let mut harness = deferred_upload_harness(66, 67, 68);
    let message_id = harness.message_id;
    let chosen = harness
        .client
        .router
        .select_outbound_propagation_node(&mut harness.client.node, None)
        .expect("the router chooses the only node it knows");
    let _ = harness.client.absorb_router(chosen);
    assert_eq!(
        harness.client.router.outbound_propagation_node(),
        Some(harness.server_hash)
    );

    // A second enabled propagation node becomes known through a real
    // announce.
    let (mut second_sink, second_hash) = upload_sink(69);
    let announced = second_sink
        .node
        .announce_destination(&second_hash, Some(&propagation_announce()))
        .expect("announce the second propagation node");
    let _ = harness.client.receive(take_packets(announced.actions));
    assert!(harness
        .client
        .router
        .known_propagation_node(&second_hash)
        .is_some());

    // Capture the build against the first node's link.
    let deferring = harness
        .client
        .router
        .tick(&mut harness.client.node)
        .expect("deferring tick");
    assert!(harness.client.absorb_router(deferring).is_empty());
    let mut builds = harness.client.router.take_resource_builds();
    assert_eq!(builds.len(), 1, "exactly one upload build was handed out");
    let built = builds
        .remove(0)
        .build(&mut OsRng)
        .expect("build off the caller's lock");

    // The route to the selected node disappears; the next tick moves the
    // queue to the announced alternative and re-targets the envelope.
    assert!(harness
        .client
        .node
        .remove_path(harness.server_hash.as_bytes()));
    let switching = harness
        .client
        .router
        .tick(&mut harness.client.node)
        .expect("switching tick");
    let _ = harness.client.absorb_router(switching);
    assert_eq!(
        harness.client.router.outbound_propagation_node(),
        Some(second_hash),
        "the queue must move to the announced alternative"
    );

    let refused = harness
        .client
        .router
        .commit_resource_build(&mut harness.client.node, built)
        .expect_err("a build made against the old node must not commit");
    assert_eq!(
        refused,
        RouterError::StaleBuild,
        "a build made against the old node's link is stale"
    );
    assert!(
        harness.sink.uploads.is_empty() && second_sink.uploads.is_empty(),
        "nothing may reach either node"
    );
    assert!(
        harness.client.router.outbound().contains_key(&message_id),
        "the refusal leaves the entry queued for a fresh build"
    );
}

/// 1332: a node the caller named stays the node while it has no route, even
/// with another node announced and reachable. On miauhaus a group's fresh
/// engine was told the home's node, had no path to it yet, and its first
/// tick moved the copies to another announced node without an event: the
/// home logged them handed on to its own node, whose log had no link, no
/// upload and no accept. The named node waits for its path instead, and
/// nothing reaches the other one.
#[test]
fn a_named_node_without_a_route_is_not_swapped_for_an_announced_one() {
    let mut harness = deferred_upload_harness(75, 76, 77);
    let message_id = harness.message_id;
    let (mut second_sink, second_hash) = upload_sink(78);
    let announced = second_sink
        .node
        .announce_destination(&second_hash, Some(&propagation_announce()))
        .expect("announce the second propagation node");
    let _ = harness.client.receive(take_packets(announced.actions));
    assert!(harness
        .client
        .router
        .known_propagation_node(&second_hash)
        .is_some());
    assert!(harness.client.node.has_path(&second_hash));

    assert!(harness
        .client
        .node
        .remove_path(harness.server_hash.as_bytes()));
    for _ in 0..3 {
        let ticked = harness
            .client
            .router
            .tick(&mut harness.client.node)
            .expect("tick without a route to the named node");
        let sent = harness.client.absorb_router(ticked);
        pump_upload(&mut harness.client, &mut second_sink, sent, Vec::new());
        assert_eq!(
            harness.client.router.outbound_propagation_node(),
            Some(harness.server_hash),
            "the named node stays the node"
        );
    }
    assert!(
        second_sink.uploads.is_empty(),
        "nothing may reach a node nobody named"
    );
    assert!(
        harness.client.router.outbound().contains_key(&message_id),
        "the message waits for the named node"
    );
}

/// 735: a mailbox round whose link dies ends as `LinkFailed`, even when the
/// client knows a second node it could move to.
///
/// A failed handshake expires the node's path and reports `LinkClosed` in one
/// driver tick, and the driver runs the router's `tick` before it delivers
/// that event. The tick saw no route, moved to the alternative and replaced
/// the client state, so the `LinkClosed` that followed named a node no longer
/// selected and the round ended without a word. The order is replayed here:
/// path gone, `tick`, then the close.
#[test]
fn a_dead_sync_link_ends_the_round_before_any_switch_to_a_second_node() {
    let MailboxPair {
        mut client,
        mut server,
        ..
    } = mailbox_pair();
    let announce = server
        .node
        .announce_destination(
            &server.propagation_destination,
            Some(&propagation_announce()),
        )
        .expect("announce propagation node");
    let _ = client.receive(server.absorb_core(announce));
    let (mut second_sink, second_hash) = upload_sink(70);
    let announced = second_sink
        .node
        .announce_destination(&second_hash, Some(&propagation_announce()))
        .expect("announce the second propagation node");
    let _ = client.receive(take_packets(announced.actions));
    assert!(client.router.known_propagation_node(&second_hash).is_some());
    assert!(client.node.has_path(&second_hash));

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(server.propagation_destination))
        .expect("select the first node");
    let _ = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("request mailbox");
    let link_request = client.absorb_router(requested);
    assert_eq!(link_request.len(), 1, "the round opens with a link request");
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::LinkEstablishing)
    );
    let link_id = client
        .node
        .links()
        .find(|(_, link)| *link.destination_hash() == server.propagation_destination)
        .map(|(id, _)| *id)
        .expect("the round's link is pending");

    // The handshake timeout's path expiry, then the tick the driver runs
    // before the close is delivered.
    assert!(client
        .node
        .remove_path(server.propagation_destination.as_bytes()));
    let ticked = client.router.tick(&mut client.node).expect("tick");
    let _ = client.absorb_router(ticked);
    assert_eq!(
        client.router.outbound_propagation_node(),
        Some(server.propagation_destination),
        "a running round keeps its node"
    );

    client.events.clear();
    let closed = client
        .router
        .handle_event(
            &mut client.node,
            &NodeEvent::LinkClosed {
                link_id,
                reason: leviculum_core::LinkCloseReason::Timeout,
                is_initiator: true,
                destination_hash: server.propagation_destination,
            },
        )
        .expect("router handles the close");
    let _ = client.absorb_router(closed);
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::LinkFailed)
    );
    assert!(
        client.events.iter().any(|event| matches!(
            event,
            RouterEvent::PropagationSyncState(PropagationSyncStatus {
                state: PropagationClientState::LinkFailed,
                ..
            })
        )),
        "the failure is reported: {:?}",
        client.events
    );
}

/// Order 2002: the nodes a request storm runs over — every known
/// propagation node is a real node answering path requests for itself,
/// the way lnsd answers a shared-instance client from its cache.
struct PnFleet {
    nodes: Vec<(TestNode, Rc<Cell<u64>>)>,
    by_hash: alloc::collections::BTreeMap<[u8; 16], usize>,
    hashes: Vec<DestinationHash>,
}

fn pn_fleet(count: usize) -> PnFleet {
    let mut nodes = Vec::new();
    let mut by_hash = alloc::collections::BTreeMap::new();
    let mut hashes = Vec::new();
    for index in 0..count {
        // Distinct deterministic identities beyond the u8 seed space of
        // `identity`.
        let mut private = [0u8; 64];
        let seed = (index as u32)
            .wrapping_mul(2_654_435_761)
            .wrapping_add(0x9e37);
        for (offset, byte) in private.iter_mut().enumerate() {
            *byte = (seed >> ((offset % 4) * 8)) as u8 ^ (offset as u8).wrapping_mul(31);
        }
        let pn_identity = Identity::from_private_key_bytes(&private).expect("fleet identity");
        let (mut node, clock) = node_and_clock();
        let mut destination = Destination::new(
            Some(pn_identity),
            Direction::In,
            DestinationType::Single,
            APP_NAME,
            &[PROPAGATION_ASPECT],
        )
        .expect("fleet propagation destination");
        destination.set_accepts_links(true);
        let hash = *destination.hash();
        node.register_destination(destination);
        by_hash.insert(hash.into_bytes(), index);
        hashes.push(hash);
        nodes.push((node, clock));
    }
    PnFleet {
        nodes,
        by_hash,
        hashes,
    }
}

/// Order 2002: a mailbox client whose tables hold the given ceilings,
/// otherwise the desktop profile (order 2034: the idle-quiet test caps the
/// identity table too, so known nodes really lose their identities while
/// the client is idle).
fn capped_mailbox_client_with(
    caps: leviculum_core::memory_storage::TableCaps,
) -> (ClientHarness, Rc<Cell<u64>>) {
    let client_identity = identity(1);
    let client_identity_hash = *client_identity.hash();
    let delivery =
        LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("delivery");
    let propagation = PropagationTransport::destination(identity_copy(&client_identity))
        .expect("propagation client");
    let clock = Rc::new(Cell::new(1_000));
    let mut client_node = NodeCoreBuilder::new().build(
        OsRng,
        TestClock(Rc::clone(&clock)),
        MemoryStorage::with_caps(caps),
    );
    let lxmf = LxmfNode::register(&mut client_node, delivery, LxmfNodeConfig::default())
        .expect("register delivery");
    let propagation = PropagationTransport::register(&mut client_node, propagation)
        .expect("register propagation client");
    let mut router = LxmfRouter::new(lxmf, client_identity_hash, RouterConfig::default());
    router
        .enable_propagation_client(propagation, PropagationClientConfig::default())
        .expect("matching propagation identity");
    (
        ClientHarness {
            node: client_node,
            router,
            events: Vec::new(),
        },
        clock,
    )
}

/// Order 2002, the measured miauhaus mechanism on the bench: an idle
/// mailbox client knows `pn_count` propagation nodes but holds only
/// `path_cap` path slots. Under the proactive orphan refresh (removed by
/// order 2034) every announce answering a path request evicted another
/// node's path or identity, and the refresh asked for the evicted node
/// again — a ring that never ended. Returns the path requests the client
/// put on the wire per one-second tick.
fn idle_client_path_requests_with_caps(
    pn_count: usize,
    caps: leviculum_core::memory_storage::TableCaps,
    rounds: usize,
) -> Vec<usize> {
    let mut fleet = pn_fleet(pn_count);
    let (mut client, client_clock) = capped_mailbox_client_with(caps);
    // The well-known plain destination every path request is addressed to
    // (`Transport::compute_path_request_hash`).
    let path_request_hash = leviculum_core::crypto::truncated_hash(
        &Destination::compute_name_hash("rnstransport", &["path", "request"]),
    );

    // The client hears every node's announce once, as a shared-instance
    // client does when its daemon relays the network's announces.
    for index in 0..pn_count {
        let announce = fleet.nodes[index]
            .0
            .announce_destination(&fleet.hashes[index], Some(&propagation_announce()))
            .expect("fleet announce");
        let _ = client.receive(take_packets(announce.actions));
    }
    let known = fleet
        .hashes
        .iter()
        .filter(|hash| client.router.known_propagation_node(hash).is_some())
        .count();
    assert_eq!(known, pn_count, "precondition: every node is known");

    let mut per_tick = Vec::new();
    for _ in 0..rounds {
        client_clock.set(client_clock.get() + 1_000);
        for (_, clock) in &fleet.nodes {
            clock.set(clock.get() + 1_000);
        }

        // The idle client's event loop: core maintenance (which runs the
        // announce-cache sweep) and the router tick.
        let mut outbound = Vec::new();
        let timeout = client.node.handle_timeout();
        outbound.extend(client.absorb_core(timeout));
        let ticked = client.router.tick(&mut client.node).expect("router tick");
        outbound.extend(client.absorb_router(ticked));

        let mut tick_requests = 0usize;
        let mut to_client = Vec::new();
        for packet in outbound {
            let Ok(parsed) = leviculum_core::packet::Packet::unpack(&packet) else {
                continue;
            };
            if parsed.destination_hash != path_request_hash {
                continue;
            }
            tick_requests += 1;
            let payload = parsed.data.as_slice();
            if payload.len() < 16 {
                continue;
            }
            let mut asked = [0u8; 16];
            asked.copy_from_slice(&payload[..16]);
            if let Some(&index) = fleet.by_hash.get(&asked) {
                let out = fleet.nodes[index].0.handle_packet(InterfaceId(0), &packet);
                to_client.extend(take_packets(out.actions));
            }
        }
        // A node answers a path request for itself with a deferred
        // announce, so every node's timers run.
        for (node, _) in &mut fleet.nodes {
            to_client.extend(take_packets(node.handle_timeout().actions));
        }
        let _ = client.receive(to_client);
        per_tick.push(tick_requests);
    }
    per_tick
}

/// Order 2002: the miauhaus shape — more known propagation nodes than the
/// local-client profile's 1,024 path slots. The absolute numbers for the
/// report come from this run's failure message (before) and from the
/// steady-state assertion (after).
#[test]
fn a_mailbox_knowing_more_nodes_than_the_local_client_path_cap_goes_quiet() {
    use leviculum_core::memory_storage::TableCaps;
    const PN_COUNT: usize = 2_000;
    const ROUNDS: usize = 6;
    let per_tick = idle_client_path_requests_with_caps(
        PN_COUNT,
        TableCaps {
            path_cap: TableCaps::local_client().path_cap,
            ..TableCaps::desktop()
        },
        ROUNDS,
    );
    let total: usize = per_tick.iter().sum();
    let bound = PN_COUNT; // one automated request per destination inside 20 s
    assert!(
        total <= bound,
        "an idle mailbox with {PN_COUNT} known nodes asked {total} times in \
         {ROUNDS} s (allowed inside one 20 s cadence window: {bound}); per \
         tick: {per_tick:?}"
    );
    assert_eq!(
        per_tick.last().copied(),
        Some(0),
        "an idle mailbox goes quiet: every identity is known, so no tick \
         asks for anything; per tick: {per_tick:?}"
    );
}

/// The well-known plain destination every path request is addressed to
/// (`Transport::compute_path_request_hash`).
fn path_request_hash() -> [u8; 16] {
    leviculum_core::crypto::truncated_hash(&Destination::compute_name_hash(
        "rnstransport",
        &["path", "request"],
    ))
}

fn count_path_requests(packets: &[Vec<u8>], hash: &[u8; 16]) -> usize {
    packets
        .iter()
        .filter(|packet| {
            leviculum_core::packet::Packet::unpack(packet)
                .is_ok_and(|parsed| &parsed.destination_hash == hash)
        })
        .count()
}

/// Order 2034 (the reviewer's design, round five of #232): the proactive
/// orphan refresh is gone. A client whose path and identity tables hold
/// fewer slots than the propagation nodes it knows (cap 8, 20 nodes) is
/// COMPLETELY quiet while idle — zero path requests over the equivalent of
/// an hour of ticks. A known node whose path, cached announce or identity
/// was evicted stays known-but-unreachable and costs the network nothing;
/// its next announce makes it reachable again, which is how every other
/// destination is learned. Under the refresh design this setup was a ring:
/// the announce answering an orphan's request evicted another node's
/// identity, whose refresh request recovered an announce that evicted the
/// next.
#[test]
fn order2034_an_idle_capped_client_sends_no_path_requests() {
    use leviculum_core::memory_storage::TableCaps;
    const PN_COUNT: usize = 20;
    const CAP: usize = 8;
    const ROUNDS: usize = 3_600;
    let per_tick = idle_client_path_requests_with_caps(
        PN_COUNT,
        TableCaps {
            path_cap: CAP,
            identity_cap: CAP,
            ..TableCaps::desktop()
        },
        ROUNDS,
    );
    let total: usize = per_tick.iter().sum();
    let nonzero: Vec<(usize, usize)> = per_tick
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, count)| *count != 0)
        .take(16)
        .collect();
    assert_eq!(
        total, 0,
        "an idle client asked the network {total} times in {ROUNDS} s for \
         {PN_COUNT} known nodes at table cap {CAP}; first asking ticks: \
         {nonzero:?}"
    );
}

/// Order 2034: the one situation that sends a path request — the client is
/// about to USE the selected node (the sync opens) and has no path. Exactly
/// one request goes out, and the sync proceeds as soon as the path arrives.
#[test]
fn order2034_a_sync_to_a_pathless_selected_node_asks_once_then_proceeds() {
    let MailboxPair {
        mut client,
        mut server,
        client_clock,
        server_clock,
        ..
    } = mailbox_pair();
    let request_hash = path_request_hash();
    // The node has announced before, so it can answer a path request for
    // itself, but the client has never heard that announce.
    let _ = server
        .node
        .announce_destination(
            &server.propagation_destination,
            Some(&propagation_announce()),
        )
        .expect("announce propagation node");
    assert!(!client.node.has_path(&server.propagation_destination));

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(server.propagation_destination))
        .expect("select propagation node");
    let mut sent = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("request mailbox");
    sent.extend(client.absorb_router(requested));
    let mut requests = count_path_requests(&sent, &request_hash);
    assert_eq!(requests, 1, "the sync opens with exactly one path request");
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::PathRequested)
    );

    // Deliver the request and run both event loops until the deferred
    // announce answers it, counting every further path request on the air.
    let mut to_server = core::mem::take(&mut sent);
    let start = client_clock.get();
    while !client.node.has_path(&server.propagation_destination) {
        assert!(
            client_clock.get() < start + PROPAGATION_PATH_TIMEOUT_MS,
            "the path answer never arrived"
        );
        client_clock.set(client_clock.get() + 250);
        server_clock.set(server_clock.get() + 250);
        let ticked = client.router.tick(&mut client.node).expect("router tick");
        let from_tick = client.absorb_router(ticked);
        requests += count_path_requests(&from_tick, &request_hash);
        to_server.extend(from_tick);
        let mut to_client = server.receive(core::mem::take(&mut to_server));
        to_client.extend(take_packets(server.node.handle_timeout().actions));
        to_server.extend(client.receive(to_client));
    }
    assert_eq!(
        requests, 1,
        "one request was enough; the wait sent no second one"
    );

    // The path arrived: the next tick enters the link phase and the round
    // runs to completion against the mailbox.
    let ticked = client.router.tick(&mut client.node).expect("router tick");
    to_server.extend(client.absorb_router(ticked));
    pump(&mut client, &mut server, to_server, Vec::new());
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::Complete)
    );
    assert_eq!(server.list_requests, 1);
}

/// Order 2034: a known propagation node whose identity was evicted is never
/// forgotten for that reason and never asked for while idle. Its next
/// announce recreates the identity, and the node is used again: selected,
/// linked, and synced to `Complete` (audit 2086).
#[test]
fn order2034_an_evicted_node_stays_known_and_returns_with_its_announce() {
    let MailboxPair {
        mut client,
        mut server,
        client_identity_hash,
        client_clock,
        ..
    } = mailbox_pair();
    let server_hash = server.propagation_destination;

    // The known node with no stored identity: the state an eviction leaves.
    assert!(client
        .router
        .restore_known_propagation_node(KnownPropagationNode {
            destination: server_hash,
            announce: PropagationNodeAnnounce::decode(&propagation_announce())
                .expect("propagation metadata"),
        }));
    assert!(client
        .node
        .storage()
        .get_identity(server_hash.as_bytes())
        .is_none());

    // Idle ticks, including one past the 20 s request throttle: the node
    // stays known and nothing is asked for it.
    for step in [1_000u64, 20_001, 60_000] {
        client_clock.set(client_clock.get() + step);
        let ticked = client.router.tick(&mut client.node).expect("idle tick");
        assert!(
            ticked.core.actions.is_empty(),
            "an idle client asks the network for nothing"
        );
        assert!(
            client.router.known_propagation_node(&server_hash).is_some(),
            "a node is never forgotten because something about it was evicted"
        );
    }

    // Its next announce arrives: the identity is back and the node is used.
    let announced = server
        .node
        .announce_destination(&server_hash, Some(&propagation_announce()))
        .expect("fresh propagation announce");
    pump(
        &mut client,
        &mut server,
        Vec::new(),
        take_packets(announced.actions),
    );
    assert!(client.router.known_propagation_node(&server_hash).is_some());
    assert!(client
        .node
        .storage()
        .get_identity(server_hash.as_bytes())
        .is_some());
    let selected = client
        .router
        .select_outbound_propagation_node(&mut client.node, Some(server_hash))
        .expect("the returned node is selectable");
    let to_server = client.absorb_router(selected);
    pump(&mut client, &mut server, to_server, Vec::new());
    assert_eq!(client.router.outbound_propagation_node(), Some(server_hash));

    // A sync round with the returned node: a link, the list, the download,
    // to `Complete`.
    drain(&mut client, &mut server);
    assert_eq!(server.identified, Some(client_identity_hash));
    assert_eq!(server.list_requests, 1);
    assert_eq!(server.download_requests, 1);
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::Complete)
    );
}

/// The table a signed announce from any fresh identity writes to must have
/// a ceiling. `restore_known_node` and `remember_announce` share the map;
/// the restore call is used here because 100,000 signed announces are slow.
#[test]
fn audit2034_the_known_node_table_has_a_bound() {
    use leviculum_core::memory_storage::TableCaps;
    const ENTRIES: u32 = 100_000;

    let (mut client, _clock) = capped_mailbox_client_with(TableCaps::local_client());
    let announce = PropagationNodeAnnounce::decode(&propagation_announce()).expect("metadata");
    for index in 0..ENTRIES {
        let mut hash = [0u8; 16];
        hash[..4].copy_from_slice(&index.to_be_bytes());
        assert!(client
            .router
            .restore_known_propagation_node(KnownPropagationNode {
                destination: DestinationHash::new(hash),
                announce: announce.clone(),
            }));
    }
    let known = client.router.known_propagation_nodes().count();
    assert!(
        known < ENTRIES as usize,
        "the known-node table grew to {known} entries without a bound"
    );
}

/// Order 2042: the node the router has selected survives a flood of new
/// nodes into the capped known table, so the selection made through the
/// router reaches the transport's protection.
#[test]
fn the_selected_propagation_node_survives_a_flood_of_new_nodes() {
    use crate::propagation_client::MAX_KNOWN_PROPAGATION_NODES;
    use leviculum_core::memory_storage::TableCaps;

    let (mut client, _clock) = capped_mailbox_client_with(TableCaps::local_client());
    let announce = PropagationNodeAnnounce::decode(&propagation_announce()).expect("metadata");
    let selected = DestinationHash::new([0xee; 16]);
    assert!(client
        .router
        .restore_known_propagation_node(KnownPropagationNode {
            destination: selected,
            announce: announce.clone(),
        }));
    let output = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(selected))
        .expect("select node");
    let _ = client.absorb_router(output);
    for index in 0..(2 * MAX_KNOWN_PROPAGATION_NODES as u32) {
        let mut hash = [0u8; 16];
        hash[..4].copy_from_slice(&index.to_be_bytes());
        assert!(client
            .router
            .restore_known_propagation_node(KnownPropagationNode {
                destination: DestinationHash::new(hash),
                announce: announce.clone(),
            }));
    }
    assert_eq!(
        client.router.known_propagation_nodes().count(),
        MAX_KNOWN_PROPAGATION_NODES
    );
    assert!(
        client.router.known_propagation_node(&selected).is_some(),
        "the selected node was evicted by the flood"
    );
}

/// A real identity eviction leaves the node known with its path intact. A
/// sync must ask for the node once and must not stay in LinkEstablishing.
#[test]
fn audit2034_a_sync_to_a_known_node_with_a_path_but_no_identity_asks_once() {
    use leviculum_core::memory_storage::TableCaps;

    fn requests_for(packets: &[Vec<u8>], target: &[u8; 16]) -> usize {
        let hash = path_request_hash();
        packets
            .iter()
            .filter(|packet| {
                leviculum_core::packet::Packet::unpack(packet).is_ok_and(|parsed| {
                    parsed.destination_hash == hash
                        && parsed.data.as_slice().get(..16) == Some(&target[..])
                })
            })
            .count()
    }

    let mut fleet = pn_fleet(4);
    let (mut client, _clock) = capped_mailbox_client_with(TableCaps {
        identity_cap: 2,
        ..TableCaps::desktop()
    });
    for index in 0..4 {
        let announce = fleet.nodes[index]
            .0
            .announce_destination(&fleet.hashes[index], Some(&propagation_announce()))
            .expect("fleet announce");
        let _ = client.receive(take_packets(announce.actions));
    }
    let target = fleet.hashes[0];
    assert!(client.router.known_propagation_node(&target).is_some());
    assert!(client.node.has_path(&target), "precondition: path kept");
    assert!(
        client
            .node
            .storage()
            .get_identity(target.as_bytes())
            .is_none(),
        "precondition: identity evicted"
    );

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(target))
        .expect("select");
    let _ = client.absorb_router(selected);
    let sent = match client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
    {
        Ok(output) => client.absorb_router(output),
        Err(error) => panic!("the sync failed on an evicted identity: {error:?}"),
    };
    assert_eq!(requests_for(&sent, target.as_bytes()), 1);
    assert_ne!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::LinkEstablishing),
        "no link can be establishing without the node's identity"
    );
}

/// The upload path into the same state: the tick must succeed and ask for
/// the node instead of spending the message's attempts on a refused connect.
#[test]
fn audit2034_an_upload_to_a_known_node_with_a_path_but_no_identity_asks_once() {
    use leviculum_core::memory_storage::TableCaps;

    fn requests_for(packets: &[Vec<u8>], target: &[u8; 16]) -> usize {
        let hash = path_request_hash();
        packets
            .iter()
            .filter(|packet| {
                leviculum_core::packet::Packet::unpack(packet).is_ok_and(|parsed| {
                    parsed.destination_hash == hash
                        && parsed.data.as_slice().get(..16) == Some(&target[..])
                })
            })
            .count()
    }

    let mut fleet = pn_fleet(4);
    let (mut client, _clock) = capped_mailbox_client_with(TableCaps {
        identity_cap: 2,
        ..TableCaps::desktop()
    });
    for index in 0..4 {
        let announce = fleet.nodes[index]
            .0
            .announce_destination(&fleet.hashes[index], Some(&propagation_announce()))
            .expect("fleet announce");
        let _ = client.receive(take_packets(announce.actions));
    }
    let target = fleet.hashes[0];
    assert!(client.router.known_propagation_node(&target).is_some());
    assert!(client.node.has_path(&target), "precondition: path kept");
    assert!(
        client
            .node
            .storage()
            .get_identity(target.as_bytes())
            .is_none(),
        "precondition: identity evicted"
    );

    let client_identity = identity(1);
    let source = LxmfNode::delivery_destination(identity_copy(&client_identity)).expect("source");
    let source_hash = *source.hash();
    let recipient_identity = identity(4);
    let recipient =
        LxmfNode::delivery_destination(identity_copy(&recipient_identity)).expect("recipient");
    let recipient_hash = *recipient.hash();
    client
        .node
        .remember_identity(recipient_hash, public_identity(&recipient_identity));

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(target))
        .expect("select");
    let _ = client.absorb_router(selected);
    let message = Message::create(
        recipient_hash.into_bytes(),
        source_hash.into_bytes(),
        &client_identity,
        NOW_UNIX,
        Vec::new(),
        b"upload after identity eviction".to_vec(),
        Vec::new(),
        DeliveryMethod::Propagated,
    )
    .expect("signed LXMF message");
    let message_id = message.message_id;
    let queued = client.router.enqueue(&client.node, message).expect("queue");
    let _ = client.absorb_router(queued);

    let prepared = client.router.tick(&mut client.node).expect("prepare");
    let mut sent = client.absorb_router(prepared);
    if client.events.iter().any(|event| {
        matches!(
            event,
            RouterEvent::PropagationStampPending(request) if request.message_id == message_id
        )
    }) {
        let stamped = client
            .router
            .set_outbound_propagation_stamp(&message_id, [0x5a; 32], client.node.now_ms())
            .expect("attach stamp");
        sent.extend(client.absorb_router(stamped));
        match client.router.tick(&mut client.node) {
            Ok(output) => sent.extend(client.absorb_router(output)),
            Err(error) => panic!("the tick failed on an evicted identity: {error:?}"),
        }
    }
    assert_eq!(requests_for(&sent, target.as_bytes()), 1);
}

/// Order 2079: a known node whose identity was evicted while its path stayed
/// is waited for like a node without a path, and when that wait ends without
/// an identity the sync is over: it no longer holds the router on that node,
/// and the next tick moves a node this router chose itself to a reachable one.
#[test]
fn a_wait_for_an_evicted_identity_ends_and_frees_the_switch() {
    use leviculum_core::memory_storage::TableCaps;

    let mut fleet = pn_fleet(4);
    let (mut client, clock) = capped_mailbox_client_with(TableCaps {
        identity_cap: 2,
        ..TableCaps::desktop()
    });
    // Order 2081: the alternative with the lowest hash, which wins every tie
    // on hops and costs, is heard second, so the flood evicts its identity
    // as well as the target's (cap 2, drop-oldest).
    let mut order: Vec<usize> = (1..4).collect();
    order.sort_by_key(|index| fleet.hashes[*index]);
    order.insert(0, 0);
    for index in order {
        let announce = fleet.nodes[index]
            .0
            .announce_destination(&fleet.hashes[index], Some(&propagation_announce()))
            .expect("fleet announce");
        let _ = client.receive(take_packets(announce.actions));
    }
    let target = fleet.hashes[0];
    assert!(client.node.has_path(&target), "precondition: path kept");
    assert!(
        client
            .node
            .storage()
            .get_identity(target.as_bytes())
            .is_none(),
        "precondition: identity evicted"
    );

    // Chosen by the router, not named by a caller: only such a node may be
    // swapped for a reachable one.
    let selected = client
        .router
        .select_outbound(&mut client.node, Some(target), false)
        .expect("select");
    let _ = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("the sync starts");
    let _ = client.absorb_router(requested);
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::PathRequested)
    );

    // While the wait runs, the sync keeps its node.
    let start = clock.get();
    clock.set(start + PROPAGATION_PATH_TIMEOUT_MS - 1);
    let ticked = client
        .router
        .tick(&mut client.node)
        .expect("tick in the wait");
    let _ = client.absorb_router(ticked);
    assert_eq!(client.router.outbound_propagation_node(), Some(target));
    assert!(super::sync_is_active(
        client.router.propagation_client_state().expect("client")
    ));

    // No answer arrives: the wait ends as it ends without a path.
    clock.set(start + PROPAGATION_PATH_TIMEOUT_MS);
    let ticked = client
        .router
        .tick(&mut client.node)
        .expect("tick at the deadline");
    let _ = client.absorb_router(ticked);
    let state = client.router.propagation_client_state().expect("client");
    assert!(!super::sync_is_active(state), "still active in {state:?}");
    let now = client.router.outbound_propagation_node();
    assert!(
        now.is_some_and(|destination| destination != target && client.node.has_path(&destination)),
        "the router stayed on the node it could not reach: {now:?}"
    );
    // Order 2081: the switch lands on a node it can link to, not on another
    // node whose identity the same flood evicted.
    assert!(
        now.is_some_and(|destination| client
            .node
            .storage()
            .get_identity(destination.as_bytes())
            .is_some()),
        "the switch chose a node without an identity: {now:?}"
    );
}

/// Audit 2042: the second writer of the selection (the failover in
/// `tick_outbound`) must protect its node as the first one does. A stranger
/// flooding the table after the switch must not evict the failover's node.
#[test]
fn audit2042_a_node_chosen_by_failover_survives_a_known_node_flood() {
    use crate::propagation_client::MAX_KNOWN_PROPAGATION_NODES;

    let mut harness = deferred_upload_harness(91, 92, 93);
    let chosen = harness
        .client
        .router
        .select_outbound_propagation_node(&mut harness.client.node, None)
        .expect("the router chooses the only node it knows");
    let _ = harness.client.absorb_router(chosen);
    assert_eq!(
        harness.client.router.outbound_propagation_node(),
        Some(harness.server_hash)
    );

    let (mut second_sink, second_hash) = upload_sink(94);
    let announced = second_sink
        .node
        .announce_destination(&second_hash, Some(&propagation_announce()))
        .expect("announce the second propagation node");
    let _ = harness.client.receive(take_packets(announced.actions));
    assert!(harness
        .client
        .router
        .known_propagation_node(&second_hash)
        .is_some());

    assert!(harness
        .client
        .node
        .remove_path(harness.server_hash.as_bytes()));
    let switching = harness
        .client
        .router
        .tick(&mut harness.client.node)
        .expect("switching tick");
    let _ = harness.client.absorb_router(switching);
    assert_eq!(
        harness.client.router.outbound_propagation_node(),
        Some(second_hash),
        "precondition: the failover moved the selection"
    );

    let announce = PropagationNodeAnnounce::decode(&propagation_announce()).expect("metadata");
    for index in 0..(2 * MAX_KNOWN_PROPAGATION_NODES as u32) {
        let mut hash = [0u8; 16];
        hash[..4].copy_from_slice(&index.to_be_bytes());
        hash[15] = 0x5a;
        let _ = harness
            .client
            .router
            .restore_known_propagation_node(KnownPropagationNode {
                destination: DestinationHash::new(hash),
                announce: announce.clone(),
            });
    }
    assert!(
        harness.client.router.known_propagation_nodes().count() <= MAX_KNOWN_PROPAGATION_NODES,
        "the ceiling holds"
    );
    assert!(
        harness
            .client
            .router
            .known_propagation_node(&second_hash)
            .is_some(),
        "the node chosen by failover was evicted by a stranger's flood"
    );
}

/// Audit 2042: a transport handed back by `disable_propagation_client` and
/// enabled again must not keep protecting a selection no runtime holds.
#[test]
fn audit2042_a_reenabled_client_does_not_protect_the_old_selection() {
    use crate::propagation_client::MAX_KNOWN_PROPAGATION_NODES;
    use leviculum_core::memory_storage::TableCaps;

    let (mut client, _clock) = capped_mailbox_client_with(TableCaps::local_client());
    let announce = PropagationNodeAnnounce::decode(&propagation_announce()).expect("metadata");
    let old = DestinationHash::new([0xee; 16]);
    assert!(client
        .router
        .restore_known_propagation_node(KnownPropagationNode {
            destination: old,
            announce: announce.clone(),
        }));
    let output = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(old))
        .expect("select node");
    let _ = client.absorb_router(output);

    let (transport, closed) = client
        .router
        .disable_propagation_client(&mut client.node)
        .expect("the transport comes back");
    let _ = client.absorb_router(closed);
    client
        .router
        .enable_propagation_client(transport, PropagationClientConfig::default())
        .expect("matching identity");
    assert_eq!(client.router.outbound_propagation_node(), None);

    for index in 0..(2 * MAX_KNOWN_PROPAGATION_NODES as u32) {
        let mut hash = [0u8; 16];
        hash[..4].copy_from_slice(&index.to_be_bytes());
        assert!(client
            .router
            .restore_known_propagation_node(KnownPropagationNode {
                destination: DestinationHash::new(hash),
                announce: announce.clone(),
            }));
    }
    assert_eq!(
        client.router.known_propagation_nodes().count(),
        MAX_KNOWN_PROPAGATION_NODES
    );
    assert!(
        client.router.known_propagation_node(&old).is_none(),
        "a selection the new runtime does not hold still protected its node"
    );
}

/// Audit 2079: the answer a transport node gives from its cache is the
/// node's original emission. `ensure_link` keeps the path (order 2081), so
/// the core refuses that copy as a replay of the installed route, and it
/// still gives back the identity, as every validated announce does (order
/// 2087), and the sync builds its link.
/// Helpers: `pn_fleet`, `capped_mailbox_client_with`, `take_packets`,
/// `propagation_announce` (this file).
#[test]
fn audit2079_the_cached_answer_restores_the_identity_and_the_sync_links() {
    use leviculum_core::memory_storage::TableCaps;

    let mut fleet = pn_fleet(4);
    let (mut client, _clock) = capped_mailbox_client_with(TableCaps {
        identity_cap: 2,
        ..TableCaps::desktop()
    });
    let mut captured: Vec<Vec<u8>> = Vec::new();
    for index in 0..4 {
        let announce = fleet.nodes[index]
            .0
            .announce_destination(&fleet.hashes[index], Some(&propagation_announce()))
            .expect("fleet announce");
        let packets = take_packets(announce.actions);
        if index == 0 {
            captured = packets.clone();
        }
        let _ = client.receive(packets);
    }
    let target = fleet.hashes[0];
    assert!(!captured.is_empty(), "precondition: announce captured");
    assert!(client.node.has_path(&target), "precondition: path kept");
    assert!(
        client
            .node
            .storage()
            .get_identity(target.as_bytes())
            .is_none(),
        "precondition: identity evicted"
    );

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(target))
        .expect("select");
    let _ = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("the sync starts");
    let _ = client.absorb_router(requested);
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::PathRequested)
    );

    // The cached answer: the same emission, byte for byte.
    let _ = client.receive(captured);
    assert!(
        client
            .node
            .storage()
            .get_identity(target.as_bytes())
            .is_some(),
        "the cached answer did not restore the identity"
    );
    assert!(
        client.node.has_path(&target),
        "the cached answer did not restore the path"
    );

    let ticked = client.router.tick(&mut client.node).expect("tick");
    let _ = client.absorb_router(ticked);
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::LinkEstablishing),
        "the sync did not move on to its link after the identity came back"
    );
}

/// Audit 2079, the negative case: while the client waits for a node whose
/// identity is gone, an announce for that hash with a broken signature must
/// not bind a key or move the path. Positive control: the genuine announce
/// afterwards gives back the key. Order 2087: the path-kept state, where a
/// valid copy is refused as a route but gives back its key, is the one this
/// attacks; the pathless wait is its sibling below.
/// Helpers: `pn_fleet`, `capped_mailbox_client_with`, `take_packets`,
/// `propagation_announce` (this file).
#[test]
fn audit2079_a_forged_announce_in_the_wait_is_refused_and_the_genuine_one_taken() {
    forged_announce_in_the_wait(false);
}

/// Order 2081's variant of the above: the path expired during the wait, so
/// path and identity are both gone.
#[test]
fn audit2079_a_forged_announce_in_a_pathless_wait_is_refused_and_the_genuine_one_taken() {
    forged_announce_in_the_wait(true);
}

fn forged_announce_in_the_wait(path_gone: bool) {
    use leviculum_core::memory_storage::TableCaps;

    let mut fleet = pn_fleet(4);
    let (mut client, _clock) = capped_mailbox_client_with(TableCaps {
        identity_cap: 2,
        ..TableCaps::desktop()
    });
    let mut captured: Vec<Vec<u8>> = Vec::new();
    for index in 0..4 {
        let announce = fleet.nodes[index]
            .0
            .announce_destination(&fleet.hashes[index], Some(&propagation_announce()))
            .expect("fleet announce");
        let packets = take_packets(announce.actions);
        if index == 0 {
            captured = packets.clone();
        }
        let _ = client.receive(packets);
    }
    let target = fleet.hashes[0];
    assert!(client.node.has_path(&target), "precondition: path kept");
    assert!(
        client
            .node
            .storage()
            .get_identity(target.as_bytes())
            .is_none(),
        "precondition: identity evicted"
    );

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(target))
        .expect("select");
    let _ = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("the sync starts");
    let _ = client.absorb_router(requested);
    if path_gone {
        client.node.remove_path(target.as_bytes());
        assert!(
            !client.node.has_path(&target),
            "precondition: the wait runs without a path"
        );
    }
    let path_before = client.node.get_path_clone(target.as_bytes());

    // Forged: the last byte lies in the signed app data, so the signature
    // no longer verifies.
    let forged: Vec<Vec<u8>> = captured
        .iter()
        .map(|packet| {
            let mut bytes = packet.clone();
            if let Some(last) = bytes.last_mut() {
                *last ^= 0x01;
            }
            bytes
        })
        .collect();
    for packet in &forged {
        let core = client.node.handle_packet(InterfaceId(0), packet);
        for event in core.events {
            let _ = client
                .router
                .handle_event(&mut client.node, &event)
                .expect("a forged announce is no error for the router");
        }
    }
    assert!(
        client
            .node
            .storage()
            .get_identity(target.as_bytes())
            .is_none(),
        "a forged announce bound a key to the propagation node"
    );
    let path_after = client.node.get_path_clone(target.as_bytes());
    assert_eq!(
        path_after
            .as_ref()
            .map(|p| (p.hops, p.expires_ms, p.next_hop, p.random_blobs.clone())),
        path_before
            .as_ref()
            .map(|p| (p.hops, p.expires_ms, p.next_hop, p.random_blobs.clone())),
        "a forged announce moved the path"
    );
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::PathRequested)
    );

    // Positive control: the genuine emission gives back the key.
    let _ = client.receive(captured);
    assert!(
        client
            .node
            .storage()
            .get_identity(target.as_bytes())
            .is_some(),
        "the genuine announce was refused"
    );
}

/// Audit 2079, the event-path sibling: one batch restores the node's path
/// and identity and then evicts the identity again before the router sees
/// the events. The router's `PathFound` handling must be no error, and the
/// sync must still end at its deadline instead of sitting in
/// LinkEstablishing.
/// Helpers: `pn_fleet`, `capped_mailbox_client_with`, `take_packets`,
/// `propagation_announce` (this file); `super::sync_is_active`.
#[test]
fn audit2079_a_batch_that_evicts_the_identity_again_is_no_error_and_no_wedge() {
    use leviculum_core::memory_storage::TableCaps;

    let mut fleet = pn_fleet(6);
    let (mut client, clock) = capped_mailbox_client_with(TableCaps {
        identity_cap: 2,
        ..TableCaps::desktop()
    });
    let mut packets_of: Vec<Vec<Vec<u8>>> = Vec::new();
    for index in 0..6 {
        let announce = fleet.nodes[index]
            .0
            .announce_destination(&fleet.hashes[index], Some(&propagation_announce()))
            .expect("fleet announce");
        packets_of.push(take_packets(announce.actions));
    }
    for packets in packets_of.iter().take(4) {
        let _ = client.receive(packets.clone());
    }
    let target = fleet.hashes[0];
    assert!(
        client
            .node
            .storage()
            .get_identity(target.as_bytes())
            .is_none(),
        "precondition: identity evicted"
    );

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(target))
        .expect("select");
    let _ = client.absorb_router(selected);
    let start = clock.get();
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("the sync starts");
    let _ = client.absorb_router(requested);

    // One batch: the cached answer for the target, then two new nodes
    // whose identities push the target's out again (drop-oldest, cap 2).
    let mut batch = Vec::new();
    for packet in packets_of[0]
        .iter()
        .chain(packets_of[4].iter())
        .chain(packets_of[5].iter())
    {
        batch.extend(client.node.handle_packet(InterfaceId(0), packet).events);
    }
    assert!(client.node.has_path(&target), "precondition: path back");
    assert!(
        client
            .node
            .storage()
            .get_identity(target.as_bytes())
            .is_none(),
        "precondition: identity evicted again inside the batch"
    );
    let mut queue: VecDeque<NodeEvent> = batch.into();
    while let Some(event) = queue.pop_front() {
        match client.router.handle_event(&mut client.node, &event) {
            Ok(output) => {
                client.events.extend(output.events);
                queue.extend(output.core.events);
            }
            Err(error) => panic!("a missing identity became a router error: {error:?}"),
        }
    }

    clock.set(start + PROPAGATION_PATH_TIMEOUT_MS);
    let ticked = client
        .router
        .tick(&mut client.node)
        .expect("tick at the deadline");
    let _ = client.absorb_router(ticked);
    let state = client.router.propagation_client_state().expect("client");
    assert!(
        !super::sync_is_active(state)
            || client
                .node
                .storage()
                .get_identity(target.as_bytes())
                .is_some(),
        "the sync is wedged in {state:?} without the node's identity"
    );
}

/// Order 2081, the event-path sibling with the path kept by the sync: the
/// path expires during the wait, and one batch brings it back while a flood
/// evicts the identity again. A `PathFound` for the wanted node without its
/// identity is no router error, starts no link, and leaves the wait with its
/// deadline: the sync ends at `PROPAGATION_PATH_TIMEOUT_MS`.
#[test]
fn a_path_found_without_the_identity_keeps_the_wait_and_its_deadline() {
    use leviculum_core::memory_storage::TableCaps;

    let mut fleet = pn_fleet(6);
    let (mut client, clock) = capped_mailbox_client_with(TableCaps {
        identity_cap: 2,
        ..TableCaps::desktop()
    });
    let mut packets_of: Vec<Vec<Vec<u8>>> = Vec::new();
    for index in 0..6 {
        let announce = fleet.nodes[index]
            .0
            .announce_destination(&fleet.hashes[index], Some(&propagation_announce()))
            .expect("fleet announce");
        packets_of.push(take_packets(announce.actions));
    }
    for packets in packets_of.iter().take(4) {
        let _ = client.receive(packets.clone());
    }
    let target = fleet.hashes[0];

    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(target))
        .expect("select");
    let _ = client.absorb_router(selected);
    let start = clock.get();
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("the sync starts");
    let _ = client.absorb_router(requested);
    client.node.remove_path(target.as_bytes());

    let mut batch = Vec::new();
    for packet in packets_of[0]
        .iter()
        .chain(packets_of[4].iter())
        .chain(packets_of[5].iter())
    {
        batch.extend(client.node.handle_packet(InterfaceId(0), packet).events);
    }
    assert!(client.node.has_path(&target), "precondition: path back");
    assert!(
        client
            .node
            .storage()
            .get_identity(target.as_bytes())
            .is_none(),
        "precondition: identity evicted again inside the batch"
    );
    assert!(
        batch.iter().any(|event| matches!(
            event,
            NodeEvent::PathFound { destination_hash, .. } if *destination_hash == target
        )),
        "precondition: the batch reports the wanted node's path"
    );
    let mut queue: VecDeque<NodeEvent> = batch.into();
    while let Some(event) = queue.pop_front() {
        match client.router.handle_event(&mut client.node, &event) {
            Ok(output) => {
                client.events.extend(output.events);
                queue.extend(output.core.events);
            }
            Err(error) => panic!("a missing identity became a router error: {error:?}"),
        }
    }
    assert_eq!(
        client.router.propagation_client_state(),
        Some(PropagationClientState::PathRequested),
        "no link was started, so the sync must still wait"
    );

    clock.set(start + PROPAGATION_PATH_TIMEOUT_MS);
    let ticked = client
        .router
        .tick(&mut client.node)
        .expect("tick at the deadline");
    let _ = client.absorb_router(ticked);
    let state = client.router.propagation_client_state().expect("client");
    assert!(!super::sync_is_active(state), "still active in {state:?}");
}

/// Audit 2078 (second auditor): the failover in `tick_outbound` moves the
/// selection away from a node whose path is gone. Like the caller-driven
/// switch, it must drop the old node's link, or the link it once wanted
/// keeps that node out of the known table's eviction for good. Helpers:
/// `deferred_upload_harness`, `upload_sink`, `propagation_announce` (this
/// file).
#[test]
fn audit2078_the_failover_drops_the_old_nodes_link_protection() {
    use crate::propagation_client::MAX_KNOWN_PROPAGATION_NODES;

    let mut harness = deferred_upload_harness(95, 96, 97);
    let chosen = harness
        .client
        .router
        .select_outbound_propagation_node(&mut harness.client.node, None)
        .expect("the router chooses the only node it knows");
    let _ = harness.client.absorb_router(chosen);
    let old = harness.server_hash;
    assert_eq!(harness.client.router.outbound_propagation_node(), Some(old));

    let (mut second_sink, second_hash) = upload_sink(98);
    let announced = second_sink
        .node
        .announce_destination(&second_hash, Some(&propagation_announce()))
        .expect("announce the second propagation node");
    let _ = harness.client.receive(take_packets(announced.actions));

    // The runtime wants a link to its node; then the node's path goes.
    assert!(harness.client.node.remove_path(old.as_bytes()));
    let _ = harness
        .client
        .router
        .propagation
        .as_mut()
        .expect("client enabled")
        .transport
        .ensure_link(&mut harness.client.node, old)
        .expect("want a link");

    let switching = harness
        .client
        .router
        .tick(&mut harness.client.node)
        .expect("switching tick");
    let _ = harness.client.absorb_router(switching);
    assert_eq!(
        harness.client.router.outbound_propagation_node(),
        Some(second_hash),
        "precondition: the failover moved the selection"
    );

    let announce = PropagationNodeAnnounce::decode(&propagation_announce()).expect("metadata");
    for index in 0..(2 * MAX_KNOWN_PROPAGATION_NODES as u32) {
        let mut hash = [0u8; 16];
        hash[..4].copy_from_slice(&index.to_be_bytes());
        hash[15] = 0x78;
        let _ = harness
            .client
            .router
            .restore_known_propagation_node(KnownPropagationNode {
                destination: DestinationHash::new(hash),
                announce: announce.clone(),
            });
    }
    assert!(
        harness.client.router.known_propagation_nodes().count() <= MAX_KNOWN_PROPAGATION_NODES,
        "the ceiling holds"
    );
    assert!(
        harness
            .client
            .router
            .known_propagation_node(&second_hash)
            .is_some(),
        "the failover's node stays protected"
    );
    assert!(
        harness.client.router.known_propagation_node(&old).is_none(),
        "a link the old selection wanted still protects a node nobody selects"
    );
}

/// Path requests on the wire for `target` (the request's data opens with
/// the hash it asks for).
fn path_requests_for(packets: &[Vec<u8>], target: &DestinationHash) -> usize {
    let hash = path_request_hash();
    packets
        .iter()
        .filter(|packet| {
            leviculum_core::packet::Packet::unpack(packet).is_ok_and(|parsed| {
                parsed.destination_hash == hash
                    && parsed.data.as_slice().get(..16) == Some(&target.as_bytes()[..])
            })
        })
        .count()
}

/// Link requests on the wire for `target`.
fn link_requests_to(packets: &[Vec<u8>], target: &DestinationHash) -> usize {
    packets
        .iter()
        .filter(|packet| {
            leviculum_core::packet::Packet::unpack(packet).is_ok_and(|parsed| {
                parsed.flags.packet_type == leviculum_core::packet::PacketType::LinkRequest
                    && parsed.destination_hash == target.into_bytes()
            })
        })
        .count()
}

/// The fleet's announces heard by `client` in the given order.
fn hear(client: &mut ClientHarness, fleet: &mut PnFleet, order: &[usize]) {
    for &index in order {
        let announce = fleet.nodes[index]
            .0
            .announce_destination(&fleet.hashes[index], Some(&propagation_announce()))
            .expect("fleet announce");
        let _ = client.receive(take_packets(announce.actions));
    }
}

fn key_known(client: &ClientHarness, destination: &DestinationHash) -> bool {
    client
        .node
        .storage()
        .get_identity(destination.as_bytes())
        .is_some()
}

/// Order 2087, the preference for connectable nodes
/// (`propagation_runtime.rs`, the `!linkable` ranking key of the switch in
/// `tick_outbound`): a router-chosen node without a path is left for the
/// alternative a link can be built to, even when the keyless alternative
/// wins every other tie (equal hops and costs, the lower hash).
#[test]
fn a_switch_without_a_path_prefers_the_alternative_with_a_key() {
    use leviculum_core::memory_storage::TableCaps;

    let mut fleet = pn_fleet(4);
    let (mut client, _clock) = capped_mailbox_client_with(TableCaps {
        identity_cap: 1,
        ..TableCaps::desktop()
    });
    let mut alternatives = [1usize, 2];
    alternatives.sort_by_key(|index| fleet.hashes[*index]);
    let [keyless, keyed] = alternatives;
    // Heard last, the keyed alternative holds the only identity slot.
    hear(&mut client, &mut fleet, &[0, keyless, keyed]);
    let (target, keyless, keyed) = (fleet.hashes[0], fleet.hashes[keyless], fleet.hashes[keyed]);
    assert!(
        keyless < keyed,
        "precondition: the keyless one has the lower hash"
    );
    assert!(client.node.has_path(&keyless) && client.node.has_path(&keyed));
    assert_eq!(client.node.hops_to(&keyless), client.node.hops_to(&keyed));
    assert!(!key_known(&client, &keyless) && key_known(&client, &keyed));

    let selected = client
        .router
        .select_outbound(&mut client.node, Some(target), false)
        .expect("select");
    let _ = client.absorb_router(selected);
    assert!(client.node.remove_path(target.as_bytes()));
    let ticked = client.router.tick(&mut client.node).expect("tick");
    let _ = client.absorb_router(ticked);
    assert_eq!(
        client.router.outbound_propagation_node(),
        Some(keyed),
        "the switch took a node no link can be built to"
    );
}

/// Order 2087, the anti-flapping filter (the `linkable || !current_has_path`
/// filter of the same switch): a router-chosen node that keeps its path but
/// lost its key is not swapped for another keyless node, tick after tick.
#[test]
fn a_keyless_node_with_a_path_is_not_swapped_for_another_keyless_one() {
    use leviculum_core::memory_storage::TableCaps;

    let mut fleet = pn_fleet(3);
    let (mut client, clock) = capped_mailbox_client_with(TableCaps {
        identity_cap: 1,
        ..TableCaps::desktop()
    });
    // The third node takes the only identity slot and loses its path, so it
    // is no candidate.
    hear(&mut client, &mut fleet, &[0, 1, 2]);
    let (target, other, third) = (fleet.hashes[0], fleet.hashes[1], fleet.hashes[2]);
    assert!(client.node.remove_path(third.as_bytes()));
    assert!(client.node.has_path(&target) && client.node.has_path(&other));
    assert!(!key_known(&client, &target) && !key_known(&client, &other));

    let selected = client
        .router
        .select_outbound(&mut client.node, Some(target), false)
        .expect("select");
    let _ = client.absorb_router(selected);
    for _ in 0..3 {
        clock.set(clock.get() + 1_000);
        let ticked = client.router.tick(&mut client.node).expect("tick");
        let _ = client.absorb_router(ticked);
        assert_eq!(
            client.router.outbound_propagation_node(),
            Some(target),
            "a keyless node was swapped for another keyless one"
        );
    }
}

/// Order 2087, the switch trigger "no link can be built" (not "no path"): a
/// router-chosen node that keeps its path but lost its key is left on the
/// next idle tick for a node a link can be built to, and its pending
/// propagated message moves with it, due now. Not asked for its key first:
/// a node without a key takes no upload until an announce of it arrives,
/// the linkable alternative takes one now. The reference never switches by
/// itself (`LXMRouter.py:412`); this widens our deviation from "no path" to
/// "no link".
#[test]
fn a_router_chosen_node_without_a_key_is_left_with_its_messages() {
    use leviculum_core::memory_storage::TableCaps;

    let mut fleet = pn_fleet(2);
    let (mut client, clock) = capped_mailbox_client_with(TableCaps {
        identity_cap: 1,
        ..TableCaps::desktop()
    });
    hear(&mut client, &mut fleet, &[0, 1]);
    let (target, keyed) = (fleet.hashes[0], fleet.hashes[1]);
    assert!(client.node.has_path(&target), "precondition: path kept");
    assert!(!key_known(&client, &target) && key_known(&client, &keyed));

    let selected = client
        .router
        .select_outbound(&mut client.node, Some(target), false)
        .expect("select");
    let _ = client.absorb_router(selected);
    let sender = identity(1);
    let message = Message::create(
        [0x42; 16],
        LxmfNode::delivery_destination(identity_copy(&sender))
            .expect("delivery")
            .hash()
            .into_bytes(),
        &sender,
        NOW_UNIX,
        b"moved".to_vec(),
        b"with its node".to_vec(),
        Vec::new(),
        DeliveryMethod::Propagated,
    )
    .expect("signed LXMF message");
    let message_id = message.message_id;
    let queued = client
        .router
        .enqueue(&client.node, message)
        .expect("queue propagated message");
    let _ = client.absorb_router(queued);
    if let Some(entry) = client.router.outbound.get_mut(&message_id) {
        entry.next_attempt_ms = u64::MAX;
    }

    clock.set(clock.get() + 1_000);
    let ticked = client.router.tick(&mut client.node).expect("tick");
    let _ = client.absorb_router(ticked);
    assert_eq!(client.router.outbound_propagation_node(), Some(keyed));
    let entry = client
        .router
        .outbound()
        .get(&message_id)
        .expect("the message moved with the switch");
    assert_ne!(
        entry.next_attempt_ms,
        u64::MAX,
        "the moved message is not due"
    );
}

/// A client that wants a link to `fleet.hashes[0]` and asked for its key:
/// path kept, identity evicted (cap 1), sync requested. Returns the client,
/// its clock and the target.
fn waiting_for_a_key(fleet: &mut PnFleet) -> (ClientHarness, Rc<Cell<u64>>, DestinationHash) {
    use leviculum_core::memory_storage::TableCaps;

    let (mut client, clock) = capped_mailbox_client_with(TableCaps {
        identity_cap: 1,
        ..TableCaps::desktop()
    });
    hear(&mut client, fleet, &[0, 1]);
    let target = fleet.hashes[0];
    assert!(client.node.has_path(&target) && !key_known(&client, &target));
    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(target))
        .expect("select");
    let _ = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("the sync starts");
    let sent = client.absorb_router(requested);
    assert_eq!(
        path_requests_for(&sent, &target),
        1,
        "precondition: asked once"
    );
    (client, clock, target)
}

fn path_found(client: &mut ClientHarness, target: DestinationHash) -> Vec<Vec<u8>> {
    let output = client
        .router
        .handle_event(
            &mut client.node,
            &NodeEvent::PathFound {
                destination_hash: target,
                hops: 1,
                interface_index: 0,
            },
        )
        .expect("PathFound is no error");
    client.absorb_router(output)
}

/// Order 2087, `connect_or_ask`: a `PathFound` for the wanted node that has
/// a path and no key, outside the request interval, puts exactly one path
/// request for it on the wire and starts no link.
#[test]
fn a_path_found_for_a_keyless_wanted_node_asks_once_and_links_nothing() {
    let mut fleet = pn_fleet(2);
    let (mut client, clock, target) = waiting_for_a_key(&mut fleet);
    clock.set(clock.get() + leviculum_core::constants::PATH_REQUEST_MIN_INTERVAL_MS);
    let sent = path_found(&mut client, target);
    assert_eq!(path_requests_for(&sent, &target), 1);
    assert_eq!(link_requests_to(&sent, &target), 0);
}

/// Order 2087, `connect_or_ask`: a `PathFound` for the wanted node whose
/// path is gone again puts no request on the wire.
#[test]
fn a_path_found_for_a_wanted_node_without_a_path_asks_nothing() {
    let mut fleet = pn_fleet(2);
    let (mut client, clock, target) = waiting_for_a_key(&mut fleet);
    assert!(client.node.remove_path(target.as_bytes()));
    clock.set(clock.get() + leviculum_core::constants::PATH_REQUEST_MIN_INTERVAL_MS);
    let sent = path_found(&mut client, target);
    assert_eq!(path_requests_for(&sent, &target), 0);
    assert_eq!(link_requests_to(&sent, &target), 0);
}

/// Only the `AnnounceReceived` events of a fresh announce of
/// `fleet.hashes[index]`, handed to the router alone, so the
/// `AnnounceReceived` arm of `PropagationTransport::handle_event` decides.
fn announce_events_only(
    client: &mut ClientHarness,
    fleet: &mut PnFleet,
    index: usize,
) -> Vec<Vec<u8>> {
    let (origin, origin_clock) = &mut fleet.nodes[index];
    origin_clock.set(origin_clock.get() + 2_000);
    let announce = origin
        .announce_destination(&fleet.hashes[index], Some(&propagation_announce()))
        .expect("fleet announce");
    let mut sent = Vec::new();
    for packet in take_packets(announce.actions) {
        let core = client.node.handle_packet(InterfaceId(0), &packet);
        for event in core.events {
            if matches!(event, NodeEvent::AnnounceReceived { .. }) {
                let output = client
                    .router
                    .handle_event(&mut client.node, &event)
                    .expect("announce event");
                sent.extend(client.absorb_router(output));
            }
        }
    }
    sent
}

/// Order 2087, the `AnnounceReceived` guard: a propagation announce of a
/// wanted node whose link is already pending starts no second link.
#[test]
fn an_announce_for_a_node_with_a_pending_link_starts_no_second_link() {
    let mut fleet = pn_fleet(1);
    let (mut client, _clock) =
        capped_mailbox_client_with(leviculum_core::memory_storage::TableCaps::desktop());
    hear(&mut client, &mut fleet, &[0]);
    let target = fleet.hashes[0];
    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(target))
        .expect("select");
    let _ = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("the sync starts");
    let sent = client.absorb_router(requested);
    assert_eq!(
        link_requests_to(&sent, &target),
        1,
        "precondition: link pending"
    );

    let sent = announce_events_only(&mut client, &mut fleet, 0);
    assert_eq!(
        link_requests_to(&sent, &target),
        0,
        "a second link was started"
    );
}

/// The twin: no link pending, the key arrives with the announce, and the
/// `AnnounceReceived` arm starts the one link.
#[test]
fn an_announce_for_a_wanted_node_without_a_pending_link_starts_one() {
    let mut fleet = pn_fleet(1);
    let (mut client, _clock) =
        capped_mailbox_client_with(leviculum_core::memory_storage::TableCaps::desktop());
    let target = fleet.hashes[0];
    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(target))
        .expect("select");
    let _ = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("the sync starts");
    let sent = client.absorb_router(requested);
    assert_eq!(
        link_requests_to(&sent, &target),
        0,
        "precondition: nothing pending"
    );

    let sent = announce_events_only(&mut client, &mut fleet, 0);
    assert_eq!(link_requests_to(&sent, &target), 1);
}

/// Audit 2088: disabling the client closes the links its runtime held. A
/// List response that arrives after the disable belongs to a link no client
/// owns any more: it is dropped, even when the same transport has been
/// enabled again, and the old link protects its node no longer.
/// Helpers: `mailbox_pair`, `pump`, `take_packets`, `propagation_announce`
/// (this file).
#[test]
fn audit2088_disabling_the_client_closes_its_links_and_drops_late_responses() {
    use crate::propagation_client::MAX_KNOWN_PROPAGATION_NODES;

    let MailboxPair {
        mut client,
        mut server,
        ..
    } = mailbox_pair();
    let target = server.propagation_destination;
    let announce = server
        .node
        .announce_destination(&target, Some(&propagation_announce()))
        .expect("announce propagation node");
    pump(
        &mut client,
        &mut server,
        Vec::new(),
        take_packets(announce.actions),
    );
    let selected = client
        .router
        .set_outbound_propagation_node(&mut client.node, Some(target))
        .expect("select propagation node");
    let mut to_server = client.absorb_router(selected);
    let requested = client
        .router
        .request_messages_from_propagation_node(&mut client.node, None)
        .expect("request mailbox");
    to_server.extend(client.absorb_router(requested));

    // Run the exchange until the server has answered the List request, and
    // hold that answer back: it is in flight when the client is disabled.
    let mut to_client = Vec::new();
    for _ in 0..512 {
        if !to_server.is_empty() {
            to_client.extend(server.receive(core::mem::take(&mut to_server)));
        }
        if server.list_requests == 1 {
            break;
        }
        assert!(!to_client.is_empty(), "exchange stalled before the List");
        to_server.extend(client.receive(core::mem::take(&mut to_client)));
    }
    assert_eq!(server.list_requests, 1, "precondition: List answered");
    assert!(!to_client.is_empty(), "precondition: the answer is held");
    let link_id = client
        .router
        .propagation
        .as_ref()
        .and_then(|runtime| runtime.transport.active_link(&target))
        .expect("precondition: the sync link is active");

    let (transport, closed) = client
        .router
        .disable_propagation_client(&mut client.node)
        .expect("the transport comes back");
    // The close frame goes to the server, which forgets the link too.
    let to_server = client.absorb_router(closed);
    assert!(!to_server.is_empty(), "no close frame for the old link");
    let _ = server.receive(to_server);
    assert!(
        client.node.link(&link_id).is_none(),
        "the disabled client's link stayed open in core"
    );
    assert!(
        !transport.owns_link(&link_id),
        "the handed back transport still owns the old link"
    );
    client
        .router
        .enable_propagation_client(transport, PropagationClientConfig::default())
        .expect("matching identity");

    let events_before = client.events.len();
    pump(&mut client, &mut server, Vec::new(), to_client);
    assert_eq!(
        server.download_requests, 0,
        "the late List response was acted on"
    );
    assert!(
        client.events[events_before..].is_empty(),
        "the late List response produced router events: {:?}",
        &client.events[events_before..]
    );

    // `is_protected` sees no selection and no link of the old runtime: a
    // flood of strangers evicts the node the old link went to.
    let announce = PropagationNodeAnnounce::decode(&propagation_announce()).expect("metadata");
    for index in 0..(2 * MAX_KNOWN_PROPAGATION_NODES as u32) {
        let mut hash = [0u8; 16];
        hash[..4].copy_from_slice(&index.to_be_bytes());
        hash[15] = 0x88;
        assert!(client
            .router
            .restore_known_propagation_node(KnownPropagationNode {
                destination: DestinationHash::new(hash),
                announce: announce.clone(),
            }));
    }
    assert!(
        client.router.known_propagation_node(&target).is_none(),
        "the old runtime's link still protected its node"
    );
}

// ---------------------------------------------------------------------------
// LV-1254: a lost List or Get answer restarts the round on the live link once.
// ---------------------------------------------------------------------------

/// The mailbox pair with the node answering as the reference does, announced
/// and selected; the first round opens the link.
fn lossy_mailbox_pair(lose_list: usize, lose_get: usize) -> MailboxPair {
    let mut pair = mailbox_pair();
    pair.server.reference_node = true;
    pair.server.lose_list_responses = lose_list;
    pair.server.lose_get_responses = lose_get;
    let announce = pair
        .server
        .node
        .announce_destination(
            &pair.server.propagation_destination,
            Some(&propagation_announce()),
        )
        .expect("announce propagation node");
    pump(
        &mut pair.client,
        &mut pair.server,
        Vec::new(),
        take_packets(announce.actions),
    );
    let selected = pair
        .client
        .router
        .set_outbound_propagation_node(
            &mut pair.client.node,
            Some(pair.server.propagation_destination),
        )
        .expect("select propagation node");
    let to_server = pair.client.absorb_router(selected);
    pump(&mut pair.client, &mut pair.server, to_server, Vec::new());
    pair
}

fn sync_link(pair: &MailboxPair) -> Option<LinkId> {
    pair.client
        .router
        .propagation
        .as_ref()
        .and_then(|runtime| {
            runtime
                .transport
                .active_link(&pair.server.propagation_destination)
        })
        .filter(|link_id| {
            pair.client
                .node
                .link(link_id)
                .is_some_and(|link| link.is_active())
        })
}

/// Step both clocks to one millisecond past the deadline of a request sent
/// on the client's sync link now, delivering everything either side sends on
/// the way (the link's keepalives keep it active; a withheld answer stays
/// withheld). Returns what the client sends at the deadline, undelivered.
fn expire_the_pending_request(pair: &mut MailboxPair) -> Vec<Vec<u8>> {
    let link_id = sync_link(pair).expect("the sync link is still active");
    let rtt = pair.client.node.link(&link_id).expect("sync link").rtt_ms();
    let deadline = pair.client_clock.get() + leviculum_core::node::request_timeout_ms(rtt) + 1;
    loop {
        let step = (deadline - pair.client_clock.get()).min(500);
        pair.client_clock.set(pair.client_clock.get() + step);
        pair.server_clock.set(pair.server_clock.get() + step);
        let timeout = pair.client.node.handle_timeout();
        let mut to_server = pair.client.absorb_core(timeout);
        let ticked = pair
            .client
            .router
            .tick(&mut pair.client.node)
            .expect("router tick");
        to_server.extend(pair.client.absorb_router(ticked));
        let timeout = pair.server.node.handle_timeout();
        let to_client = pair.server.absorb_core(timeout);
        if pair.client_clock.get() == deadline {
            to_server.extend(pair.client.receive(to_client));
            return to_server;
        }
        assert!(
            sync_states(&pair.client).last() == Some(&PropagationClientState::RequestSent),
            "the request is still outstanding before its deadline"
        );
        pump(&mut pair.client, &mut pair.server, to_server, to_client);
    }
}

fn sync_states(client: &ClientHarness) -> Vec<PropagationClientState> {
    client
        .events
        .iter()
        .filter_map(|event| match event {
            RouterEvent::PropagationSyncState(status) => Some(status.state),
            _ => None,
        })
        .collect()
}

fn completions(client: &ClientHarness) -> Vec<PropagationSyncResult> {
    client
        .events
        .iter()
        .filter_map(|event| match event {
            RouterEvent::PropagationSyncComplete(result) => Some(*result),
            _ => None,
        })
        .collect()
}

/// The message the node holds reached the client's store exactly once.
fn assert_fresh_delivered_once(pair: &MailboxPair) {
    assert!(pair.client.router.has_message(&pair.server.fresh));
    assert_eq!(
        received_ids(&pair.client)
            .iter()
            .filter(|id| **id == pair.message_id)
            .count(),
        1,
        "the message is delivered once"
    );
}

#[test]
fn a_lost_list_answer_sends_the_list_again_and_the_round_completes() {
    let mut pair = lossy_mailbox_pair(1, 0);
    drain(&mut pair.client, &mut pair.server);
    assert_eq!(pair.server.list_requests, 1);
    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::RequestSent)
    );

    let to_server = expire_the_pending_request(&mut pair);
    pump(&mut pair.client, &mut pair.server, to_server, Vec::new());

    assert!(
        !sync_states(&pair.client).contains(&PropagationClientState::TransferFailed),
        "one lost answer does not fail the round: {:?}",
        sync_states(&pair.client)
    );
    assert_eq!(pair.server.list_requests, 2, "the List is sent again");
    assert_eq!(pair.server.identifications, 1, "and identify is not");
    assert_eq!(pair.server.download_requests, 1);
    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::Complete)
    );
    assert_eq!(completions(&pair.client).len(), 1);
    assert_fresh_delivered_once(&pair);
}

#[test]
fn a_lost_get_answer_sends_the_list_again_and_the_round_completes() {
    let mut pair = lossy_mailbox_pair(0, 1);
    drain(&mut pair.client, &mut pair.server);
    assert_eq!(pair.server.list_requests, 1);
    assert_eq!(pair.server.download_requests, 1);
    assert!(pair.server.response_used_resource);
    // The answer went as a Resource whose advertisement was lost. The node
    // would advertise it again on its own timer; it gives it up instead, and
    // its cancel is lost too, so the client hears nothing until its request
    // times out.
    let link_id = sync_link(&pair).expect("sync link");
    let _lost = pair
        .server
        .node
        .cancel_outgoing_resource(&link_id)
        .expect("the node gives its response Resource up");
    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::RequestSent)
    );

    let to_server = expire_the_pending_request(&mut pair);
    pump(&mut pair.client, &mut pair.server, to_server, Vec::new());

    assert!(
        !sync_states(&pair.client).contains(&PropagationClientState::TransferFailed),
        "one lost answer does not fail the round: {:?}",
        sync_states(&pair.client)
    );
    assert_eq!(
        pair.server.list_requests, 2,
        "the round starts again at List"
    );
    assert_eq!(pair.server.identifications, 1, "without a second identify");
    assert_eq!(pair.server.download_requests, 2);
    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::Complete)
    );
    assert_eq!(completions(&pair.client).len(), 1);
    assert_fresh_delivered_once(&pair);
}

#[test]
fn a_second_lost_answer_in_one_round_fails_it() {
    let mut pair = lossy_mailbox_pair(2, 0);
    drain(&mut pair.client, &mut pair.server);
    let to_server = expire_the_pending_request(&mut pair);
    pump(&mut pair.client, &mut pair.server, to_server, Vec::new());
    assert_ne!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::TransferFailed),
        "the first loss is repeated, not failed"
    );

    let to_server = expire_the_pending_request(&mut pair);
    pump(&mut pair.client, &mut pair.server, to_server, Vec::new());

    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::TransferFailed)
    );
    assert_eq!(pair.server.list_requests, 2, "exactly one repeat");
    assert_eq!(pair.server.identifications, 1);
    assert_eq!(pair.server.download_requests, 0);
    assert!(
        sync_link(&pair).is_none(),
        "the failed round's link is torn down"
    );
    assert!(completions(&pair.client).is_empty());
}

#[test]
fn the_late_answer_to_the_first_list_is_ignored_after_the_repeat() {
    let mut pair = lossy_mailbox_pair(1, 0);
    drain(&mut pair.client, &mut pair.server);
    let late = core::mem::take(&mut pair.server.withheld);
    assert!(!late.is_empty(), "the first List answer was withheld");

    let repeat = expire_the_pending_request(&mut pair);
    assert!(!repeat.is_empty(), "the repeat is on its way");
    // The first answer arrives now, after the repeat left and before its
    // answer: the pending request it answered was removed at the timeout.
    let after_late = pair.client.receive(late);
    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::RequestSent),
        "the late answer leaves the round waiting for the repeat's answer"
    );
    // Only what the late answer made the client send reaches the node; the
    // repeat is still held back. A late answer taken as the round's List
    // answer would ask for the message here.
    pump(&mut pair.client, &mut pair.server, after_late, Vec::new());
    assert_eq!(
        pair.server.download_requests, 0,
        "the late answer started no download"
    );
    assert_eq!(pair.server.list_requests, 1, "the repeat is still held");
    pump(&mut pair.client, &mut pair.server, repeat, Vec::new());

    assert_eq!(pair.server.list_requests, 2);
    assert_eq!(
        pair.server.download_requests, 1,
        "one download, from the repeat's answer"
    );
    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::Complete)
    );
    assert_eq!(completions(&pair.client).len(), 1);
    assert_fresh_delivered_once(&pair);
}

/// Run the exchange packet by packet until the Get answer's Resource is
/// flowing on the client's link, then let the node cancel it, as a node does
/// that gives the transfer up. What was still in flight is lost. Returns the
/// client's traffic after the failure, undelivered.
fn fail_the_incoming_get_resource(pair: &mut MailboxPair, to_server: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let link_id = pump_until_incoming_resource(&mut pair.client, &mut pair.server, to_server);
    let cancel = pair
        .server
        .node
        .cancel_outgoing_resource(&link_id)
        .expect("the node cancels its response Resource");
    let to_client = pair.server.absorb_core(cancel);
    let mut to_server = pair.client.receive(to_client);
    assert_ne!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::Receiving),
        "the response Resource failed"
    );
    assert!(pair
        .client
        .node
        .link(&link_id)
        .is_none_or(|link| !link.has_incoming_resource()));
    let ticked = pair
        .client
        .router
        .tick(&mut pair.client.node)
        .expect("router tick");
    to_server.extend(pair.client.absorb_router(ticked));
    to_server
}

#[test]
fn a_failed_get_resource_sends_the_list_again_once_and_a_second_failure_ends_the_round() {
    let mut pair = lossy_mailbox_pair(0, 0);
    let requested = pair
        .client
        .router
        .request_messages_from_propagation_node(&mut pair.client.node, None)
        .expect("request mailbox");
    let to_server = pair.client.absorb_router(requested);

    let to_server = fail_the_incoming_get_resource(&mut pair, to_server);
    assert!(
        !sync_states(&pair.client).contains(&PropagationClientState::TransferFailed),
        "the first failed Resource does not fail the round: {:?}",
        sync_states(&pair.client)
    );
    assert!(sync_link(&pair).is_some(), "the link stays up");
    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::RequestSent)
    );

    let to_server = fail_the_incoming_get_resource(&mut pair, to_server);
    assert_eq!(pair.server.list_requests, 2, "the List went once again");
    assert_eq!(pair.server.identifications, 1);
    assert_eq!(pair.server.download_requests, 2);
    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::TransferFailed)
    );
    assert!(
        sync_link(&pair).is_none(),
        "the failed round's link is torn down"
    );
    let _ = to_server;
    assert!(completions(&pair.client).is_empty());
}

/// The repeat is for a live link only. With nothing heard from the node for
/// longer than the link's stale time (no keepalives are exchanged here), the
/// link is stale when the request times out, and the round fails as before.
#[test]
fn a_lost_answer_on_a_stale_link_fails_the_round_without_a_repeat() {
    let mut pair = lossy_mailbox_pair(1, 0);
    drain(&mut pair.client, &mut pair.server);
    let link_id = sync_link(&pair).expect("sync link");
    let (rtt, stale_ms) = {
        let link = pair.client.node.link(&link_id).expect("sync link");
        (link.rtt_ms(), link.stale_time_ms())
    };
    let timeout_ms = leviculum_core::node::request_timeout_ms(rtt);
    assert!(
        stale_ms < timeout_ms,
        "the link must go stale before the request times out"
    );
    pair.client_clock
        .set(pair.client_clock.get() + timeout_ms + 1);
    let timeout = pair.client.node.handle_timeout();
    let _ = pair.client.absorb_core(timeout);
    assert!(pair
        .client
        .node
        .link(&link_id)
        .is_none_or(|link| !link.is_active()));

    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::TransferFailed)
    );
    assert_eq!(pair.server.list_requests, 1, "no repeat on a stale link");
    // A repeat attempted on the stale link fails to submit and, since that
    // ends the round the same way, leaves the state above unchanged; only
    // the spent repeat tells it from the stale-link branch.
    assert!(
        !pair
            .client
            .router
            .propagation
            .as_ref()
            .expect("propagation runtime")
            .client
            .list_repeated,
        "a stale link's timeout spends no repeat"
    );
}

/// Audit attack (second auditor, 2410): a repeat whose List cannot be
/// submitted must end the round as seen by the application and by the node,
/// on the production path `LxmfRouter::handle_event`, not only through a
/// direct call of `handle_transport_event`. Secure outcome: the app's last
/// PropagationSyncState is TransferFailed and the node's side of the link is
/// closed once the client's packets reach it.
///
/// The submit is made to fail with the test seam `forget_link_destination`,
/// a state the product cannot reach (the transport learns and forgets a
/// link's node only together with the link). The seam also keeps the
/// transport from ever dropping the link on `LinkClosed`, so the transport's
/// `active_link` is deliberately not asserted here.
/// Helpers: lossy_mailbox_pair, drain, sync_link, sync_states, pump,
/// take_packets (all in propagation_runtime_tests.rs).
#[test]
fn audit_a_repeat_that_cannot_be_submitted_reaches_the_app_through_the_router() {
    let mut pair = lossy_mailbox_pair(1, 0);
    drain(&mut pair.client, &mut pair.server);
    assert_eq!(pair.server.list_requests, 1);
    let link_id = sync_link(&pair).expect("sync link");
    pair.client
        .router
        .propagation
        .as_mut()
        .expect("propagation runtime")
        .transport
        .forget_link_destination(&link_id);

    let rtt = pair.client.node.link(&link_id).expect("sync link").rtt_ms();
    let deadline = pair.client_clock.get() + leviculum_core::node::request_timeout_ms(rtt) + 1;
    let mut errors = 0usize;
    let to_server_at_deadline;
    loop {
        let step = (deadline - pair.client_clock.get()).min(500);
        pair.client_clock.set(pair.client_clock.get() + step);
        pair.server_clock.set(pair.server_clock.get() + step);
        let core = pair.client.node.handle_timeout();
        let mut actions = core.actions;
        let mut events: VecDeque<NodeEvent> = core.events.into();
        while let Some(event) = events.pop_front() {
            match pair
                .client
                .router
                .handle_event(&mut pair.client.node, &event)
            {
                Ok(out) => {
                    pair.client.events.extend(out.events);
                    actions.extend(out.core.actions);
                    events.extend(out.core.events);
                }
                Err(_) => errors += 1,
            }
        }
        let mut to_server = take_packets(actions);
        if pair.client_clock.get() == deadline {
            to_server_at_deadline = to_server;
            break;
        }
        let ticked = pair
            .client
            .router
            .tick(&mut pair.client.node)
            .expect("router tick");
        to_server.extend(pair.client.absorb_router(ticked));
        let server_timeout = pair.server.node.handle_timeout();
        let to_client = pair.server.absorb_core(server_timeout);
        pump(&mut pair.client, &mut pair.server, to_server, to_client);
    }

    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::TransferFailed),
        "the round ended"
    );
    assert_eq!(
        sync_states(&pair.client).last(),
        Some(&PropagationClientState::TransferFailed),
        "the application is told that the round failed"
    );
    assert!(
        completions(&pair.client).is_empty(),
        "a failed round is never reported as a completed sync"
    );
    assert_eq!(
        errors, 0,
        "a handled submit failure is not reported to the caller as an error"
    );
    pump(
        &mut pair.client,
        &mut pair.server,
        to_server_at_deadline,
        Vec::new(),
    );
    assert!(
        pair.server
            .node
            .link(&link_id)
            .is_none_or(|link| !link.is_active()),
        "the node is told that the link is closed"
    );
    assert_eq!(pair.server.list_requests, 1, "no List went out");
}

/// Second auditor, 2415: positive control for the link-close assertion of
/// audit_a_repeat_that_cannot_be_submitted_reaches_the_app_through_the_router.
/// Secure outcome: the node's link is still active right up to the client's
/// close frame and inactive after it, so the closed link is the client's
/// doing and not a stale timeout of the node.
/// Helpers: lossy_mailbox_pair, drain, sync_link, sync_states, pump,
/// take_packets (all in propagation_runtime_tests.rs).
#[test]
fn audit_the_node_link_is_active_until_the_client_close_frame_arrives() {
    let mut pair = lossy_mailbox_pair(1, 0);
    drain(&mut pair.client, &mut pair.server);
    assert_eq!(pair.server.list_requests, 1);
    let link_id = sync_link(&pair).expect("sync link");
    pair.client
        .router
        .propagation
        .as_mut()
        .expect("propagation runtime")
        .transport
        .forget_link_destination(&link_id);

    let rtt = pair.client.node.link(&link_id).expect("sync link").rtt_ms();
    let deadline = pair.client_clock.get() + leviculum_core::node::request_timeout_ms(rtt) + 1;
    let to_server_at_deadline;
    loop {
        let step = (deadline - pair.client_clock.get()).min(500);
        pair.client_clock.set(pair.client_clock.get() + step);
        pair.server_clock.set(pair.server_clock.get() + step);
        let core = pair.client.node.handle_timeout();
        let mut actions = core.actions;
        let mut events: VecDeque<NodeEvent> = core.events.into();
        while let Some(event) = events.pop_front() {
            if let Ok(out) = pair
                .client
                .router
                .handle_event(&mut pair.client.node, &event)
            {
                pair.client.events.extend(out.events);
                actions.extend(out.core.actions);
                events.extend(out.core.events);
            }
        }
        let mut to_server = take_packets(actions);
        if pair.client_clock.get() == deadline {
            to_server_at_deadline = to_server;
            break;
        }
        let ticked = pair
            .client
            .router
            .tick(&mut pair.client.node)
            .expect("router tick");
        to_server.extend(pair.client.absorb_router(ticked));
        let server_timeout = pair.server.node.handle_timeout();
        let to_client = pair.server.absorb_core(server_timeout);
        pump(&mut pair.client, &mut pair.server, to_server, to_client);
    }

    assert_eq!(
        sync_states(&pair.client).last(),
        Some(&PropagationClientState::TransferFailed),
        "the round failed on the router path"
    );
    assert!(
        pair.server
            .node
            .link(&link_id)
            .is_some_and(|link| link.is_active()),
        "positive control: the node's link is still active before the close frame"
    );
    assert!(
        !to_server_at_deadline.is_empty(),
        "the client sends something (the close) at the deadline"
    );
    pump(
        &mut pair.client,
        &mut pair.server,
        to_server_at_deadline,
        Vec::new(),
    );
    assert!(
        pair.server
            .node
            .link(&link_id)
            .is_none_or(|link| !link.is_active()),
        "the close frame closes the node's link"
    );
    assert_eq!(pair.server.list_requests, 1, "no second List");
}

/// Audit attack: a List timeout reported for a link that is not the round's
/// active link must not spend the round's repeat nor send a List.
#[test]
fn audit_a_timeout_reported_for_a_foreign_link_sends_no_list_again() {
    let mut pair = lossy_mailbox_pair(1, 0);
    drain(&mut pair.client, &mut pair.server);
    assert_eq!(pair.server.list_requests, 1);
    let live = sync_link(&pair).expect("sync link");
    let foreign = LinkId::new([0x99; 16]);
    assert_ne!(live, foreign);

    let mut runtime = pair
        .client
        .router
        .propagation
        .take()
        .expect("propagation runtime");
    let mut output = RouterOutput::default();
    runtime
        .handle_transport_event(
            &mut pair.client.router,
            &mut pair.client.node,
            PropagationTransportEvent::RequestTimedOut {
                link_id: foreign,
                kind: PropagationRequestKind::List,
            },
            NOW_UNIX,
            &mut output,
        )
        .expect("handle a timeout on a foreign link");
    let repeated = runtime.client.list_repeated;
    pair.client.router.propagation = Some(runtime);
    let to_server = pair.client.absorb_router(output);
    pump(&mut pair.client, &mut pair.server, to_server, Vec::new());

    assert!(!repeated, "a foreign link's timeout spends no repeat");
    assert_eq!(
        pair.server.list_requests, 1,
        "no List goes out for another link's timeout"
    );
    assert_eq!(pair.server.identifications, 1);
}

/// Audit attack: the two sources of RequestTimedOut (request timer and a
/// failed response Resource) share ONE repeat per round. A node that first
/// drops the List answer and then fails its Get Resource ends the round.
#[test]
fn audit_a_lost_list_and_then_a_failed_get_resource_end_the_round() {
    let mut pair = lossy_mailbox_pair(1, 0);
    drain(&mut pair.client, &mut pair.server);
    assert_eq!(pair.server.list_requests, 1);

    let to_server = expire_the_pending_request(&mut pair);
    let _ = fail_the_incoming_get_resource(&mut pair, to_server);

    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::TransferFailed),
        "the second failure of the round ends it, whatever its source"
    );
    assert_eq!(pair.server.list_requests, 2, "exactly one repeat");
    assert_eq!(pair.server.download_requests, 1);
    assert_eq!(pair.server.identifications, 1);
    assert!(
        sync_link(&pair).is_none(),
        "the failed round's link is torn down"
    );
    assert!(completions(&pair.client).is_empty());
}

/// Audit: the repeat budget belongs to the round. A second round after a
/// completed one may repeat once again; it does not inherit the spent flag.
#[test]
fn audit_each_round_gets_its_own_single_repeat() {
    let mut pair = lossy_mailbox_pair(1, 0);
    drain(&mut pair.client, &mut pair.server);
    let to_server = expire_the_pending_request(&mut pair);
    pump(&mut pair.client, &mut pair.server, to_server, Vec::new());
    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::Complete)
    );
    assert_eq!(pair.server.list_requests, 2);

    pair.server.lose_list_responses = 1;
    let events_before = pair.client.events.len();
    drain(&mut pair.client, &mut pair.server);
    assert_eq!(pair.server.list_requests, 3);
    let to_server = expire_the_pending_request(&mut pair);
    pump(&mut pair.client, &mut pair.server, to_server, Vec::new());

    let second_round: Vec<PropagationClientState> = pair.client.events[events_before..]
        .iter()
        .filter_map(|event| match event {
            RouterEvent::PropagationSyncState(status) => Some(status.state),
            _ => None,
        })
        .collect();
    assert!(
        !second_round.contains(&PropagationClientState::TransferFailed),
        "the second round has its own repeat: {second_round:?}"
    );
    assert_eq!(pair.server.list_requests, 4, "one repeat in each round");
    assert_eq!(
        pair.client.router.propagation_client_state(),
        Some(PropagationClientState::Complete)
    );
    let _ = sync_states(&pair.client);
}
