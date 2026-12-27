//! The queries a JVM follows on one stream.

use super::{
    jvm::Launches,
    jvm_effects::{SyncJvm, arrive},
    *,
};
use chunk_proto::sync::v1::{JvmDeliveryPhase, JvmUnwatch, JvmWatch};

struct Watcher {
    client: CoreClient<Channel>,
    updates: Streaming<Update>,
    stream: String,
}

impl Watcher {
    async fn open(fixture: &Fixture, host: &str) -> Self {
        let subscription = SubscribeRequest { topic: format!("watches/{host}"), ..SubscribeRequest::default() };
        let mut client = fixture.client.clone();
        let mut updates = client.subscribe(authorized(subscription, JVM)).await.unwrap().into_inner();
        let first = next(&mut updates).await;
        assert!(first.snapshot && first.upserts.is_empty(), "{first:?}");
        Self { client, updates, stream: first.stream }
    }

    async fn watch(&mut self, key: &str, function: &str, caller: &Caller) -> CallResponse {
        let watch = JvmWatch { key: key.into(), function: function.into(), arguments_json: b"null".into() };
        let message = CallRequest {
            method: "chunk:watch".into(),
            arguments: watch.encode_to_vec(),
            deployment: "test".into(),
            caller: Some(caller.clone()),
            stream: self.stream.clone(),
            ..CallRequest::default()
        };
        self.client.call(authorized(message, JVM)).await.unwrap().into_inner()
    }

    async fn unwatch(&mut self, keys: &[&str]) -> CallResponse {
        let unwatch = JvmUnwatch { keys: keys.iter().map(|key| (*key).to_owned()).collect() };
        let message = CallRequest {
            method: "chunk:unwatch".into(),
            arguments: unwatch.encode_to_vec(),
            stream: self.stream.clone(),
            ..CallRequest::default()
        };
        self.client.call(authorized(message, JVM)).await.unwrap().into_inner()
    }

    async fn expect(&mut self, key: &str, value: &'static str) {
        let update = next(&mut self.updates).await;
        assert_eq!(update.upserts, [Entry { key: key.into(), state: Some(State::Value(value.into())) }]);
    }
}

fn accepted(response: &CallResponse) -> bool {
    matches!(response.outcome, Some(Outcome::Result(_)))
}

async fn watching(fixture: &Fixture, launches: &Launches) -> (SyncJvm, Watcher, Caller) {
    let (jvm, assignment) = arrive(fixture, launches).await;
    let watcher = Watcher::open(fixture, &launches.host().unwrap()).await;
    let session = assignment.delivery.and_then(|delivery| delivery.session).unwrap().id;
    (jvm, watcher, Caller { session, player: runtime::PLAYER.into() })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_follows_the_queries_a_jvm_adds_until_it_drops_them_or_their_player_leaves() {
    let launches = Launches::default();
    let mut fixture = Fixture::with_host(Arc::new(launches.clone())).await;
    let (jvm, mut watcher, player) = watching(&fixture, &launches).await;
    let session = Caller { player: String::new(), ..player.clone() };
    let cli = fixture.cli.clone();

    assert!(accepted(&watcher.watch("mine", "get", &player).await));
    watcher.expect("mine", "0").await;
    assert!(accepted(&watcher.watch("mine", "get", &player).await));
    fixture.call(&cli, "one", "add", "5").await;
    watcher.expect("mine", "5").await;
    assert!(accepted(&watcher.watch("all", "get", &session).await));
    watcher.expect("all", "5").await;

    assert!(accepted(&watcher.unwatch(&["mine", "never"]).await));
    assert_eq!(next(&mut watcher.updates).await.removed, ["mine"]);
    fixture.call(&cli, "two", "add", "1").await;
    watcher.expect("all", "6").await;

    assert!(accepted(&watcher.watch("again", "get", &player).await));
    watcher.expect("again", "6").await;
    jvm.player("login", JvmDeliveryPhase::Closed).await;
    assert_eq!(next(&mut watcher.updates).await.removed, ["again"]);
    assert_eq!(code(&watcher.watch("late", "get", &player).await), Code::Denied);
    drop(watcher);
    fixture.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_stream_ends_the_one_before_and_starts_empty() {
    let launches = Launches::default();
    let mut fixture = Fixture::with_host(Arc::new(launches.clone())).await;
    let (_jvm, mut old, player) = watching(&fixture, &launches).await;
    assert!(accepted(&old.watch("count", "get", &player).await));
    old.expect("count", "0").await;

    let mut new = Watcher::open(&fixture, &launches.host().unwrap()).await;
    assert_eq!(next(&mut old.updates).await.error.unwrap().code(), Code::Stopped);
    assert_eq!(code(&old.unwatch(&[]).await), Code::Stopped);
    assert_eq!(code(&old.watch("count", "get", &player).await), Code::Stopped);
    assert!(accepted(&new.unwatch(&[]).await));
    assert!(accepted(&new.watch("count", "get", &player).await));
    new.expect("count", "0").await;

    let topic = SubscribeRequest { topic: "watches/another".into(), ..SubscribeRequest::default() };
    let mut updates = fixture.client.subscribe(authorized(topic, JVM)).await.unwrap().into_inner();
    assert_eq!(next(&mut updates).await.error.unwrap().code(), Code::Denied);
    drop((old, new, updates));
    fixture.stop().await;
}
