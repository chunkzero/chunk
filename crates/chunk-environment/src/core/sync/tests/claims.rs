//! A gateway's claim lifecycle over `chunk:*` calls.

use super::{
    runtime::{with_jvm, with_release},
    *,
};
use chunk_control::MoveRequest;
use chunk_proto::{
    minecraft::v1::{Assignment, ResourcePack},
    sync::v1::{
        AbandonMoveArguments, ActivateResult, ClaimArguments, ClaimPhase, ClaimResult, DepartResult, GatewayClaim,
        GatewayLogin, PlayerIdentity, ReconnectArguments, ReservationResult, SessionDemand, WithdrawArguments,
        WithdrawResult, claim_result,
    },
};

impl Fixture {
    /// Follows `gateway/<id>` as `credential`, returning the stream and its first update.
    pub(super) async fn follow(&mut self, credential: &str, id: &str) -> (Streaming<Update>, Update) {
        let subscription = gateway_topic(id, "test");
        let mut updates = self.client.subscribe(authorized(subscription, credential)).await.unwrap().into_inner();
        let first = next(&mut updates).await;
        (updates, first)
    }

    pub(super) async fn platform(
        &mut self,
        credential: &str,
        stream: &str,
        operation: &str,
        method: &str,
        arguments: &impl Message,
    ) -> CallResponse {
        let message = CallRequest {
            operation_id: operation.into(),
            method: method.into(),
            arguments: arguments.encode_to_vec(),
            stream: stream.into(),
            ..CallRequest::default()
        };
        self.client.call(authorized(message, credential)).await.unwrap().into_inner()
    }
}

pub(super) fn login(connection: &str) -> ClaimArguments {
    ClaimArguments {
        login: Some(GatewayLogin {
            connection_id: connection.into(),
            player: Some(PlayerIdentity {
                player_id: runtime::PLAYER.into(),
                display_name: "player".into(),
                ..Default::default()
            }),
            demand: Some(SessionDemand {
                key: "lobby".into(),
                session_type: "bridge/default".into(),
                machine_profile: "small".into(),
            }),
            deployment: String::new(),
            reconnect_session: String::new(),
        }),
        deployment: String::new(),
    }
}

/// A move of the player to an `arena` session, queued under `operation`.
fn arena(operation: &str) -> MoveRequest {
    MoveRequest {
        operation_id: operation.into(),
        player_id: runtime::PLAYER.into(),
        demand: runtime::demand("arena"),
        ..MoveRequest::default()
    }
}

/// Reads `updates` until claim `key` has arrived, returning that update and the claim.
pub(super) async fn arrival(updates: &mut Streaming<Update>, key: &str) -> (Update, GatewayClaim) {
    loop {
        let update = next(updates).await;
        let arrived = update.upserts.iter().find_map(|entry| match &entry.state {
            Some(State::Value(value)) if entry.key == key => {
                Some(GatewayClaim::decode(&value[..]).unwrap()).filter(|claim| claim.phase() == ClaimPhase::Arrived)
            }
            _ => None,
        });
        if let Some(claim) = arrived {
            return (update, claim);
        }
    }
}

pub(super) fn result<T: Message + Default>(response: &CallResponse) -> T {
    match &response.outcome {
        Some(Outcome::Result(result)) => T::decode(result.as_slice()).unwrap(),
        outcome => panic!("expected a result, got {outcome:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_claims_activates_and_sees_its_player_arrive() {
    let (mut fixture, jvm) = with_jvm().await;
    let gateway = fixture.gateway.clone();
    let (mut updates, first) = fixture.follow(&gateway, "proxy").await;

    let claimed = fixture.platform(&gateway, &first.stream, "login", "chunk:claim", &login("connection")).await;
    let Some(claim_result::Outcome::Assignment(assignment)) = result::<ClaimResult>(&claimed).outcome else {
        panic!("expected an assignment");
    };
    assert_eq!(assignment.capability.len(), 32);
    let activated = fixture.platform(&gateway, &first.stream, "login", "chunk:activate", &()).await;
    assert!(!result::<ActivateResult>(&activated).waiting);

    let (_, claim) = arrival(&mut updates, "login").await;
    assert_eq!(claim.generation, assignment.generation);
    drop(updates);
    fixture.stop().await;
    jvm.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_carries_the_resource_packs_of_its_sessions_app() {
    use chunk_contract::{AssetContract, AssetRevision, PackBlob, PackDeclaration};
    let pack =
        |byte: char| PackBlob { sha256: byte.to_string().repeat(64), sha1: byte.to_string().repeat(40), size: 1 };
    let mut revision = AssetRevision { version: chunk_contract::ASSET_REVISION_VERSION, ..AssetRevision::default() };
    revision.packs.extend([("base".into(), pack('a')), ("ui".into(), pack('b')), ("arena".into(), pack('c'))]);
    let declared = PackDeclaration { required: true, prompt: Some("The HUD".into()) };
    let contract = AssetContract {
        packs: [
            ("base".into(), PackDeclaration::default()),
            ("ui".into(), declared),
            ("arena".into(), PackDeclaration::default()),
        ]
        .into(),
        app_packs: [("bridge".into(), vec!["base".into(), "ui".into()]), ("arena".into(), vec!["arena".into()])].into(),
        ..AssetContract::default()
    };
    let assets = chunk_control::DeploymentAssets::new(&revision, contract, Some("https://packs.test/p/".into()));
    let (mut fixture, jvm) = with_release(chunk_control::Release { assets, ..runtime::release() }).await;
    let gateway = fixture.gateway.clone();
    let (_updates, first) = fixture.follow(&gateway, "proxy").await;

    let claimed = fixture.platform(&gateway, &first.stream, "login", "chunk:claim", &login("connection")).await;
    let Some(claim_result::Outcome::Assignment(assignment)) = result::<ClaimResult>(&claimed).outcome else {
        panic!("expected an assignment");
    };
    let expected = |name: &str, byte: char, required, prompt: &str| ResourcePack {
        id: chunk_contract::pack_id(name).to_vec(),
        url: format!("https://packs.test/p/{}", byte.to_string().repeat(64)),
        sha1: byte.to_string().repeat(40),
        required,
        prompt: prompt.into(),
    };
    let adapter = Assignment::decode(assignment.adapter.as_slice()).unwrap();
    assert_eq!(adapter.packs, [expected("base", 'a', false, ""), expected("ui", 'b', true, "The HUD")]);
    fixture.stop().await;
    jvm.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_proxy_claims_a_login_with_its_gateway_credential_and_sees_it_arrive() {
    let (fixture, jvm) = with_jvm().await;
    let gateway = chunk_proxy::GatewayCredential { id: "proxy".into(), credential: fixture.gateway.clone() };
    let demand = runtime::gateway_demand("lobby");
    let login = chunk_proxy::testing::login(&fixture.endpoint, gateway, runtime::PLAYER, "player", demand);
    let session = tokio::time::timeout(Duration::from_secs(30), login).await.unwrap().unwrap();
    assert!(!session.is_empty());
    fixture.stop().await;
    jvm.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_calls_naming_a_superseded_or_foreign_stream_are_stopped() {
    let mut fixture = Fixture::start().await;
    let gateway = fixture.gateway.clone();
    let other = gateway_credential(&fixture.cli, "other");
    let (older, superseded) = fixture.follow(&gateway, "proxy").await;
    let (newer, current) = fixture.follow(&gateway, "proxy").await;

    let stale = [(&gateway, superseded.stream.as_str()), (&gateway, ""), (&other, current.stream.as_str())];
    for (credential, stream) in stale {
        let response = fixture.platform(credential, stream, "login", "chunk:withdraw", &()).await;
        assert_eq!(code(&response), Code::Stopped);
    }
    let withdrawn = fixture.platform(&gateway, &current.stream, "login", "chunk:withdraw", &()).await;
    assert!(result::<WithdrawResult>(&withdrawn).unknown);
    drop((older, newer));
    fixture.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_replays_its_outcome_and_rejects_a_changed_request_or_another_gateway() {
    let (mut fixture, jvm) = with_jvm().await;
    let gateway = fixture.gateway.clone();
    let (mut updates, first) = fixture.follow(&gateway, "proxy").await;
    let stream = first.stream.as_str();

    let claimed = fixture.platform(&gateway, stream, "login", "chunk:claim", &login("connection")).await;
    let replayed = fixture.platform(&gateway, stream, "login", "chunk:claim", &login("connection")).await;
    // Only the time the claim has left differs.
    let outcome = |reply| {
        let mut outcome = result::<ClaimResult>(reply).outcome;
        if let Some(claim_result::Outcome::Assignment(assignment)) = &mut outcome {
            assert!(assignment.expires_in_ms > 50_000, "{}", assignment.expires_in_ms);
            assignment.expires_in_ms = 0;
        }
        outcome
    };
    assert_eq!(outcome(&replayed), outcome(&claimed));
    let changed = fixture.platform(&gateway, stream, "login", "chunk:claim", &login("elsewhere")).await;
    assert_eq!(code(&changed), Code::OperationMismatch);
    let as_move = fixture.platform(&gateway, stream, "login", "chunk:claim", &ClaimArguments::default()).await;
    assert_eq!(code(&as_move), Code::OperationMismatch);

    // A login under a move's operation ID mismatches whether the move is queued or reserved.
    fixture.platform(&gateway, stream, "login", "chunk:activate", &()).await;
    arrival(&mut updates, "login").await;
    fixture.control.move_player(arena("move")).unwrap();
    let queued = fixture.platform(&gateway, stream, "move", "chunk:claim", &login("connection")).await;
    assert_eq!(code(&queued), Code::OperationMismatch);
    let moved = fixture.platform(&gateway, stream, "move", "chunk:claim", &ClaimArguments::default()).await;
    assert!(matches!(result::<ClaimResult>(&moved).outcome, Some(claim_result::Outcome::Assignment(_))));
    let reserved = fixture.platform(&gateway, stream, "move", "chunk:claim", &login("connection")).await;
    assert_eq!(code(&reserved), Code::OperationMismatch);

    let other = gateway_credential(&fixture.cli, "other");
    let (foreign, stream) = fixture.follow(&other, "other").await;
    let withdrawn = fixture.platform(&other, &stream.stream, "login", "chunk:withdraw", &()).await;
    assert_eq!(code(&withdrawn), Code::Denied);
    drop((updates, foreign));
    fixture.stop().await;
    jvm.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_abandons_a_move_then_withdraws_its_arrived_claim_and_departs() {
    let (mut fixture, jvm) = with_jvm().await;
    let gateway = fixture.gateway.clone();
    let (mut updates, first) = fixture.follow(&gateway, "proxy").await;
    let stream = first.stream.as_str();
    fixture.platform(&gateway, stream, "login", "chunk:claim", &login("connection")).await;
    fixture.platform(&gateway, stream, "login", "chunk:activate", &()).await;
    arrival(&mut updates, "login").await;

    fixture.control.move_player(arena("move")).unwrap();
    let reason = AbandonMoveArguments { reason: "the destination refused the player".into() };
    let abandoned = fixture.platform(&gateway, stream, "move", "chunk:abandon_move", &reason).await;
    assert!(!result::<WithdrawResult>(&abandoned).unknown);

    let withdrawn = fixture.platform(&gateway, stream, "login", "chunk:withdraw", &()).await;
    assert!(!result::<WithdrawResult>(&withdrawn).unknown);
    while !next(&mut updates).await.removed.iter().any(|key| key == "login") {}
    let departed = fixture.platform(&gateway, stream, "login", "chunk:depart", &()).await;
    assert!(result::<DepartResult>(&departed).departed);
    drop(updates);
    fixture.stop().await;
    jvm.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_player_one_gateway_hands_off_while_moving_logs_in_to_the_destination_through_another() {
    let (mut fixture, jvm) = with_jvm().await;
    let gateway = fixture.gateway.clone();
    let (mut updates, first) = fixture.follow(&gateway, "proxy").await;
    let stream = first.stream.as_str();
    fixture.platform(&gateway, stream, "login", "chunk:claim", &login("connection")).await;
    fixture.platform(&gateway, stream, "login", "chunk:activate", &()).await;
    arrival(&mut updates, "login").await;
    fixture.control.move_player(arena("move")).unwrap();
    let placed = |reply: &CallResponse| match result::<ClaimResult>(reply).outcome {
        Some(claim_result::Outcome::Assignment(assignment)) => assignment.session,
        outcome => panic!("expected an assignment, got {outcome:?}"),
    };
    let moved = fixture.platform(&gateway, stream, "move", "chunk:claim", &ClaimArguments::default()).await;
    let destination = placed(&moved);
    let handoff = WithdrawArguments { handoff: true, destination: "move".into() };
    let withdrawn = fixture.platform(&gateway, stream, "login", "chunk:withdraw", &handoff).await;
    assert!(!result::<WithdrawResult>(&withdrawn).unknown);

    let other = gateway_credential(&fixture.cli, "other");
    let (_others, second) = fixture.follow(&other, "other").await;
    let player = ReconnectArguments { player: runtime::PLAYER.into() };
    let target = fixture.platform(&other, &second.stream, "again", "chunk:reconnect", &player).await;
    let target = result::<ReservationResult>(&target);
    assert_eq!(target.session, destination);
    let mut again = login("elsewhere");
    let claim = again.login.as_mut().unwrap();
    (claim.deployment, claim.reconnect_session) = (target.deployment, target.session);
    let claimed = fixture.platform(&other, &second.stream, "again", "chunk:claim", &again).await;
    assert_eq!(placed(&claimed), destination);
    drop(updates);
    fixture.stop().await;
    jvm.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_gateways_call_claim_methods() {
    let mut fixture = Fixture::start().await;
    let cli = fixture.cli.clone();
    for credential in [cli.as_str(), JVM] {
        let response = fixture.platform(credential, "", "login", "chunk:claim", &login("connection")).await;
        assert_eq!(code(&response), Code::Denied);
    }
    let unknown = fixture.platform(&cli, "", "login", "chunk:unknown", &()).await;
    assert_eq!(code(&unknown), Code::Invalid);
    fixture.stop().await;
}
