//! Handing a player off to another gateway while they move.

use super::*;

/// The fixture's demand for the `arena` session, which holds two players.
fn arena(login: &ClaimRequest) -> SessionDemand {
    SessionDemand { key: "arena".into(), ..login.demand.clone().unwrap() }
}

/// Logs a player in under `login`, reserves their move to the arena under `destination`, and hands them off to it.
async fn handed_off(fixture: &Fixture, control: &Control, login: &str, destination: &str) -> String {
    let player = uuid::Uuid::new_v4().to_string();
    let source = request(login, &player);
    let assignment = control.claim(source.clone()).await.unwrap();
    fixture.arrive(control, login).await;
    control.activate(assignment.claim.unwrap()).await.unwrap();
    let command = MoveRequest {
        operation_id: destination.into(),
        player_id: player.clone(),
        demand: arena(&source),
        source: None,
    };
    control.claim(control.move_player(command).unwrap()).await.unwrap();
    // A gateway that lost the reply asks again.
    for _ in 0..2 {
        control.hand_off(source.clone(), Some(destination)).await.unwrap();
    }
    player
}

/// A login of `player` into the arena, returning to `session` when it names one.
fn login(operation: &str, player: &str, session: &str) -> ClaimRequest {
    let request = request(operation, player);
    let deployment = if session.is_empty() { "" } else { "build" };
    ClaimRequest {
        proxy_id: "gateway-2".into(),
        demand: Some(arena(&request)),
        reconnect_session: session.into(),
        deployment: deployment.into(),
        ..request
    }
}

#[tokio::test]
async fn a_player_handed_off_while_moving_logs_in_to_the_destination_that_kept_their_place() {
    let mut fixture = Fixture::new();
    // The destination takes them even though its sessions take no reconnects.
    fixture.release.apps.get_mut("bridge").unwrap().sessions.get_mut("default").unwrap().reconnect = false;
    let control = fixture.control().await;
    let player = handed_off(&fixture, &control, "source", "move").await;
    let state = control.state().unwrap();
    let session = state.claims["move"].session.clone();
    assert!(state.claims["source"].phase == Phase::Released && state.claims["move"].phase == Phase::Released);
    assert!(!state.players.contains_key(&player) && control.in_use().unwrap());

    // Their place leaves room for one more, and a second newcomer doesn't get it.
    let newcomer = || uuid::Uuid::new_v4().to_string();
    control.claim(login("newcomer", &newcomer(), "")).await.unwrap();
    assert_eq!(control.state().unwrap().claims["newcomer"].session, session);
    assert!(matches!(control.claim(login("late", &newcomer(), "")).await, Err(Error::Capacity)));

    assert_eq!(control.reconnect(&player).unwrap().unwrap().session, session);
    control.claim(login("again", &player, &session)).await.unwrap();
    let state = control.state().unwrap();
    assert_eq!(state.claims["again"].session, session);
    assert_eq!(state.players[&player].current.as_deref(), Some("again"));
    let open = |claim: &&crate::state::Claim| claim.player == player && claim.phase != Phase::Released;
    assert_eq!(state.claims.values().filter(open).count(), 1);
    assert_eq!(crate::draining::occupied(&state, &session, None), 2);
    fixture.close().await;
}

#[tokio::test]
async fn a_destination_kept_for_a_player_who_does_not_come_back_is_freed() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let player = handed_off(&fixture, &control, "source", "move").await;
    let session = control.state().unwrap().claims["move"].session.clone();
    let hold = u64::try_from(crate::DESTINATION_HOLD.as_millis()).unwrap();
    control
        .update(|state| {
            state.claims.get_mut("move").unwrap().released_at_ms = Some(crate::now_ms() - hold);
            Ok(())
        })
        .unwrap();

    assert!(!control.in_use().unwrap());
    for index in 0..2 {
        let operation = format!("newcomer-{index}");
        control.claim(login(&operation, &uuid::Uuid::new_v4().to_string(), "")).await.unwrap();
        assert_eq!(control.state().unwrap().claims[&operation].session, session);
    }
    // Their later login is routed normally, not back to the session they left.
    assert!(control.reconnect(&player).unwrap().is_none());
    fixture.close().await;
}

#[tokio::test]
async fn a_player_whose_move_was_canceled_is_handed_off_to_the_session_they_are_in() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let player = uuid::Uuid::new_v4().to_string();
    let source = request("source", &player);
    let assignment = control.claim(source.clone()).await.unwrap();
    fixture.arrive(&control, "source").await;
    control.activate(assignment.claim.unwrap()).await.unwrap();
    let command =
        MoveRequest { operation_id: "move".into(), player_id: player.clone(), demand: arena(&source), source: None };
    let destination = control.move_player(command).unwrap();
    control.claim(destination.clone()).await.unwrap();
    control.cancel(destination).await.unwrap();

    control.hand_off(source, Some("move")).await.unwrap();
    let session = control.state().unwrap().claims["source"].session.clone();
    assert_eq!(control.reconnect(&player).unwrap().unwrap().session, session);
    fixture.close().await;
}
