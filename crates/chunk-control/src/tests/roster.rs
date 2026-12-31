use super::*;
use crate::{RosterMember, RosterMove};
use chunk_proto::control::v1::ClaimIdentity;

/// Sessions of capacity 4 in a declared lobby, and one `arena` session at most.
fn fixture() -> Fixture {
    let mut fixture = Fixture::new();
    let app: chunk_contract::AppArtifact = serde_json::from_value(serde_json::json!({"id":"bridge","jar":"app.jar",
        "sha256":"artifact","java_version":25,"sessions":{"default":{"machine_profile":"local","capacity":4}}}))
    .unwrap();
    fixture.release.apps.insert("bridge".into(), app);
    fixture.release.session_types.get_mut("bridge/default").unwrap().capacity = 4;
    fixture.release.max_processes = 4;
    fixture.release.contracts.destinations = Some(
        serde_json::from_value(serde_json::json!({"version":1,"entries":{"apps/bridge/destinations/arena":{
            "destination":{"key":"arena","session_type":"bridge/default","machine_profile":"local"},
            "overflow":"reject","empty_timeout_seconds":60},"apps/bridge/destinations/lobby":{
            "destination":{"key":"lobby","session_type":"bridge/default","machine_profile":"local"},
            "overflow":"replicate","empty_timeout_seconds":60}}}))
        .unwrap(),
    );
    fixture
}

fn arena() -> SessionDemand {
    SessionDemand { key: "arena".into(), session_type: "bridge/default".into(), machine_profile: "local".into() }
}

/// Logs a player into the lobby and returns its arrived claim.
async fn arrive(fixture: &Fixture, control: &Arc<Control>, operation: &str) -> (String, ClaimIdentity) {
    let player = uuid::Uuid::new_v4().to_string();
    let assignment = control.claim(request(operation, &player)).await.unwrap();
    fixture.arrive(control, operation).await;
    control.activate(assignment.claim.clone().unwrap()).await.unwrap();
    (player, assignment.claim.unwrap())
}

fn roster(operation: &str, version: u64, members: &[(String, ClaimIdentity)]) -> RosterMove {
    let members = members
        .iter()
        .map(|(player, source)| RosterMember {
            operation_id: format!("{operation}/{}", source.operation_id),
            player_id: player.clone(),
            expected_source: source.clone(),
            expected_connection_id: format!("connection-{}", source.operation_id),
        })
        .collect();
    RosterMove { operation_id: operation.into(), version, demand: arena(), members }
}

#[tokio::test]
async fn simultaneous_group_and_single_demand_never_split_a_roster_or_overfill_a_destination() {
    let fixture = fixture();
    let control = fixture.control().await;
    let mut players = Vec::new();
    for index in 0..6 {
        players.push(arrive(&fixture, &control, &format!("lobby-{index}")).await);
    }
    let group = roster("party", 1, &players[..3]);
    let mut tasks = tokio::task::JoinSet::new();
    let party = control.clone();
    tasks.spawn(async move { party.move_roster(&group).map(|_| ()) });
    for (player, source) in players[3..].iter().cloned() {
        let control = control.clone();
        tasks.spawn(async move {
            let destination = control.move_player(MoveRequest {
                operation_id: format!("solo/{}", source.operation_id),
                player_id: player,
                demand: arena(),
                source: None,
            })?;
            control.claim(destination).await.map(|_| ())
        });
    }
    while let Some(result) = tasks.join_next().await {
        assert!(matches!(
            result.unwrap(),
            Ok(()) | Err(Error::Capacity | Error::Refused(chunk_contract::MoveRefusal::Full))
        ));
    }
    let state = control.state().unwrap();
    let arena: Vec<_> =
        state.claims.iter().filter(|(_, claim)| state.sessions[&claim.session].demand_key == "arena").collect();
    assert!(arena.len() <= 4);
    let members: Vec<_> = arena.iter().filter(|(_, claim)| claim.roster.is_some()).collect();
    assert!(members.is_empty() || (members.len() == 3 && state.rosters.contains_key("party")));
    assert!(members.iter().all(|(_, claim)| claim.session == members[0].1.session));
    assert_eq!(state.players.len(), 6);
    for (player, source) in &players {
        let owner = &state.players[player];
        assert_eq!(owner.current.as_ref(), Some(&source.operation_id));
        assert_eq!(
            state.claims.values().filter(|claim| claim.player == *player && claim.phase != Phase::Released).count(),
            1 + usize::from(owner.pending.is_some())
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn a_roster_is_reserved_and_admitted_whole_or_fails_whole() {
    let fixture = fixture();
    let control = fixture.control().await;
    let (first, second, third) = (
        arrive(&fixture, &control, "a").await,
        arrive(&fixture, &control, "b").await,
        arrive(&fixture, &control, "c").await,
    );
    let mut outdated = roster("stale", 1, &[first.clone(), second.clone()]);
    outdated.members[1].expected_source.delivery_generation += 1;
    assert!(control.move_roster(&outdated).is_err());
    // A member operation `claim()` would reject must not reserve capacity.
    let mut oversized = roster("oversized", 1, &[first.clone(), second.clone()]);
    oversized.members[1].operation_id = "x".repeat(129);
    assert!(control.move_roster(&oversized).is_err());
    let state = control.state().unwrap();
    assert!(state.rosters.is_empty() && state.moves.is_empty() && state.players.values().all(|p| p.pending.is_none()));

    let pair = roster("pair", 1, &[first.clone(), second.clone()]);
    let destinations = control.move_roster(&pair).unwrap();
    assert_eq!(control.move_roster(&pair).unwrap(), destinations);
    assert!(
        control.move_roster(&RosterMove { version: 2, ..roster("pair", 1, &[first.clone(), second.clone()]) }).is_err()
    );
    let mut reconnected = roster("pair", 1, &[first.clone(), second.clone()]);
    reconnected.members[1].expected_connection_id = "connection-other".into();
    assert!(control.move_roster(&reconnected).is_err());
    let mut activations = Vec::new();
    for (destination, (player, source)) in destinations.iter().zip([&first, &second]) {
        let prepared = control.claim(destination.clone()).await.unwrap();
        control.cancel(request(&source.operation_id, player)).await.unwrap();
        activations.push(prepared.claim.unwrap());
    }
    // A gateway's activation reports this failure as waiting, and it retries until the group is complete.
    let waiting = control.activate(activations[0].clone()).await.unwrap_err();
    assert!(matches!(waiting, Error::Unresolved(crate::ROSTER_WAITING)), "{waiting}");
    assert!(
        control.state().unwrap().claims.values().filter(|claim| claim.roster.is_some()).all(|claim| !claim.activated)
    );
    control.activate(activations[1].clone()).await.unwrap();
    control.activate(activations[0].clone()).await.unwrap();
    assert!(control.state().unwrap().rosters["pair"].admitted);

    let fourth = arrive(&fixture, &control, "d").await;
    let group = roster("group", 1, &[third.clone(), fourth.clone()]);
    let destinations = control.move_roster(&group).unwrap();
    control.cancel(destinations[1].clone()).await.unwrap();
    let prepared = control.claim(destinations[0].clone()).await;
    assert!(prepared.is_err());
    control.reconcile_all().await.unwrap();
    let state = control.state().unwrap();
    assert!(state.claims[&destinations[0].operation_id].phase == Phase::Released);
    assert_eq!(state.players[&third.0].current.as_ref(), Some(&third.1.operation_id));
    assert!(state.players[&third.0].pending.is_none());
    let failure = &state.moves[&destinations[0].operation_id].failure;
    assert_eq!(failure.as_ref().unwrap().reason, "roster member left");
    fixture.close().await;
}

#[tokio::test]
async fn a_roster_member_past_its_deadline_keeps_the_roster_from_being_admitted() {
    let fixture = fixture();
    let control = fixture.control().await;
    let (first, second) = (arrive(&fixture, &control, "a").await, arrive(&fixture, &control, "b").await);
    let destinations = control.move_roster(&roster("pair", 1, &[first.clone(), second.clone()])).unwrap();
    let mut activations = Vec::new();
    for (destination, (player, source)) in destinations.iter().zip([&first, &second]) {
        let prepared = control.claim(destination.clone()).await.unwrap();
        control.cancel(request(&source.operation_id, player)).await.unwrap();
        activations.push(prepared.claim.unwrap());
    }
    let waiting = control.activate(activations[0].clone()).await.unwrap_err();
    assert!(matches!(waiting, Error::Unresolved(crate::ROSTER_WAITING)), "{waiting}");
    control
        .update(|state| {
            state.claims.get_mut(&activations[0].operation_id).unwrap().assigned_at_ms = Some(0);
            Ok(())
        })
        .unwrap();

    let refused = control.activate(activations[1].clone()).await.unwrap_err();
    assert!(matches!(refused, Error::Invalid("roster incomplete")), "{refused}");
    let state = control.state().unwrap();
    assert!(!state.rosters["pair"].admitted);
    assert!(state.claims.values().filter(|claim| claim.roster.is_some()).all(|claim| !claim.activated));
    fixture.close().await;
}

#[tokio::test]
async fn new_rosters_reject_terminal_member_operations_without_changing_state() {
    let mut outcomes = Vec::new();
    for (case, prepare, fail) in
        [("prepared then canceled", true, false), ("canceled before preparation", false, false), ("failed", true, true)]
    {
        let fixture = fixture();
        let control = fixture.control().await;
        let members = [arrive(&fixture, &control, "a").await, arrive(&fixture, &control, "b").await];
        // Reserve the fresh member first to exercise rollback of the whole roster.
        let group = roster("party", 1, &members);
        let member = &group.members[1];
        let destination = control
            .move_player(MoveRequest {
                operation_id: member.operation_id.clone(),
                player_id: member.player_id.clone(),
                demand: group.demand.clone(),
                source: Some(MoveSource {
                    claim: member.expected_source.clone(),
                    connection_id: member.expected_connection_id.clone(),
                }),
            })
            .unwrap();
        if prepare {
            control.claim(destination.clone()).await.unwrap();
        }
        if fail {
            control.abandon_move(destination, "destination preparation failed".into()).await.unwrap();
            control.reconcile_all().await.unwrap();
        } else {
            control.cancel(destination).await.unwrap();
        }
        let before = control.state().unwrap();
        if prepare {
            let old_claim = &before.claims[&member.operation_id];
            assert!(old_claim.phase == Phase::Released && old_claim.assignment.is_some(), "{case}");
        } else {
            assert!(!before.claims.contains_key(&member.operation_id));
            assert!(before.moves[&member.operation_id].canceled);
        }
        assert_eq!(before.moves[&member.operation_id].failure.is_some(), fail);
        let result = control.move_roster(&group);
        outcomes.push((case, result, before, control.state().unwrap()));
        fixture.close().await;
    }
    for (case, result, before, after) in outcomes {
        assert!(result.is_err(), "{case}: new roster must reject a terminal member operation");
        assert!(after.rosters.is_empty(), "{case}: roster was inserted");
        assert!(!after.claims.contains_key("party/a"), "{case}: fresh member claim was inserted");
        assert!(after.claims.get("party/b") == before.claims.get("party/b"), "{case}: old claim was overwritten");
        assert!(after.claims == before.claims, "{case}: claims changed");
        assert!(after.moves == before.moves, "{case}: move intents changed");
        assert!(after.players == before.players, "{case}: player ownership changed");
        assert!(after.sessions == before.sessions, "{case}: sessions changed");
        assert!(after.hosts == before.hosts, "{case}: hosts changed");
        assert_eq!(after.position(), before.position(), "{case}: state was committed");
    }
}

#[tokio::test]
async fn canceling_a_roster_before_preparation_releases_its_reservations() {
    let fixture = fixture();
    let control = fixture.control().await;
    let members = [arrive(&fixture, &control, "a").await, arrive(&fixture, &control, "b").await];
    let destinations = control.move_roster(&roster("party", 1, &members)).unwrap();
    control.cancel_roster("party").unwrap();
    control.reconcile_all().await.unwrap();
    let state = control.state().unwrap();
    for (destination, (player, source)) in destinations.iter().zip(&members) {
        assert!(state.claims[&destination.operation_id].phase == Phase::Released);
        assert_eq!(state.players[player].current.as_ref(), Some(&source.operation_id));
        assert!(state.players[player].pending.is_none());
    }
    fixture.close().await;
}

#[tokio::test]
async fn moves_to_undeclared_destinations_are_unknown() {
    let fixture = fixture();
    let control = fixture.control().await;
    let (player_id, _) = arrive(&fixture, &control, "lobby-0").await;
    let demand = SessionDemand { key: "arena-typo".into(), ..arena() };
    let moved = control.move_player(MoveRequest { operation_id: "typo".into(), player_id, demand, source: None });
    assert!(matches!(moved, Err(Error::Refused(chunk_contract::MoveRefusal::UnknownDestination))), "{moved:?}");
    fixture.close().await;
}

#[tokio::test]
async fn members_of_a_roster_whose_session_retires_are_told_so_rather_than_that_their_move_was_abandoned() {
    let fixture = fixture();
    let control = fixture.control().await;
    let members = [arrive(&fixture, &control, "a").await, arrive(&fixture, &control, "b").await];
    let destinations = control.move_roster(&roster("party", 1, &members)).unwrap();
    let mut activations = Vec::new();
    for (destination, (player, source)) in destinations.iter().zip(&members) {
        let prepared = control.claim(destination.clone()).await.unwrap();
        control.cancel(request(&source.operation_id, player)).await.unwrap();
        activations.push(prepared.claim.unwrap());
    }
    let (first, second) = (&destinations[0].operation_id, &destinations[1].operation_id);
    let session = control.state().unwrap().claims[first].session.clone();
    assert_eq!(control.state().unwrap().claims[second].session, session);

    // The first member's claim releasing fails the second member's move.
    fixture.runtime.finish(&session, &[first]);
    eventually(|| control.state().unwrap().moves[second].failure.is_some()).await;
    assert_eq!(control.state().unwrap().moves[second].failure.as_ref().unwrap().reason, "roster member left");
    for activation in activations {
        let result = control.activate(activation).await;
        assert!(matches!(result, Err(Error::Invalid(crate::DESTINATION_RETIRED))), "{result:?}");
    }
    fixture.close().await;
}

#[tokio::test]
async fn members_handed_off_to_another_gateway_go_to_the_roster_session_with_the_others() {
    let fixture = fixture();
    let control = fixture.control().await;
    let mut members = Vec::new();
    for operation in ["a", "b", "c"] {
        members.push(arrive(&fixture, &control, operation).await);
    }
    let destinations = control.move_roster(&roster("party", 1, &members)).unwrap();
    let mut activations = Vec::new();
    for destination in &destinations {
        activations.push(control.claim(destination.clone()).await.unwrap().claim.unwrap());
    }
    let hand_off = |index: usize| {
        let (player, source) = &members[index];
        control.hand_off(request(&source.operation_id, player), Some(destinations[index].operation_id.as_str()))
    };

    // The member who stays on this gateway waits for the rest, whether they activate or are handed off.
    hand_off(0).await.unwrap();
    control.cancel(request("b", &members[1].0)).await.unwrap();
    let waiting = control.activate(activations[1].clone()).await.unwrap_err();
    assert!(matches!(waiting, Error::Unresolved(crate::ROSTER_WAITING)), "{waiting}");
    hand_off(2).await.unwrap();
    control.activate(activations[1].clone()).await.unwrap();

    let state = control.state().unwrap();
    assert!(state.rosters["party"].admitted && state.moves.values().all(|intent| intent.failure.is_none()));
    let session = &state.claims[&destinations[1].operation_id].session;
    for index in [0, 2] {
        assert_eq!(&control.reconnect(&members[index].0).unwrap().unwrap().session, session);
    }
    fixture.close().await;
}
