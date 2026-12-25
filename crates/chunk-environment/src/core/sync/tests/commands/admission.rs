//! Commands that wait for the backend: for its action capacity, or while it's busy.

use super::*;
use chunk_backend::{ActionHandle, Backend, Call, CommandIdentity, SendBudget, SendCharge};
use tonic::transport::Endpoint;

/// What a `say big` outcome holds at least: its error, cut at 64 KiB.
const BIG: usize = 64 * 1024;
/// What the message `say pending` leaves pending holds at least: 4,096 three-byte characters.
const LINE: usize = 12 * 1024;

/// Holds all 24 live actions for a second without writing, so a command started meanwhile waits for admission and
/// none of their commits is pending when it's admitted.
async fn hold(backend: &Backend) -> Vec<ActionHandle> {
    let mut holds = Vec::new();
    for _ in 0..24 {
        let id = backend.allocate_action_id().await.unwrap();
        holds.push(backend.start_action(id, cli_call("nap", serde_json::json!(0))).await.unwrap());
    }
    holds
}

/// Holds the backend with a suggestion query, which runs on its environment thread, that spins until its execution
/// limit, for a second.
async fn busy(gateway: &Gateway) -> JoinHandle<bool> {
    let spin = tokio::spawn({
        let gateway = gateway.clone();
        let arguments =
            SuggestArguments { command_id: SAY.into(), query: "choices".into(), input: "say spin".into(), cursor: 8 };
        async move { matches!(gateway.call("", "minecraft:suggest", &arguments).await.outcome, Some(Outcome::Error(_))) }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    spin
}

fn cli_call(function: &str, arguments: serde_json::Value) -> Call {
    Call {
        deployment: chunk_backend::DeploymentId::new("test").unwrap(),
        function: function.into(),
        arguments: arguments.into(),
        caller: serde_json::json!({"kind": "cli"}).into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_starts_beyond_four_waiting_for_admission_get_unavailable() {
    let arrived = arrived().await;
    let gateway = &arrived.gateway;
    // These hold all 24 live actions for a second, so the next start waits for admission.
    let holds: Vec<_> = (0..24)
        .map(|_| {
            let gateway = gateway.clone();
            tokio::spawn(
                async move { decoded::<CommandStarted>(&gateway.say(&gateway.prepare().await, "say hold").await) },
            )
        })
        .collect();
    for hold in holds {
        hold.await.unwrap();
    }
    let operation = gateway.prepare().await;
    let starts: Vec<_> = (0..6)
        .map(|_| {
            let (gateway, operation) = (gateway.clone(), operation.clone());
            tokio::spawn(async move { gateway.say(&operation, "say wait").await })
        })
        .collect();
    let mut unavailable = 0;
    for start in starts {
        let response = start.await.unwrap();
        if !matches!(response.outcome, Some(Outcome::Result(_))) {
            assert_eq!(code(&response), Code::Unavailable);
            unavailable += 1;
        }
    }
    assert_eq!(unavailable, 1);
    arrived.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_of_commands_beyond_sixteen_all_run() {
    let arrived = arrived().await;
    let runs: Vec<_> = (0..24)
        .map(|_| {
            let gateway = arrived.gateway.clone();
            tokio::spawn(async move { returned(&gateway.run("say wait").await).to_vec() })
        })
        .collect();
    for run in runs {
        assert_eq!(run.await.unwrap(), b"null");
    }
    arrived.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn core_stopping_while_a_command_waits_for_admission_never_starts_it() {
    let arrived = arrived().await;
    let (gateway, backend) = (arrived.gateway.clone(), arrived.fixture.backend.clone());
    let holds = hold(&backend).await;
    let operation = gateway.prepare().await;
    let start = tokio::spawn({
        let (gateway, operation) = (gateway.clone(), operation.clone());
        async move { gateway.say(&operation, "say write").await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    arrived.fixture.stop.cancel();
    assert_eq!(code(&start.await.unwrap()), Code::Unavailable);

    for mut hold in holds {
        hold.outcome().await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let id = operation.strip_prefix("prep:").unwrap().parse().unwrap();
    let identity = backend.command_identity(id, &arrived.fixture.gateway, None).await.unwrap();
    assert!(matches!(identity, CommandIdentity::Unused), "the command started: {identity:?}");
    assert_eq!(&*backend.query(cli_call("get", serde_json::Value::Null)).await.unwrap().json, "0");
    arrived.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_subscription_while_its_command_waits_for_admission_never_starts_it() {
    let arrived = arrived().await;
    let (gateway, backend) = (arrived.gateway.clone(), arrived.fixture.backend.clone());
    let holds = hold(&backend).await;
    let operation = gateway.prepare().await;
    let topic = gateway.follow(&operation).await;
    let start = tokio::spawn({
        let (gateway, operation) = (gateway.clone(), operation.clone());
        async move { gateway.say(&operation, "say write").await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(topic);
    assert_eq!(code(&start.await.unwrap()), Code::Stopped);

    for mut hold in holds {
        hold.outcome().await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let id = operation.strip_prefix("prep:").unwrap().parse().unwrap();
    let identity = backend.command_identity(id, &arrived.fixture.gateway, None).await.unwrap();
    assert!(matches!(identity, CommandIdentity::Unused), "the command started: {identity:?}");
    assert_eq!(&*backend.query(cli_call("get", serde_json::Value::Null)).await.unwrap().json, "0");
    assert_eq!(code(&gateway.say(&operation, "say write").await), Code::Stopped);
    arrived.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_start_is_charged_for_its_payload_before_it_waits_for_the_backend() {
    let arrived = arrived().await;
    let (gateway, backend) = (arrived.gateway.clone(), arrived.fixture.backend.clone());
    let operation = gateway.prepare().await;
    let spin = busy(&arrived.gateway).await;
    let idle = backend.request_bytes();
    let input = format!("say {}", "x".repeat(512 * 1024));
    let start = tokio::spawn(async move { gateway.say(&operation, &input).await });
    until(|| backend.request_bytes() >= idle + 512 * 1024).await;
    assert!(!spin.is_finished(), "the start was charged only once the backend was free");
    assert!(backend.request_bytes() < idle + 2 * 512 * 1024, "the start was charged twice");
    start.await.unwrap();
    assert!(spin.await.unwrap());
    arrived.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscription_from_a_superseded_gateway_stream_never_displaces_the_current_one() {
    let arrived = arrived().await;
    let (stale, backend) = (arrived.gateway.clone(), arrived.fixture.backend.clone());
    let holds = hold(&backend).await;
    let operation = stale.prepare().await;
    let start = tokio::spawn({
        let (gateway, operation) = (stale.clone(), operation.clone());
        async move { gateway.say(&operation, "say wait").await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let superseded = tokio::spawn({
        let operation = operation.clone();
        async move {
            let mut topic = stale.follow(&operation).await;
            assert!(next(&mut topic).await.upserts.is_empty()); // The reservation holds.
            next(&mut topic).await
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (_updates, current) = Gateway::follow_own(&arrived.fixture, arrived.gateway.credential.clone(), "proxy").await;
    let following = tokio::spawn({
        let (current, operation) = (current.clone(), operation.clone());
        async move { current.follow(&operation).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(holds);

    decoded::<CommandStarted>(&start.await.unwrap());
    assert_eq!(failure(&superseded.await.unwrap()), Some(Code::Stopped));
    assert_eq!(returned(&outcome(&mut following.await.unwrap()).await), b"null");
    arrived.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_suggestion_is_charged_for_its_input_before_it_waits_for_the_backend() {
    let arrived = arrived().await;
    let (gateway, backend) = (arrived.gateway.clone(), arrived.fixture.backend.clone());
    let spin = busy(&arrived.gateway).await;
    let idle = backend.request_bytes();
    let input = format!("say {}", "x".repeat(512 * 1024));
    let arguments = SuggestArguments { command_id: SAY.into(), query: "choices".into(), input, cursor: 5 };
    let suggest = tokio::spawn(async move { gateway.call("", "minecraft:suggest", &arguments).await });
    until(|| backend.request_bytes() >= idle + 512 * 1024).await;
    assert!(!spin.is_finished(), "the suggestion was charged only once the backend was free");
    suggest.await.unwrap();
    assert!(spin.await.unwrap());
    arrived.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_command_subscriptions_stay_charged_until_their_streams_drop() {
    stalled_subscriptions_stay_charged(0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_messages_stay_charged_while_http2_holds_them_for_a_stalled_client() {
    stalled_subscriptions_stay_charged(1024).await;
}

/// Follows commands on a client that never reads, whose streams have room for `window` bytes.
async fn stalled_subscriptions_stay_charged(window: u32) {
    let mut arrived = arrived().await;
    let (gateway, backend) = (&arrived.gateway, arrived.fixture.backend.clone());
    let send = backend.send_budget().streams();
    let stalled = stalled(&arrived, window).await;
    let (idle, sending) = (backend.request_bytes(), send.bytes());

    // Commands that finish while followed hold a copy of their outcomes in their streams until the streams drop. With
    // no room, their topics never hand the copy over, so the commands hold their outcomes too.
    let mut streams = Vec::new();
    let mut finished = String::new();
    for _ in 0..2 {
        finished = start(gateway, "say big").await;
        streams.push(stalled.follow(&finished).await);
    }
    // Both are followed, so `say big` may finish.
    let cli = arrived.fixture.cli.clone();
    arrived.fixture.call(&cli, "open", "add", "1").await;
    let held = || send.bytes() >= sending + 2 * BIG && (window > 0 || backend.request_bytes() >= idle + 2 * BIG);
    until(held).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(held(), "outcomes were released while their streams stalled");
    // Once its effect is pending, each subscription replaces the one before, whose effect its client has yet to take.
    // The filler leaves room for less than eight more copies.
    let pending = start(gateway, "say pending").await;
    let filler = fill(&send, 8 * LINE);
    let mut all = gateway.follow(&pending).await;
    while next(&mut all).await.upserts.is_empty() {}
    // A subscription replaced before HTTP/2 took its copy releases it, so filling the room may take more than eight.
    let following = async {
        while send.available() >= LINE {
            streams.push(stalled.follow(&pending).await);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), following).await.expect("replaced streams kept their charges");
    assert_eq!(failure(&next(&mut all).await), Some(Code::Stopped));
    // Following a finished command needs room for a copy of its outcome by the stream's deadline.
    let mut rejected = gateway.follow(&finished).await;
    assert_eq!(failure(&next(&mut rejected).await), Some(Code::Overloaded));

    drop((streams, filler));
    until(|| backend.request_bytes() < idle + BIG && send.bytes() < sending + BIG).await;
    arrived.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_survives_a_snapshot_the_send_budget_has_room_for_before_its_deadline() {
    let arrived = arrived().await;
    let (gateway, send) = (&arrived.gateway, arrived.fixture.backend.send_budget().clone());
    let operation = start(gateway, "say hold").await;
    // Overdrawn, the budget has no room even as other streams release their charges.
    let filler = send.overdraw(send.available() + BIG);
    let mut topic = gateway.follow(&operation).await;
    let refused = tokio::time::timeout(Duration::from_millis(500), topic.message()).await;
    assert!(refused.is_err(), "the snapshot was sent without room");

    drop(filler);
    assert_eq!(returned(&outcome(&mut topic).await), b"null");
    arrived.stop().await;
}

/// Charges `budget` until `room` bytes are left.
fn fill(budget: &SendBudget, room: usize) -> Vec<SendCharge> {
    let mut filler = Vec::new();
    while budget.available() > room {
        filler.push(budget.charge((budget.available() - room).min(1 << 30)).unwrap());
    }
    filler
}

#[tokio::test]
async fn reservations_closed_before_their_commands_started_stay_charged_until_forgotten() {
    let fixture = Fixture::start().await;
    let (updates, gateway) = Gateway::follow_own(&fixture, fixture.gateway.clone(), "proxy").await;
    let backend = fixture.backend.clone();
    let idle = backend.request_bytes();
    for _ in 0..32 {
        let mut topic = gateway.follow(&gateway.prepare().await).await;
        assert!(next(&mut topic).await.upserts.is_empty());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let records = idle + 32 * crate::core::sync::minecraft::RECORD;
    assert!(backend.request_bytes() >= records, "closed reservations were released at once");

    tokio::time::pause();
    tokio::time::sleep(Duration::from_secs(59)).await;
    assert!(backend.request_bytes() >= records, "closed reservations were released early");
    tokio::time::sleep(Duration::from_secs(2)).await;
    until(|| backend.request_bytes() <= idle).await;
    tokio::time::resume();
    drop(updates);
    fixture.stop().await;
}

/// The arrived gateway on a client that never reads, whose streams have room for `window` bytes.
async fn stalled(arrived: &Arrived, window: u32) -> Gateway {
    let endpoint = Endpoint::from_shared(arrived.fixture.endpoint.clone()).unwrap();
    let channel = endpoint.initial_stream_window_size(Some(window)).connect().await.unwrap();
    Gateway { client: CoreClient::new(channel), ..arrived.gateway.clone() }
}

/// Starts `input`, returning its operation ID.
async fn start(gateway: &Gateway, input: &str) -> String {
    let operation = gateway.prepare().await;
    decoded::<CommandStarted>(&gateway.say(&operation, input).await);
    operation
}
