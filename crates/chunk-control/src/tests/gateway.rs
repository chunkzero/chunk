use super::*;
use crate::{Generation, gateway::Topic, state::Claim};
use chunk_proto::sync::v1::{GatewayClaim, Update, entry::State};
use prost::Message;

/// Commits a reserved claim for each of `operations`, held through `gateway`.
fn add(control: &Control, gateway: &str, operations: impl IntoIterator<Item = String>) {
    control
        .update(|state| {
            for operation in operations {
                let claim = Claim {
                    request: request(&operation, &operation).encode_to_vec(),
                    player: operation.clone(),
                    proxy: gateway.into(),
                    seating: None,
                    membership: Generation::PENDING,
                    generation: Generation::PENDING,
                    session: String::new(),
                    phase: Phase::Reserved,
                    assignment: None,
                    activated: false,
                    created_at_ms: 0,
                    assigned_at_ms: None,
                    released_at_ms: None,
                    roster: None,
                    canceled: false,
                    settled: false,
                    withdrawal: None,
                };
                state.claims.insert(operation, claim);
            }
            Ok(())
        })
        .unwrap();
}

fn keys(update: &Update) -> Vec<&str> {
    update.upserts.iter().map(|entry| entry.key.as_str()).collect()
}

fn cursor(update: &Update) -> Generation {
    let position = update.position.unwrap();
    Generation { epoch: position.epoch, revision: position.revision }
}

/// Control with no capacity executor or JVM, so only the test commits.
fn bare(fixture: &Fixture) -> Arc<Control> {
    open(&fixture.directory.path().join("control.sqlite"), fixture.release.clone(), fixture.host.clone()).unwrap()
}

#[tokio::test]
async fn resuming_inside_retained_history_sends_only_changes_and_a_snapshot_beyond_it() {
    let fixture = Fixture::new();
    let control = bare(&fixture);
    add(&control, "gateway", ["kept".into(), "released".into()]);
    let (_, first) = Topic::open(&control, "gateway", None).unwrap();
    assert!(first.snapshot);
    assert_eq!(keys(&first), ["kept", "released"]);

    control
        .update(|state| {
            state.claims.get_mut("released").unwrap().phase = Phase::Released;
            Ok(())
        })
        .unwrap();
    add(&control, "gateway", ["joined".into()]);
    add(&control, "other", ["foreign".into()]);
    let (_, resumed) = Topic::open(&control, "gateway", Some(cursor(&first))).unwrap();
    assert!(!resumed.snapshot);
    assert_eq!(keys(&resumed), ["joined"]);
    assert_eq!(resumed.removed, ["released"]);
    assert_eq!(cursor(&resumed), control.state().unwrap().position());

    // One commit touching more claims than the feed retains leaves the earlier position behind.
    add(&control, "other", (0..4097).map(|index| format!("foreign-{index}")));
    let (_, gap) = Topic::open(&control, "gateway", Some(cursor(&resumed))).unwrap();
    assert!(gap.snapshot);
    assert_eq!(keys(&gap), ["joined", "kept"]);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_update_carries_the_state_at_its_position_while_commits_race() {
    const CLAIMS: usize = 200;
    let fixture = Fixture::new();
    let control = bare(&fixture);
    let mut positions = control.subscribe();
    let (mut topic, first) = Topic::open(&control, "gateway", None).unwrap();
    let writer = std::thread::spawn({
        let control = control.clone();
        move || (0..CLAIMS).for_each(|index| add(&control, "gateway", [format!("claim-{index}")]))
    });
    let (mut last, mut received) = (cursor(&first), 0);
    while received < CLAIMS {
        positions.borrow_and_update();
        if let Some(update) = topic.next(&control).unwrap() {
            let position = cursor(&update);
            assert!(position >= last, "positions never decrease");
            for entry in &update.upserts {
                let Some(State::Value(value)) = &entry.state else { panic!("a value") };
                let generation = GatewayClaim::decode(&value[..]).unwrap().generation.unwrap();
                assert!(generation.revision <= position.revision, "a value from after the update's position");
            }
            (last, received) = (position, received + update.upserts.len());
        }
        if received < CLAIMS {
            tokio::time::timeout(Duration::from_secs(5), positions.changed()).await.unwrap().unwrap();
        }
    }
    writer.join().unwrap();
    assert_eq!(last, control.state().unwrap().position());
    fixture.close().await;
}

/// Logs `player` in through `gateway` under `operation` and waits until the player arrived.
async fn arrived(fixture: &Fixture, control: &Control, gateway: &str, operation: &str, player: &str) -> ClaimRequest {
    let request = ClaimRequest {
        proxy_id: gateway.into(),
        connection_id: format!("{gateway}/{operation}"),
        ..request(operation, player)
    };
    let assignment = control.claim(request.clone()).await.unwrap();
    fixture.arrive(control, operation).await;
    control.activate(assignment.claim.unwrap()).await.unwrap();
    request
}

/// `operation`'s claim as its gateway's topic shows it.
fn watched(control: &Control, gateway: &str, operation: &str) -> Option<crate::gateway::Watched> {
    let (_, snapshot) = View::open(control, gateway, None).unwrap();
    snapshot.upserts.into_iter().find(|(key, _)| key == operation).map(|(_, claim)| claim)
}

#[tokio::test]
async fn a_newer_login_on_another_gateway_displaces_the_older_one() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let player = uuid::Uuid::new_v4().to_string();
    let first = arrived(&fixture, &control, "gateway-1", "first", &player).await;
    let demand = first.demand.clone().unwrap();
    let move_request = MoveRequest { operation_id: "move".into(), player_id: player.clone(), demand, source: None };
    control.move_player(move_request).unwrap();
    assert!(pending_move(&control, &first).is_some());

    fixture.runtime.stalled_withdrawal.store(true, Ordering::Release);
    let second = ClaimRequest {
        proxy_id: "gateway-2".into(),
        connection_id: "gateway-2/second".into(),
        ..request("second", &player)
    };
    for _ in 0..2 {
        let displacing = control.claim(second.clone()).await;
        assert!(matches!(displacing, Err(Error::Invalid(crate::DISPLACING))), "{displacing:?}");
    }
    // The older gateway sees its claim withdrawing for a newer login, without its move.
    let older = watched(&control, "gateway-1", "first").unwrap();
    assert!(older.displaced && older.phase == Phase::Withdrawing && older.pending_move.is_none());
    assert!(control.state().unwrap().moves["move"].canceled);
    assert!(!control.state().unwrap().claims.contains_key("second"));

    // Once the JVM dropped the player, the retry under the same operation ID takes them over.
    fixture.runtime.bindings.lock().unwrap().get_mut("first").unwrap().phase = JvmDeliveryPhase::Closed;
    eventually(|| control.state().unwrap().claims["first"].phase == Phase::Released).await;
    assert!(watched(&control, "gateway-1", "first").is_none());
    control.claim(second.clone()).await.unwrap();
    let state = control.state().unwrap();
    assert_eq!(state.players[&player].current.as_deref(), Some("second"));
    assert!(watched(&control, "gateway-2", "second").is_some_and(|claim| !claim.displaced));
    fixture.close().await;
}

#[tokio::test]
async fn a_player_handed_off_returns_to_their_session_within_the_grace() {
    let fixture = Fixture::new();
    let control = fixture.control().await;
    let (handed, left) = (uuid::Uuid::new_v4().to_string(), uuid::Uuid::new_v4().to_string());
    let first = arrived(&fixture, &control, "gateway-1", "first", &handed).await;
    let other = arrived(&fixture, &control, "gateway-1", "other", &left).await;
    let session = control.state().unwrap().claims["first"].session.clone();
    control.hand_off(first, None).await.unwrap();
    control.cancel(other).await.unwrap();

    // Only the player handed off returns, though the release isn't draining.
    assert!(control.reconnect(&left).unwrap().is_none());
    let reservation = control.reconnect(&handed).unwrap().unwrap();
    assert_eq!((reservation.session.as_str(), reservation.deployment.as_str()), (session.as_str(), "build"));
    let again = ClaimRequest {
        proxy_id: "gateway-2".into(),
        reconnect_session: session.clone(),
        deployment: "build".into(),
        ..request("again", &handed)
    };
    control.claim(again).await.unwrap();
    assert_eq!(control.state().unwrap().claims["again"].session, session);
    fixture.close().await;
}
