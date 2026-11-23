//! A direct delivery to a recipient that has left ends `Failed` even when
//! every path request is answered at once (leviculum 1110).
//!
//! The field case: the home node runs as a shared instance client, the
//! recipient was another local client of the same daemon and exited. The
//! daemon keeps the recipient's path, so it answers every path request from
//! its table within milliseconds, while the link requests it forwards go
//! nowhere. Each failed handshake makes the core expire the path and ask for
//! it again (`link_management.rs`, `emit_link_closed`); the answer arrives
//! long before the router's next pass. This harness plays that daemon: every
//! link close is answered with a fresh announce of the recipient.

use super::*;
use alloc::{collections::VecDeque, rc::Rc};
use core::cell::Cell;

use leviculum_core::{
    Identity, InterfaceId, MemoryStorage, NodeCoreBuilder, NodeEvent, TickOutput,
};
use rand_core::OsRng;

use crate::{announce, node::LxmfNodeConfig};

const WALL_UNIX: u64 = leviculum_core::constants::BUILD_UNIX_SECS + 86_400;

struct SharedClock(Rc<Cell<u64>>);

impl Clock for SharedClock {
    fn now_ms(&self) -> u64 {
        self.0.get()
    }
    fn wall_unix_secs(&self) -> Option<u64> {
        Some(WALL_UNIX)
    }
}

type ClientNode = NodeCore<OsRng, SharedClock, MemoryStorage>;

fn identity(seed: u8) -> Identity {
    let mut private = [0u8; 64];
    for (index, byte) in private.iter_mut().enumerate() {
        *byte = seed.wrapping_add(index as u8);
    }
    Identity::from_private_key_bytes(&private).expect("deterministic identity")
}

struct Harness {
    node: ClientNode,
    clock: Rc<Cell<u64>>,
    router: LxmfRouter,
    events: Vec<RouterEvent>,
    recipient_seed: u8,
    /// Whether the simulated daemon answers path requests.
    daemon_answers: bool,
    /// Initiator link closes seen for the recipient, one per link the
    /// client gave up on.
    links_closed: usize,
}

impl Harness {
    fn new(daemon_answers: bool) -> Self {
        let clock = Rc::new(Cell::new(1_000));
        let mut node = NodeCoreBuilder::new().build(
            OsRng,
            SharedClock(Rc::clone(&clock)),
            MemoryStorage::with_defaults(),
        );
        let own = identity(1);
        let own_hash = *own.hash();
        let destination = LxmfNode::delivery_destination(own).expect("delivery destination");
        let lxmf = LxmfNode::register(&mut node, destination, LxmfNodeConfig::default())
            .expect("register delivery destination");
        Self {
            node,
            clock,
            router: LxmfRouter::new(lxmf, own_hash, RouterConfig::default()),
            events: Vec::new(),
            recipient_seed: 0x42,
            daemon_answers,
            links_closed: 0,
        }
    }

    /// The recipient's announce, as the daemon relays it (or answers a path
    /// request with it). Fresh random bytes each time, so the core never
    /// drops it as a replay.
    fn announce_recipient(&mut self) -> DestinationHash {
        let mut destination = LxmfNode::delivery_destination(identity(self.recipient_seed))
            .expect("recipient delivery destination");
        let hash = *destination.hash();
        let app_data = announce::delivery(Some(b"recipient"), None);
        let now_ms = self.node.now_ms();
        let packet = destination
            .announce(Some(&app_data), &mut OsRng, now_ms, now_ms / 1000)
            .expect("recipient announce");
        let mut packed = alloc::vec![0; packet.packed_size()];
        let length = packet.pack(&mut packed).expect("pack announce");
        let core = self.node.handle_packet(InterfaceId(0), &packed[..length]);
        self.absorb_core(core);
        hash
    }

    fn absorb_core(&mut self, core: TickOutput) {
        let mut events: VecDeque<NodeEvent> = core.events.into();
        let mut answer_path = false;
        while let Some(event) = events.pop_front() {
            if let NodeEvent::LinkClosed {
                is_initiator: true, ..
            } = event
            {
                self.links_closed += 1;
                answer_path = self.daemon_answers;
            }
            let follow_up = self
                .router
                .handle_event(&mut self.node, &event)
                .expect("router handles NodeCore event");
            self.events.extend(follow_up.events);
            events.extend(follow_up.core.events);
        }
        if answer_path {
            self.announce_recipient();
        }
    }

    fn step(&mut self, ms: u64) {
        self.clock.set(self.clock.get() + ms);
        let core = self.node.handle_timeout();
        self.absorb_core(core);
        let output = self.router.tick(&mut self.node).expect("router tick");
        self.events.extend(output.events);
        self.absorb_core(output.core);
    }

    fn failed(&self, id: &[u8; 32]) -> bool {
        self.events.iter().any(|event| {
            matches!(
                event,
                RouterEvent::MessageState { message_id, state: MessageState::Failed }
                    if message_id == id
            )
        })
    }

    /// Queue a direct message and step until it fails or `budget_ms` runs
    /// out. Returns the simulated time to failure, `None` on a hang.
    fn run_to_failure(&mut self, budget_ms: u64) -> Option<u64> {
        let recipient = self.announce_recipient();
        assert!(self.node.has_path(&recipient));
        let message = Message::create(
            recipient.into_bytes(),
            [0x11; 16],
            &identity(1),
            WALL_UNIX as f64,
            b"title".to_vec(),
            b"to a recipient that has left".to_vec(),
            Vec::new(),
            DeliveryMethod::Direct,
        )
        .expect("message");
        let id = message.message_id;
        let output = self.router.enqueue(&self.node, message).expect("enqueue");
        self.events.extend(output.events);
        self.absorb_core(output.core);
        let start = self.clock.get();
        while self.clock.get() - start < budget_ms {
            self.step(250);
            if self.failed(&id) {
                return Some(self.clock.get() - start);
            }
        }
        None
    }
}

/// The bound a departed recipient owes: one link per delivery attempt, each
/// spending the core's link-request retries at the establishment timeout of
/// a one-hop path (6 s per hop, two hop terms, plus jitter headroom), and
/// one retry wait between attempts.
fn failure_bound_ms() -> u64 {
    let link_tries = u64::from(leviculum_core::constants::LINK_REQUEST_MAX_RETRIES) + 1;
    let per_link = link_tries * 2 * 6_000 * 3 / 2;
    u64::from(MAX_DELIVERY_ATTEMPTS) * (per_link + DELIVERY_RETRY_WAIT_MS + PROCESSING_INTERVAL_MS)
}

#[test]
fn direct_delivery_to_a_departed_recipient_fails_when_paths_are_answered() {
    let mut harness = Harness::new(true);
    let elapsed = harness.run_to_failure(4 * failure_bound_ms());
    assert!(
        harness.links_closed <= usize::from(MAX_DELIVERY_ATTEMPTS),
        "{} links for {} attempts: a link started outside the attempt budget",
        harness.links_closed,
        MAX_DELIVERY_ATTEMPTS
    );
    let elapsed = elapsed.unwrap_or_else(|| {
        panic!(
            "no Failed after {} ms and {} closed links",
            4 * failure_bound_ms(),
            harness.links_closed
        )
    });
    assert!(
        elapsed <= failure_bound_ms(),
        "failed after {elapsed} ms, bound {} ms",
        failure_bound_ms()
    );
}

/// Control: the same harness with a daemon that stays silent ends, so the
/// harness itself does not hang a message.
#[test]
fn direct_delivery_to_a_departed_recipient_fails_when_paths_go_unanswered() {
    let mut harness = Harness::new(false);
    let elapsed = harness.run_to_failure(4 * failure_bound_ms());
    assert!(elapsed.is_some_and(|elapsed| elapsed <= failure_bound_ms()));
}

/// A direct leg to a recipient whose key this node never held (nobody
/// announced it, so no path either) ends `Failed` after 60 s: each of the
/// [`MAX_DELIVERY_ATTEMPTS`] attempts is refused as an unknown peer and
/// waits [`DELIVERY_RETRY_WAIT_MS`], which the [`PROCESSING_INTERVAL_MS`]
/// cadence of the router's passes rounds up to 12 s. The home node's answer
/// bound (`loquax/src/home/outgoing.rs`, `ANSWER_SECS`) sits below this one
/// (1331), so which of the two ends such a leg does not hang on the phase.
#[test]
fn a_direct_leg_to_a_recipient_nobody_announced_fails_after_sixty_seconds() {
    let mut harness = Harness::new(false);
    let recipient = LxmfNode::delivery_destination(identity(harness.recipient_seed))
        .expect("recipient delivery destination");
    let message = Message::create(
        recipient.hash().into_bytes(),
        [0x11; 16],
        &identity(1),
        WALL_UNIX as f64,
        b"title".to_vec(),
        b"to a recipient nobody announced".to_vec(),
        Vec::new(),
        DeliveryMethod::Direct,
    )
    .expect("message");
    let id = message.message_id;
    let output = harness
        .router
        .enqueue(&harness.node, message)
        .expect("enqueue");
    harness.events.extend(output.events);
    harness.absorb_core(output.core);
    let start = harness.clock.get();
    while !harness.failed(&id) {
        assert!(harness.clock.get() - start < 120_000, "no Failed in 120 s");
        harness.step(250);
    }
    let rounded = DELIVERY_RETRY_WAIT_MS.div_ceil(PROCESSING_INTERVAL_MS) * PROCESSING_INTERVAL_MS;
    assert_eq!(rounded, 12_000);
    let elapsed = harness.clock.get() - start;
    assert!(
        elapsed.abs_diff(u64::from(MAX_DELIVERY_ATTEMPTS) * rounded) <= PROCESSING_INTERVAL_MS,
        "failed after {elapsed} ms"
    );
}

impl Harness {
    /// The recipient's key is known, its path is not, so a direct message
    /// to it waits on a want.
    fn knows_recipient_without_a_path(&mut self) -> DestinationHash {
        let recipient = LxmfNode::delivery_destination(identity(self.recipient_seed))
            .expect("recipient delivery destination");
        let hash = *recipient.hash();
        self.node
            .remember_identity(hash, identity(self.recipient_seed));
        hash
    }

    fn enqueue_to(&mut self, recipient: DestinationHash, body: &[u8]) -> [u8; 32] {
        let message = Message::create(
            recipient.into_bytes(),
            [0x11; 16],
            &identity(1),
            WALL_UNIX as f64,
            b"title".to_vec(),
            body.to_vec(),
            Vec::new(),
            DeliveryMethod::Direct,
        )
        .expect("message");
        let id = message.message_id;
        let output = self.router.enqueue(&self.node, message).expect("enqueue");
        self.events.extend(output.events);
        self.absorb_core(output.core);
        id
    }
}

/// Order 2005 item 6: a message that failed for lack of a path takes its
/// want along, so a later announce opens no link no message accounts for.
#[test]
fn a_failed_message_leaves_no_want_for_a_later_announce() {
    let mut harness = Harness::new(false);
    let recipient = harness.knows_recipient_without_a_path();
    let id = harness.enqueue_to(recipient, b"never a path");
    let start = harness.clock.get();
    while !harness.failed(&id) {
        assert!(harness.clock.get() - start < 300_000, "no Failed in 300 s");
        harness.step(250);
    }
    harness.announce_recipient();
    harness.step(250);
    assert_eq!(harness.node.link_count(), 0, "a link no message wants");
}

/// Order 2005 item 6: cancelling the only message spends the want; while
/// another message to the same address waits, the want stays.
#[test]
fn a_cancelled_message_releases_the_want_only_when_it_was_the_last() {
    let mut harness = Harness::new(false);
    let recipient = harness.knows_recipient_without_a_path();
    let first = harness.enqueue_to(recipient, b"first");
    let second = harness.enqueue_to(recipient, b"second");
    harness.step(250);

    let output = harness
        .router
        .cancel(&mut harness.node, &first)
        .expect("cancel the first");
    harness.absorb_core(output.core);
    let output = harness
        .router
        .cancel(&mut harness.node, &second)
        .expect("cancel the second");
    harness.absorb_core(output.core);
    harness.announce_recipient();
    harness.step(250);
    assert_eq!(
        harness.node.link_count(),
        0,
        "no message is left to want it"
    );

    let mut harness = Harness::new(false);
    let recipient = harness.knows_recipient_without_a_path();
    let first = harness.enqueue_to(recipient, b"first");
    let _second = harness.enqueue_to(recipient, b"second");
    harness.step(250);
    let output = harness
        .router
        .cancel(&mut harness.node, &first)
        .expect("cancel the first");
    harness.absorb_core(output.core);
    harness.announce_recipient();
    assert_eq!(harness.node.link_count(), 1, "the second still wants it");
}

/// Audit of order 2005: eight far-future received tickets fill a store of
/// eight, and once their local lifetime has passed an issue works again.
#[test]
fn audit_far_future_received_tickets_do_not_refuse_issue_for_ever() {
    let mut harness = Harness::new(false);
    harness.router.config.max_tickets = 8;
    let now = emission_secs(&harness.node);
    for n in 0..8u8 {
        assert!(harness.router.tickets_mut().remember(
            [n; 16],
            Ticket {
                expires_unix: f64::MAX,
                secret: [n; 16],
            },
            now,
        ));
    }
    harness.router.clean(now + 3_650.0 * 86_400.0);
    let issued = harness
        .router
        .issue_ticket_field(&harness.node, [0x71; 16], &mut OsRng);
    assert!(
        matches!(issued, Ok((Some(_), _))),
        "a store full of far-future received tickets refuses for ever"
    );
}

impl Harness {
    fn enqueue_as(
        &mut self,
        recipient: DestinationHash,
        body: &[u8],
        method: DeliveryMethod,
    ) -> [u8; 32] {
        let message = Message::create(
            recipient.into_bytes(),
            [0x11; 16],
            &identity(1),
            WALL_UNIX as f64,
            b"title".to_vec(),
            body.to_vec(),
            Vec::new(),
            method,
        )
        .expect("message");
        let id = message.message_id;
        let output = self.router.enqueue(&self.node, message).expect("enqueue");
        self.events.extend(output.events);
        self.absorb_core(output.core);
        id
    }

    fn end_with(&mut self, event: LxmfNodeEvent) {
        let now_ms = self.clock.get();
        let mut events = Vec::new();
        self.router
            .handle_node_event(event, now_ms, WALL_UNIX as f64, &mut events);
        self.events.extend(events);
    }

    fn cancel(&mut self, id: &[u8; 32]) {
        let output = self
            .router
            .cancel(&mut self.node, id)
            .expect("cancel a queued message");
        self.absorb_core(output.core);
    }
}

/// Audit of order 2005: a message that ends `Delivered` while its want
/// stands takes the want along.
#[test]
fn audit_a_delivered_message_leaves_no_want_for_a_later_announce() {
    let mut harness = Harness::new(false);
    let recipient = harness.knows_recipient_without_a_path();
    let id = harness.enqueue_to(recipient, b"delivered while a want stands");
    harness.step(250);
    harness.end_with(LxmfNodeEvent::Delivered { message_id: id });
    assert!(harness.router.outbound().is_empty());
    harness.announce_recipient();
    harness.step(250);
    assert_eq!(harness.node.link_count(), 0, "a link no message wants");
}

/// Audit of order 2005: the same for a message the remote rejected.
#[test]
fn audit_a_rejected_message_leaves_no_want_for_a_later_announce() {
    let mut harness = Harness::new(false);
    let recipient = harness.knows_recipient_without_a_path();
    let id = harness.enqueue_to(recipient, b"rejected while a want stands");
    harness.step(250);
    harness.end_with(LxmfNodeEvent::DeliveryFailed {
        message_id: id,
        reason: DeliveryFailure::Resource(ResourceError::RejectedByRemote),
    });
    assert!(harness.router.outbound().is_empty());
    harness.announce_recipient();
    harness.step(250);
    assert_eq!(harness.node.link_count(), 0, "a link no message wants");
}

/// Audit of order 2005, second auditor: an opportunistic message goes as a
/// single packet, so it does not inherit the want of a cancelled direct
/// message beside it.
#[test]
fn audit_a_cancelled_direct_message_beside_an_opportunistic_one_leaves_no_want() {
    let mut harness = Harness::new(false);
    let recipient = harness.knows_recipient_without_a_path();
    let direct = harness.enqueue_to(recipient, b"direct");
    harness.step(250);
    let opportunistic = harness.enqueue_as(recipient, b"short", DeliveryMethod::Opportunistic);
    harness.cancel(&direct);
    harness.end_with(LxmfNodeEvent::Delivered {
        message_id: opportunistic,
    });
    harness.announce_recipient();
    harness.step(250);
    assert_eq!(harness.node.link_count(), 0, "a link no message wants");
}

/// An opportunistic message too large for one packet goes over a link, so
/// it does keep the want.
#[test]
fn an_oversized_opportunistic_message_keeps_the_want() {
    let mut harness = Harness::new(false);
    let recipient = harness.knows_recipient_without_a_path();
    let direct = harness.enqueue_to(recipient, b"direct");
    harness.step(250);
    let _big = harness.enqueue_as(recipient, &[0x42; 2_000], DeliveryMethod::Opportunistic);
    harness.cancel(&direct);
    harness.announce_recipient();
    assert_eq!(harness.node.link_count(), 1, "the large message needs it");
}
