use super::*;
use crate::state::Capacity;

/// Keeps `warm` hosts ready for the fixture's `bridge/default` sessions, each on a host of its own when
/// `one_session`, on up to `max_processes` JVMs.
fn pooled(fixture: &mut Fixture, warm: u16, one_session: bool, max_processes: u16) {
    let session = fixture.release.apps.get_mut("bridge").unwrap().sessions.get_mut("default").unwrap();
    session.warm = warm;
    session.one_session = one_session;
    fixture.release.max_processes = max_processes;
}

/// The warm hosts of `deployment`'s pool that aren't retired, and whether each is ready.
fn warm(control: &Control, deployment: &str) -> BTreeMap<String, bool> {
    let state = control.state().unwrap();
    let hosts =
        state.hosts.iter().filter(|(_, host)| host.warm.is_some() && !host.retired && host.release == deployment);
    hosts.map(|(id, host)| (id.clone(), host.capacity == Capacity::Ready)).collect()
}

/// Waits for `deployment`'s pool to hold `count` ready warm hosts and returns them.
async fn ready(control: &Control, deployment: &str, count: usize) -> BTreeSet<String> {
    eventually(|| warm(control, deployment).values().filter(|ready| **ready).count() == count).await;
    warm(control, deployment).into_keys().collect()
}

/// Adds a `bridge/match` session type without a pool, which no existing host has room for.
fn with_match_type(fixture: &mut Fixture) {
    let declaration = fixture.release.apps["bridge"].sessions["default"].clone();
    let app = fixture.release.apps.get_mut("bridge").unwrap();
    app.sessions.insert("match".into(), chunk_contract::SessionDeclaration { warm: 0, ..declaration });
    let match_type = SessionType { app: "bridge".into(), machine_profile: "local".into(), capacity: 2 };
    fixture.release.session_types.insert("bridge/match".into(), match_type);
}

fn host_of(control: &Control, operation: &str) -> String {
    let state = control.state().unwrap();
    state.sessions[&state.claims[operation].session].host.clone()
}

/// A login of a new player under `operation` into the `key` destination of `session_type`.
fn login(operation: &str, key: &str, session_type: &str) -> ClaimRequest {
    let mut request = request(operation, &uuid::Uuid::new_v4().to_string());
    let demand = request.demand.as_mut().unwrap();
    (demand.key, demand.session_type) = (key.into(), session_type.into());
    request
}

#[tokio::test]
async fn a_placement_takes_a_ready_warm_host_and_the_pool_launches_its_replacement() {
    let mut fixture = Fixture::new();
    pooled(&mut fixture, 1, false, 3);
    let control = fixture.control().await;
    let first = ready(&control, "build", 1).await;
    // A ready pool keeps nothing in use, so the environment may still suspend.
    assert!(!control.in_use().unwrap());
    let pool = |host: &str| control.nodes().unwrap().into_iter().find(|node| node.host == host).unwrap().warm_pool;
    assert_eq!(pool(first.first().unwrap()).as_deref(), Some("bridge/default"));

    control.claim(login("first", "lobby", "bridge/default")).await.unwrap();
    let taken = host_of(&control, "first");
    assert!(first.contains(&taken));
    assert_eq!(pool(&taken), None);
    let replacement = ready(&control, "build", 1).await;
    assert!(!replacement.contains(&taken));
    assert_eq!(fixture.host.ids.lock().unwrap().len(), 2);
    fixture.close().await;
}

#[tokio::test]
async fn a_one_session_host_runs_its_session_alone_and_stops_for_good_once_it_ends() {
    let mut fixture = Fixture::new();
    pooled(&mut fixture, 1, true, 3);
    let control = fixture.control().await;
    let first = ready(&control, "build", 1).await;
    let lobby = login("lobby", "lobby", "bridge/default");
    control.claim(lobby.clone()).await.unwrap();
    let host = host_of(&control, "lobby");
    assert!(first.contains(&host) && control.state().unwrap().hosts[&host].one_session);
    // Its profile runs two sessions per host, but another session never joins a one-session host.
    control.claim(login("arena", "arena", "bridge/default")).await.unwrap();
    assert_ne!(host_of(&control, "arena"), host);

    assert_eq!(leave(&control, lobby).await, host);
    eventually(|| control.state().unwrap().released(&host)).await;
    assert!(fixture.host.stopped(&host));
    control.claim(login("again", "lobby", "bridge/default")).await.unwrap();
    assert_ne!(host_of(&control, "again"), host);
    fixture.close().await;
}

#[tokio::test]
async fn a_new_release_refills_the_pools_and_stops_only_the_old_releases_warm_hosts() {
    let mut fixture = Fixture::new();
    pooled(&mut fixture, 1, false, 3);
    let control = fixture.control().await;
    ready(&control, "build", 1).await;
    control.claim(login("first", "lobby", "bridge/default")).await.unwrap();
    let busy = host_of(&control, "first");
    let idle = ready(&control, "build", 1).await;

    let mut next = fixture.release.clone();
    next.deployment.deployment = "next".into();
    control.activate_release(next, crate::DrainPolicy::default()).unwrap();
    ready(&control, "next", 1).await;
    eventually(|| idle.iter().all(|id| control.state().unwrap().released(id))).await;
    assert!(warm(&control, "build").is_empty());
    // The old release's busy host drains as before.
    let state = control.state().unwrap();
    assert!(!state.hosts[&busy].retired && state.hosts[&busy].capacity == Capacity::Ready);
    fixture.close().await;
}

#[tokio::test]
async fn a_warm_host_that_exits_is_replaced_after_its_pool_backs_off() {
    let mut fixture = Fixture::new();
    pooled(&mut fixture, 1, false, 2);
    let control = fixture.control().await;
    let dead = ready(&control, "build", 1).await.pop_first().unwrap();
    let exited = std::time::Instant::now();
    fixture.host.terminated.lock().unwrap().insert(dead.clone());
    eventually(|| control.state().unwrap().released(&dead)).await;
    let replacement = ready(&control, "build", 1).await;
    assert!(!replacement.contains(&dead));
    assert!(exited.elapsed() >= Duration::from_secs(1), "the pool launched again before its backoff");
    fixture.close().await;
}

#[tokio::test]
async fn a_healthy_warm_host_does_not_end_its_failing_siblings_backoff() {
    let mut fixture = Fixture::new();
    pooled(&mut fixture, 2, false, 3);
    let control = fixture.control().await;
    let dead = ready(&control, "build", 2).await.pop_first().unwrap();
    let exited = std::time::Instant::now();
    fixture.host.terminated.lock().unwrap().insert(dead.clone());
    eventually(|| control.state().unwrap().released(&dead)).await;
    ready(&control, "build", 2).await;
    assert!(exited.elapsed() >= Duration::from_secs(1), "the pool launched again before its backoff");
    fixture.close().await;
}

/// The hosts `fixture`'s host launched whose runtime it hasn't confirmed stopped.
fn live(fixture: &Fixture) -> usize {
    fixture.host.ids.lock().unwrap().iter().filter(|id| !fixture.host.stopped(id)).count()
}

#[tokio::test]
async fn a_placement_launches_while_a_finished_host_stops_and_the_pool_stays_within_the_limit() {
    let mut fixture = Fixture::new();
    pooled(&mut fixture, 2, true, 3);
    with_match_type(&mut fixture);
    let control = fixture.control().await;
    ready(&control, "build", 2).await;
    let lobby = login("lobby", "lobby", "bridge/default");
    control.claim(lobby.clone()).await.unwrap();
    let finished = host_of(&control, "lobby");
    ready(&control, "build", 2).await;

    // The finished one-session host never confirms its exit, so it holds a process while it stops.
    fixture.host.lingering.lock().unwrap().insert(finished.clone());
    leave(&control, lobby).await;
    eventually(|| control.state().unwrap().hosts[&finished].capacity == Capacity::Releasing).await;
    let placed = tokio::time::timeout(Duration::from_secs(5), control.claim(login("match", "match", "bridge/match")));
    placed.await.expect("the placement waited on a stopping host").unwrap();
    assert_eq!(control.state().unwrap().hosts[&finished].capacity, Capacity::Releasing);
    assert_eq!(live(&fixture), 3);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!((warm(&control, "build").len(), live(&fixture)), (1, 3));
    fixture.close().await;
}

#[tokio::test]
async fn a_placement_whose_claim_expires_before_its_host_launches_is_released_without_launching() {
    let mut fixture = Fixture::new();
    pooled(&mut fixture, 1, false, 1);
    with_match_type(&mut fixture);
    let control = fixture.control().await;
    let pool = ready(&control, "build", 1).await;

    // The warm host gives way but never confirms its exit, so the placement's host can't launch.
    fixture.host.lingering.lock().unwrap().extend(pool.clone());
    let claim = tokio::spawn({
        let control = control.clone();
        async move { control.claim(login("match", "match", "bridge/match")).await }
    });
    eventually(|| control.state().unwrap().claims.contains_key("match")).await;
    let host = host_of(&control, "match");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(*fixture.host.ids.lock().unwrap(), pool, "a host launched while the one it replaces was stopping");

    control
        .update(|state| {
            state.claims.get_mut("match").unwrap().created_at_ms = 0;
            Ok(())
        })
        .unwrap();
    eventually(|| control.state().unwrap().released(&host)).await;
    assert!(control.state().unwrap().claims["match"].phase == Phase::Released);
    assert_eq!(*fixture.host.ids.lock().unwrap(), pool);
    assert!(!control.in_use().unwrap());
    assert!(claim.await.unwrap().is_err());
    fixture.close().await;
}

#[tokio::test]
async fn warm_hosts_count_against_the_process_limit_and_give_way_to_a_cold_placement() {
    let mut fixture = Fixture::new();
    pooled(&mut fixture, 2, false, 2);
    with_match_type(&mut fixture);
    let control = fixture.control().await;
    let pool = ready(&control, "build", 2).await;

    // No `bridge/match` host has room, so placement stops a warm host to launch one within the limit.
    control.claim(login("match", "match", "bridge/match")).await.unwrap();
    let launched = host_of(&control, "match");
    assert!(!pool.contains(&launched));
    let running = || {
        let state = control.state().unwrap();
        state.hosts.values().filter(|host| !host.retired && host.release == "build").count()
    };
    assert_eq!(running(), 2);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!((warm(&control, "build").len(), running()), (1, 2));
    fixture.close().await;
}

#[tokio::test]
async fn an_idle_release_empties_its_pools_until_the_next_placement() {
    let mut fixture = Fixture::new();
    pooled(&mut fixture, 1, false, 2);
    fixture.release.idle_node_timeout_seconds = 1;
    let control = fixture.control().await;
    let first: BTreeSet<_> = {
        eventually(|| !warm(&control, "build").is_empty()).await;
        warm(&control, "build").into_keys().collect()
    };
    eventually(|| first.iter().all(|id| control.state().unwrap().released(id))).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(warm(&control, "build").is_empty());
    assert!(!control.in_use().unwrap());

    control.claim(login("first", "lobby", "bridge/default")).await.unwrap();
    assert!(!first.contains(&host_of(&control, "first")));
    ready(&control, "build", 1).await;
    fixture.close().await;
}
