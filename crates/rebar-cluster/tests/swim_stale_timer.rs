//! Regression: a suspect timer must not outlive the suspicion it was armed
//! for (TLA+ `NoStaleTimeoutDeath`, `specs/swim/Swim.tla`).
//!
//! The bug: `SwimService` applied a fresher gossip update about a locally
//! suspected peer to the membership list but left the `FailureDetector`
//! timer and failed-probe count armed. `check_suspect_timeouts` then marked
//! the peer Dead at its *current* incarnation whatever its state, so a peer
//! that had moved on to a fresher incarnation was still declared Dead (and
//! reported in `newly_dead`, which the runtime turns into `NodeDown`) when
//! the old timer expired.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use rebar_cluster::protocol::{Frame, MsgType};
use rebar_cluster::swim::{
    FailureDetector, GossipUpdate, Member, MembershipList, NodeState, SwimConfig, SwimService,
};
use serde::Serialize;

const SUSPECT_TIMEOUT: Duration = Duration::from_millis(100);

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// Suspicion needs two failed probes: the direct one plus one indirect.
fn config() -> SwimConfig {
    SwimConfig::builder()
        .suspect_timeout(SUSPECT_TIMEOUT)
        .indirect_probe_count(1)
        .build()
}

/// Wire mirror of the service's private envelope (same field and variant
/// order, same serde derive) so a test can deliver gossip from a third node.
#[derive(Serialize)]
struct Envelope {
    from: u64,
    from_addr: SocketAddr,
    seq: u64,
    kind: Kind,
    gossip: Vec<GossipUpdate>,
}

#[derive(Serialize)]
enum Kind {
    Ping,
}

/// Deliver `update` to `svc` piggybacked on a Ping from node 3.
fn gossip_from_third_node(svc: &SwimService, update: GossipUpdate) {
    let env = Envelope {
        from: 3,
        from_addr: addr(9403),
        seq: 1,
        kind: Kind::Ping,
        gossip: vec![update],
    };
    let frame = Frame {
        version: 1,
        msg_type: MsgType::Swim,
        request_id: 1,
        header: rmpv::Value::Nil,
        payload: rmpv::Value::Binary(rmp_serde::to_vec(&env).expect("envelope serializes")),
    };
    // A decoded Ping is answered with exactly one Ack; an undecodable frame
    // yields nothing, so wire-format drift cannot make these tests vacuous.
    assert_eq!(svc.handle_frame(&frame).len(), 1, "gossip frame accepted");
}

/// Node 1 suspects its only peer, node 2, after two unanswered probes, then
/// hears `update` about node 2 from node 3. Returns the service and the
/// instant node 2's suspect timer was armed.
fn suspect_node_2_then_gossip(update: GossipUpdate) -> (SwimService, Instant) {
    let svc = SwimService::new(1, addr(9401), config(), None);
    svc.add_seed(2, addr(9402));
    let t0 = Instant::now();
    let suspected_at = t0 + Duration::from_millis(20);
    for now in [t0, t0 + Duration::from_millis(10), suspected_at] {
        let _ = svc.tick(now);
    }
    assert_eq!(svc.state_of(2), Some(NodeState::Suspect));
    gossip_from_third_node(&svc, update);
    (svc, suspected_at)
}

#[test]
fn swim_fresher_alive_gossip_cancels_suspect_timer() {
    let (svc, suspected_at) = suspect_node_2_then_gossip(GossipUpdate::Alive {
        node_id: 2,
        addr: addr(9402),
        incarnation: 1,
        cert_hash: None,
    });
    assert_eq!(svc.state_of(2), Some(NodeState::Alive));

    // Past the old timeout. Node 2's outstanding probe also fails here: with
    // the failed-probe count reset by the fresher Alive, one miss is below
    // the suspicion threshold.
    let outcome = svc.tick(suspected_at + SUSPECT_TIMEOUT + Duration::from_millis(10));
    assert!(
        outcome.newly_dead.is_empty(),
        "stale suspect timer declared a refuted peer dead"
    );
    assert_eq!(svc.state_of(2), Some(NodeState::Alive));
}

#[test]
fn swim_fresher_suspect_gossip_cancels_older_suspect_timer() {
    let (svc, suspected_at) = suspect_node_2_then_gossip(GossipUpdate::Suspect {
        node_id: 2,
        addr: addr(9402),
        incarnation: 1,
    });
    assert_eq!(svc.state_of(2), Some(NodeState::Suspect));

    // The timer was armed for the incarnation-0 suspicion; it must not
    // declare incarnation 1 dead.
    let outcome = svc.tick(suspected_at + SUSPECT_TIMEOUT + Duration::from_millis(10));
    assert!(
        outcome.newly_dead.is_empty(),
        "timer armed at incarnation 0 declared incarnation 1 dead"
    );
    assert_eq!(svc.state_of(2), Some(NodeState::Suspect));
}

#[test]
fn swim_suspect_timeout_spares_member_no_longer_suspect() {
    let config = config();
    let mut members = MembershipList::new();
    members.add(Member::new(2, addr(9402)));
    let mut detector = FailureDetector::new();
    let t0 = Instant::now();
    detector.record_nack(&mut members, 2, &config, t0);
    detector.record_nack(&mut members, 2, &config, t0);
    assert_eq!(members.get(2).map(|m| m.state), Some(NodeState::Suspect));

    // Applied straight to the membership list, so the detector still holds
    // the timer armed at incarnation 0.
    assert!(
        members
            .apply_update(&GossipUpdate::Alive {
                node_id: 2,
                addr: addr(9402),
                incarnation: 1,
                cert_hash: None,
            })
            .is_none()
    );

    let dead = detector.check_suspect_timeouts(&mut members, &config, t0 + SUSPECT_TIMEOUT);
    assert!(dead.is_empty(), "stale timer declared an Alive member dead");
    assert_eq!(
        members.get(2).map(|m| (m.state, m.incarnation)),
        Some((NodeState::Alive, 1))
    );
    assert!(detector.suspect_timers().is_empty(), "stale timer dropped");
}
