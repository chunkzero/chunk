//! The fake release, the fake player tests place on it, and a core whose JVM runs them.

use super::{Fixture, jvm::Launches, jvm_effects::SyncJvm};
use chunk_control::{Control, operator::Players};
use chunk_proto::{
    control::v1::{ClaimRequest, Identity, SessionDemand},
    sync::v1::{self as sync, ClaimPhase, JvmDeliveryPhase, JvmHealth, OperatorPlayer, entry::State},
};
use prost::Message;
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::task::JoinHandle;

pub const PLAYER: &str = "00000000-0000-0000-0000-000000000001";

pub fn release() -> chunk_control::Release {
    serde_json::from_value(serde_json::json!({
        "apps": {"bridge": {"id": "bridge", "jar": "bridge.jar", "sha256": "digest", "java_version": 25,
            "sessions": {"default": {"machine_profile": "small", "capacity": 8}}}},
        "deployment": {"environment": "test", "deployment": "test"}, "release_id": "digest",
        "profiles": {"small": {"memory_mib": 512, "max_sessions": 2}},
        "session_types": {"bridge/default": {"app": "bridge", "machine_profile": "small", "capacity": 8}},
        "max_processes": 1, "idle_node_timeout_seconds": 0, "session_methods": session_methods()
    }))
    .unwrap()
}

/// Declares `status`, which the fake JVM answers with 7, or with `limit` 0 holds queued until it's cancelled. Its
/// optional `pad` only adds size.
pub fn session_methods() -> serde_json::Value {
    serde_json::json!({"version": 1, "methods": [{
        "app": "bridge", "session": "default", "name": "status",
        "arguments": {"type": "object", "fields": {
            "limit": {"schema": {"type": "integer"}}, "pad": {"schema": {"type": "string"}, "optional": true}
        }},
        "result": {"type": "integer"}
    }]})
}

pub fn demand(key: &str) -> SessionDemand {
    SessionDemand { key: key.into(), session_type: "bridge/default".into(), machine_profile: "small".into() }
}

/// The routed session `key` as a gateway claims it.
pub fn gateway_demand(key: &str) -> sync::SessionDemand {
    sync::SessionDemand { key: key.into(), session_type: "bridge/default".into(), machine_profile: "small".into() }
}

pub fn login() -> ClaimRequest {
    ClaimRequest {
        operation_id: "login".into(),
        proxy_id: "proxy".into(),
        connection_id: "connection".into(),
        identity: Some(Identity { player_id: PLAYER.into(), display_name: "player".into(), ..Default::default() }),
        demand: Some(demand("lobby")),
        source: None,
        deployment: String::new(),
        reconnect_session: String::new(),
        seating: String::new(),
        seats: 0,
    }
}

/// The operator's `players` view of `control`: each player with a current claim.
pub fn players(control: &Arc<Control>) -> Vec<OperatorPlayer> {
    let (_, snapshot) = Players::open(control).unwrap();
    let values = snapshot.upserts.into_iter().map(|entry| match entry.state {
        Some(State::Value(value)) => OperatorPlayer::decode(&value[..]).unwrap(),
        _ => panic!("a snapshot holds values"),
    });
    values.collect()
}

/// A fake JVM a test runs, until aborted.
pub struct Running {
    task: JoinHandle<()>,
    jvm: Arc<OnceLock<SyncJvm>>,
}

impl Running {
    pub fn abort(&self) {
        self.task.abort();
    }

    /// Reports `health` from the JVM, which must have connected.
    pub async fn health(&self, health: JvmHealth) {
        self.jvm.get().expect("a connected JVM").health(health).await;
    }

    /// Keeps each delivery the JVM is asked to withdraw open, until [`Self::close`] closes it.
    pub fn stall_withdrawals(&self) {
        self.jvm.get().expect("a connected JVM").stall_withdrawals();
    }

    /// Reports `operation`'s delivery closed.
    pub async fn close(&self, operation: &str) {
        self.jvm.get().expect("a connected JVM").player(operation, JvmDeliveryPhase::Closed).await;
    }

    /// How many methods the JVM completed, held until cancelled, and cancelled.
    pub fn methods(&self) -> (usize, usize, usize) {
        self.jvm.get().map(SyncJvm::methods).unwrap_or_default()
    }
}

/// Starts core with a host whose JVM registers over sync once control launches it, and runs that JVM. The fake player
/// arrives once their claim activates, as when the proxy connects them.
pub async fn with_jvm() -> (Fixture, Running) {
    with_release(release()).await
}

/// Like [`with_jvm`], running `release` instead.
pub async fn with_release(release: chunk_control::Release) -> (Fixture, Running) {
    start(release, Arc::default()).await
}

/// Like [`with_jvm`], with core releasing a gateway once it has had no live stream for `lease`.
pub async fn with_lease(lease: Duration) -> (Fixture, Running) {
    start(release(), Arc::new(super::Liveness::new(lease))).await
}

async fn start(release: chunk_control::Release, liveness: Arc<super::Liveness>) -> (Fixture, Running) {
    let launches = Launches::default();
    let fixture = Fixture::with_liveness(tempfile::tempdir().unwrap(), Arc::new(launches.clone()), liveness).await;
    fixture.control.activate_release(release, chunk_control::DrainPolicy::default()).unwrap();
    let (client, control) = (fixture.client.clone(), fixture.control.clone());
    let jvm = Arc::new(OnceLock::new());
    let running = jvm.clone();
    let task = tokio::spawn(async move {
        let host = loop {
            if let Some(host) = launches.host() {
                break host;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let jvm = SyncJvm::connect(client, &host).await;
        let _ = running.set(jvm.clone());
        loop {
            if players(&control).iter().any(|player| player.phase() == ClaimPhase::Activating) {
                for operation in jvm.prepared() {
                    jvm.player(&operation, JvmDeliveryPhase::Arrived).await;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    (fixture, Running { task, jvm })
}
