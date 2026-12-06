use super::*;
use crate::{SeatRequest, seats::Topic};
use chunk_proto::sync::v1::Seat;
use prost::Message;

fn seating(operation: &str, players: &[&str]) -> SeatRequest {
    let players = players.iter().map(|player| Identity {
        player_id: (*player).into(),
        display_name: "player".into(),
        ..Identity::default()
    });
    SeatRequest {
        operation_id: operation.into(),
        deployment: String::new(),
        demand: demand("match"),
        players: players.collect(),
    }
}

fn demand(key: &str) -> SessionDemand {
    SessionDemand { key: key.into(), session_type: "bridge/default".into(), machine_profile: "local".into() }
}

fn players<const N: usize>() -> [String; N] {
    std::array::from_fn(|_| uuid::Uuid::new_v4().to_string())
}

fn phase(control: &Control, operation: &str) -> ClaimPhase {
    control.state().unwrap().claims[operation].phase.into()
}

/// Has the fake JVM report `operation`'s delivery in `phase`, and waits until control records `expected`.
async fn report(fixture: &Fixture, control: &Control, operation: &str, phase: JvmDeliveryPhase, expected: ClaimPhase) {
    fixture.runtime.bindings.lock().unwrap().get_mut(operation).unwrap().phase = phase;
    eventually(|| self::phase(control, operation) == expected).await;
}

/// The seats a seating's topic opens with, by operation ID.
fn seats(control: &Control, seating: &str) -> BTreeMap<String, Seat> {
    let (_, snapshot) = Topic::open(control, seating, None).unwrap();
    let entries = snapshot.upserts.into_iter().map(|entry| match entry.state {
        Some(wire::entry::State::Value(value)) => (entry.key, Seat::decode(&value[..]).unwrap()),
        _ => panic!("a snapshot holds values"),
    });
    entries.collect()
}

#[tokio::test]
async fn a_seating_reserves_every_seat_in_one_session_or_none() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let [first, second, third, logged_in] = players();
    control.claim(request("login", &logged_in)).await.unwrap();

    let owned = control.seat(&seating("operator:owned", &[&first, &logged_in])).await;
    assert!(matches!(owned, Err(Error::Invalid(crate::ALREADY_OWNED))), "{owned:?}");
    let crowded = control.seat(&seating("operator:crowded", &[&first, &second, &third])).await;
    assert!(matches!(crowded, Err(Error::Capacity)), "{crowded:?}");
    let state = control.state().unwrap();
    assert!(state.claims.values().all(|claim| claim.seating.is_none()));
    assert!(!state.players.contains_key(&first));

    let seated = control.seat(&seating("operator:match", &[&first, &second])).await.unwrap();
    let ticket = &seated.tickets[&first];
    assert_eq!(ticket.operation_id, "operator:match/0");
    assert_eq!((ticket.endpoint.as_str(), ticket.capability.len()), ("127.0.0.1:1", 32));
    assert!(ticket.expires_at_ms > crate::now_ms());
    assert_eq!(seated.tickets[&second].operation_id, "operator:match/1");
    let state = control.state().unwrap();
    let (one, two) = (&state.claims["operator:match/0"], &state.claims["operator:match/1"]);
    assert_eq!((&one.session, one.generation), (&two.session, two.generation));
    assert_eq!((one.session.as_str(), ClaimPhase::from(one.phase)), (seated.session.as_str(), ClaimPhase::Reserved));
    assert_eq!(state.players[&first].current.as_deref(), Some("operator:match/0"));

    assert_eq!(control.seat(&seating("operator:match", &[&first, &second])).await.unwrap(), seated);
    for changed in [&[second.as_str(), &first][..], &[&first]] {
        let retried = control.seat(&seating("operator:match", changed)).await;
        assert!(matches!(retried, Err(Error::Invalid(crate::OPERATION_CHANGED))), "{retried:?}");
    }
    let login = control.claim(request("second-login", &first)).await;
    assert!(matches!(login, Err(Error::Invalid(crate::ALREADY_OWNED))), "{login:?}");
    fixture.close().await;
}

#[tokio::test]
async fn a_seat_follows_its_hosts_reports_until_its_player_leaves() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let [player] = players();
    control.seat(&seating("operator:match", &[&player])).await.unwrap();
    let seat = "operator:match/0";
    let listed = seats(&control, "operator:match");
    assert!(listed[seat].prepared && listed[seat].phase() == wire::ClaimPhase::Reserved);
    assert_eq!(listed[seat].player_id, player);

    report(&fixture, &control, seat, JvmDeliveryPhase::Attached, ClaimPhase::Attached).await;
    report(&fixture, &control, seat, JvmDeliveryPhase::Arrived, ClaimPhase::Arrived).await;
    let listed = seats(&control, "operator:match");
    assert_eq!((listed[seat].phase(), listed[seat].expires_at_ms), (wire::ClaimPhase::Arrived, 0));
    let [(listed, online)] = super::players(&control).try_into().unwrap();
    assert_eq!((listed.as_str(), online.seating.as_str()), (player.as_str(), "operator:match"));

    report(&fixture, &control, seat, JvmDeliveryPhase::Closed, ClaimPhase::Released).await;
    assert!(seats(&control, "operator:match").is_empty());
    assert!(!control.state().unwrap().players.contains_key(&player));
    fixture.close().await;
}

#[tokio::test]
async fn a_seat_whose_player_has_not_arrived_by_its_deadline_is_released() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let [waiting, attached] = players();
    control.seat(&seating("operator:match", &[&waiting, &attached])).await.unwrap();
    report(&fixture, &control, "operator:match/1", JvmDeliveryPhase::Attached, ClaimPhase::Attached).await;
    control.reconcile_all().await.unwrap();
    assert_eq!(phase(&control, "operator:match/0"), ClaimPhase::Reserved);

    control
        .update(|state| {
            crate::state::modify(&mut state.claims, |_, _| true, |_, claim| claim.assigned_at_ms = Some(0));
            Ok(())
        })
        .unwrap();
    control.reconcile_all().await.unwrap();
    assert_eq!(phase(&control, "operator:match/0"), ClaimPhase::Released);
    assert_eq!(phase(&control, "operator:match/1"), ClaimPhase::Released);
    assert!(control.state().unwrap().players.is_empty());
    fixture.close().await;
}

#[tokio::test]
async fn an_arrived_seat_outlives_its_deadline_and_ignores_stale_reports_until_its_host_stops() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let [player] = players();
    control.seat(&seating("operator:match", &[&player])).await.unwrap();
    let seat = "operator:match/0";
    report(&fixture, &control, seat, JvmDeliveryPhase::Arrived, ClaimPhase::Arrived).await;
    control
        .update(|state| {
            crate::state::modify(&mut state.claims, |_, _| true, |_, claim| claim.assigned_at_ms = Some(0));
            Ok(())
        })
        .unwrap();
    control.reconcile_all().await.unwrap();
    assert_eq!(phase(&control, seat), ClaimPhase::Arrived);

    // The JVM reports the delivery closed under an earlier generation, as it would an older claim's.
    let claim = control.state().unwrap().claims[seat].clone();
    let host = control.state().unwrap().sessions[&claim.session].host.clone();
    let stream = control.jvms.stream(&host).unwrap();
    let earlier = wire::Position { epoch: claim.generation.epoch, revision: claim.generation.revision - 1 };
    let stale = wire::JvmDeliveryStatus {
        operation_id: seat.into(),
        generation: Some(earlier),
        phase: JvmDeliveryPhase::Closed.into(),
        capability: Vec::new(),
    };
    let report = wire::JvmReport { deliveries: vec![stale], ..wire::JvmReport::default() };
    control.report_jvm(&host, CREDENTIAL, &stream, &report).unwrap();
    assert_eq!(phase(&control, seat), ClaimPhase::Arrived);

    fixture.runtime.stopped.store(true, Ordering::Release);
    eventually(|| phase(&control, seat) == ClaimPhase::Released).await;
    assert!(control.state().unwrap().players.is_empty());
    fixture.close().await;
}

#[tokio::test]
async fn gateways_neither_see_nor_act_on_seats_and_seated_players_do_not_move() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let [player] = players();
    control.seat(&seating("operator:match", &[&player])).await.unwrap();
    let seat = "operator:match/0";
    report(&fixture, &control, seat, JvmDeliveryPhase::Arrived, ClaimPhase::Arrived).await;

    let (_, snapshot) = View::open(&control, "", None).unwrap();
    assert!(snapshot.upserts.is_empty());
    assert!(!control.holds_claim("", &player).unwrap());
    assert!(control.arrived_claim("", &player).is_err());
    let identity = control.state().unwrap().claims[seat].identity(seat);
    assert!(control.activate(identity).await.is_err());
    let moved = control.move_player(MoveRequest {
        operation_id: "move".into(),
        player_id: player.clone(),
        demand: demand("lobby"),
        source: None,
    });
    assert!(matches!(moved, Err(Error::Invalid(crate::SEATED))), "{moved:?}");

    assert!(control.unseat(seat).await.unwrap());
    assert_eq!(phase(&control, seat), ClaimPhase::Released);
    assert_eq!(fixture.runtime.withdrawals.load(Ordering::Acquire), 1);
    assert!(!control.unseat("operator:unknown/0").await.unwrap());
    fixture.close().await;
}

#[tokio::test]
async fn a_seating_retried_after_one_seat_was_forgotten_still_matches_its_original_request() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let [leaving, staying, other] = players();
    let original = seating("operator:match", &[&leaving, &staying]);
    let seated = control.seat(&original).await.unwrap();
    report(&fixture, &control, "operator:match/0", JvmDeliveryPhase::Closed, ClaimPhase::Released).await;
    control
        .update(|state| {
            state.claims.get_mut("operator:match/0").unwrap().released_at_ms = Some(0);
            Ok(())
        })
        .unwrap();
    control.reconcile_all().await.unwrap();
    assert!(control.state().unwrap().claims.contains_key("operator:match/0"));

    let moved = SeatRequest { demand: demand("arena"), ..original.clone() };
    for changed in [seating("operator:match", &[&other]), seating("operator:match", &[&other, &staying]), moved] {
        let retried = control.seat(&changed).await;
        assert!(matches!(retried, Err(Error::Invalid(crate::OPERATION_CHANGED))), "{retried:?}");
    }
    let retried = control.seat(&original).await.unwrap();
    assert_eq!((retried.session, retried.tickets.keys().collect::<Vec<_>>()), (seated.session, vec![&staying]));
    fixture.close().await;
}

#[tokio::test]
async fn a_player_arriving_after_their_seats_deadline_is_withdrawn_rather_than_admitted() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let [player] = players();
    control.seat(&seating("operator:match", &[&player])).await.unwrap();
    let seat = "operator:match/0";
    report(&fixture, &control, seat, JvmDeliveryPhase::Attached, ClaimPhase::Attached).await;
    control
        .update(|state| {
            state.claims.get_mut(seat).unwrap().assigned_at_ms = Some(0);
            Ok(())
        })
        .unwrap();

    let claim = control.state().unwrap().claims[seat].clone();
    let host = control.state().unwrap().sessions[&claim.session].host.clone();
    let stream = control.jvms.stream(&host).unwrap();
    let generation = wire::Position { epoch: claim.generation.epoch, revision: claim.generation.revision };
    let arrived = wire::JvmDeliveryStatus {
        operation_id: seat.into(),
        generation: Some(generation),
        phase: JvmDeliveryPhase::Arrived.into(),
        capability: Vec::new(),
    };
    let report = wire::JvmReport { deliveries: vec![arrived], ..wire::JvmReport::default() };
    control.report_jvm(&host, CREDENTIAL, &stream, &report).unwrap();
    assert_eq!(phase(&control, seat), ClaimPhase::Attached);

    control.reconcile_all().await.unwrap();
    assert_eq!(phase(&control, seat), ClaimPhase::Released);
    assert!(control.state().unwrap().players.is_empty());
    fixture.close().await;
}

#[tokio::test]
async fn a_seating_whose_session_closes_its_deliveries_while_control_prepares_them_is_retired() {
    let fixture = Fixture::new();
    fixture.runtime.stalled_preparation.store(true, Ordering::Release);
    let control = fixture.control().await;
    let [first, second] = players();
    let request = seating("operator:match", &[&first, &second]);
    let seating_call = tokio::spawn({
        let (control, request) = (control.clone(), request.clone());
        async move { control.seat(&request).await }
    });
    eventually(|| fixture.runtime.bindings.lock().unwrap().len() == 2).await;
    let session = control.state().unwrap().claims["operator:match/0"].session.clone();

    fixture.runtime.finish(&session, &["operator:match/0", "operator:match/1"]);
    let seated = seating_call.await.unwrap();
    assert!(matches!(seated, Err(Error::Invalid(crate::DESTINATION_RETIRED))), "{seated:?}");
    let retried = control.seat(&request).await;
    assert!(matches!(retried, Err(Error::Invalid(crate::DESTINATION_RETIRED))), "{retried:?}");
    fixture.close().await;
}

#[tokio::test]
async fn a_completed_seating_is_not_retired_by_its_session_retiring_later() {
    let fixture = Fixture::new();
    fixture.runtime.stalled_preparation.store(true, Ordering::Release);
    let control = fixture.control().await;
    let [rejected, kept] = players();
    let request = seating("operator:match", &[&rejected, &kept]);
    let seating_call = tokio::spawn({
        let (control, request) = (control.clone(), request.clone());
        async move { control.seat(&request).await }
    });
    eventually(|| fixture.runtime.bindings.lock().unwrap().len() == 2).await;
    fixture.runtime.bindings.lock().unwrap().get_mut("operator:match/0").unwrap().phase = JvmDeliveryPhase::Closed;
    fixture.runtime.stalled_preparation.store(false, Ordering::Release);
    let seated = seating_call.await.unwrap().unwrap();
    assert_eq!(seated.tickets.keys().collect::<Vec<_>>(), vec![&kept]);

    control
        .update(|state| {
            crate::state::modify(&mut state.sessions, |_, _| true, |_, session| session.retired = true);
            Ok(())
        })
        .unwrap();
    assert_eq!(control.seat(&request).await.unwrap(), seated);
    fixture.close().await;
}

#[tokio::test]
async fn a_gateway_activating_after_its_claims_deadline_is_refused_and_the_claim_expires() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let [player] = players();
    let identity = control.claim(request("login", &player)).await.unwrap().claim.unwrap();
    control
        .update(|state| {
            state.claims.get_mut("login").unwrap().assigned_at_ms = Some(0);
            Ok(())
        })
        .unwrap();

    let activated = control.activate(identity).await;
    assert!(matches!(activated, Err(Error::Invalid("stale activation"))), "{activated:?}");
    assert!(!control.state().unwrap().claims["login"].activated);
    control.reconcile_all().await.unwrap();
    assert_eq!(phase(&control, "login"), ClaimPhase::Released);
    fixture.close().await;
}
