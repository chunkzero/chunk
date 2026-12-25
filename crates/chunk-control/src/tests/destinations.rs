use super::*;

fn policy(fixture: &mut Fixture, overflow: &str) {
    fixture.release.contracts.destinations = Some(
        serde_json::from_value(serde_json::json!({
            "version":1,"entries":{"apps/bridge/destinations/lobby":{
                "destination":{"key":"lobby","session_type":"bridge/default","machine_profile":"local"},
                "overflow":overflow,"empty_timeout_seconds":1
            }}
        }))
        .unwrap(),
    );
}

#[tokio::test]
async fn declared_pools_coalesce_concurrent_demand_and_pin_policy_and_version() {
    for (overflow, accepted, sessions) in [("reject", 2, 1), ("replicate", 4, 2)] {
        let mut fixture = Fixture::new();
        policy(&mut fixture, overflow);
        let control = fixture.control().await;
        let mut calls = tokio::task::JoinSet::new();
        for index in 0..4 {
            let control = control.clone();
            calls.spawn(async move {
                control.claim(request(&format!("claim-{index}"), &uuid::Uuid::new_v4().to_string())).await
            });
        }
        let mut count = 0;
        while let Some(result) = calls.join_next().await {
            match result.unwrap() {
                Ok(_) => count += 1,
                Err(Error::Capacity) => {}
                Err(error) => panic!("{error}"),
            }
        }
        assert_eq!(count, accepted);
        assert_eq!(fixture.runtime.sessions.lock().unwrap().len(), sessions);
        assert_eq!(control.state().unwrap().claims.len(), accepted);
        let mut wrong = request("wrong-profile", &uuid::Uuid::new_v4().to_string());
        wrong.demand.as_mut().unwrap().machine_profile.clear();
        assert!(control.claim(wrong).await.is_err());
        drop(control);
        fixture.detach().await;
        for change in ["version", "profile", "timeout"] {
            let mut config = fixture.release.clone();
            match change {
                "version" => config.deployment.deployment = "next".into(),
                "profile" => {
                    config
                        .contracts
                        .destinations
                        .as_mut()
                        .unwrap()
                        .entries
                        .values_mut()
                        .next()
                        .unwrap()
                        .destination
                        .machine_profile = "changed".into();
                }
                _ => {
                    config
                        .contracts
                        .destinations
                        .as_mut()
                        .unwrap()
                        .entries
                        .values_mut()
                        .next()
                        .unwrap()
                        .empty_timeout_seconds = 2;
                }
            }
            let opened = open(&fixture.directory.path().join("control.sqlite"), config, fixture.host.clone());
            if change == "version" {
                // Another deployment version is another release of the same authority, beside the earlier one.
                assert_eq!(opened.unwrap().state().unwrap().claims.len(), accepted);
            } else {
                assert!(opened.is_err());
            }
        }
        fixture.close().await;
    }
}

#[tokio::test]
async fn a_preparation_the_jvm_missed_recovers_the_original_reservation() {
    let mut fixture = Fixture::new();
    policy(&mut fixture, "reject");
    let control = fixture.control().await;
    let claim = request("lost", &uuid::Uuid::new_v4().to_string());
    fixture.runtime.stalled_preparation.store(true, Ordering::Release);
    assert!(control.claim(claim.clone()).await.is_err());
    fixture.runtime.stalled_preparation.store(false, Ordering::Release);
    let original = control.state().unwrap().claims["lost"].clone();
    let recovered = control.claim(claim.clone()).await.unwrap();
    assert_eq!(recovered.claim.unwrap(), original.identity("lost"));
    assert_eq!(fixture.runtime.sessions.lock().unwrap().len(), 1);
    assert_eq!(fixture.runtime.bindings.lock().unwrap().len(), 1);
    control.cancel(claim.clone()).await.unwrap();
    assert!(control.claim(claim).await.is_err());
    assert_eq!(fixture.runtime.sessions.lock().unwrap().len(), 1);
    fixture.close().await;
}

#[tokio::test]
async fn empty_expiry_counts_reservations_and_waits_for_the_jvm_to_confirm_the_finish() {
    let mut fixture = Fixture::new();
    policy(&mut fixture, "reject");
    let control = fixture.control().await;
    let claim = request("reserved", &uuid::Uuid::new_v4().to_string());
    control.claim(claim.clone()).await.unwrap();
    let session = control.state().unwrap().claims["reserved"].session.clone();
    control
        .update(|state| {
            state.sessions.get_mut(&session).unwrap().empty_since_ms = Some(0);
            Ok(())
        })
        .unwrap();
    control.reconcile_all().await.unwrap();
    assert_eq!(fixture.runtime.finishes.load(Ordering::Acquire), 0);
    assert!(control.state().unwrap().sessions[&session].empty_since_ms.is_none());
    control.cancel(claim).await.unwrap();
    control
        .update(|state| {
            state.sessions.get_mut(&session).unwrap().empty_since_ms = Some(0);
            Ok(())
        })
        .unwrap();
    // An unreachable JVM cannot confirm the session ended.
    fixture.runtime.available.store(false, Ordering::Release);
    control.reconcile_all().await.unwrap();
    let state = control.state().unwrap();
    assert!(state.sessions[&session].retired);
    assert!(!state.sessions[&session].finished);
    assert!(matches!(control.claim(request("early", &uuid::Uuid::new_v4().to_string())).await, Err(Error::Capacity)));
    fixture.runtime.available.store(true, Ordering::Release);
    eventually(|| control.state().unwrap().sessions[&session].finished).await;
    control.reconcile_all().await.unwrap();
    assert!(!control.state().unwrap().sessions.contains_key(&session));
    let next = control.claim(request("next", &uuid::Uuid::new_v4().to_string())).await.unwrap();
    assert_ne!(next.delivery.unwrap().session.unwrap().id, session);
    assert_eq!(fixture.runtime.finishes.load(Ordering::Acquire), 1);
    fixture.close().await;
}

#[tokio::test]
async fn failed_creation_frees_its_capacity_and_finish_requires_current_claim() {
    let mut fixture = Fixture::new();
    policy(&mut fixture, "reject");
    let control = fixture.control().await;
    let claim = request("failed", &uuid::Uuid::new_v4().to_string());
    fixture.runtime.failed_creation.store(true, Ordering::Release);
    assert!(control.claim(claim.clone()).await.is_err());
    control.cancel(claim).await.unwrap();
    let session = control.state().unwrap().claims["failed"].session.clone();
    control.reconcile_all().await.unwrap();
    assert!(control.state().unwrap().sessions.get(&session).is_none_or(|session| session.finished));
    fixture.runtime.failed_creation.store(false, Ordering::Release);
    let next = control.claim(request("next", &uuid::Uuid::new_v4().to_string())).await.unwrap();
    assert_ne!(next.delivery.unwrap().session.unwrap().id, session);
    fixture.close().await;

    let fixture = Fixture::new();
    let control = fixture.control().await;
    let claim = request("arrived", &uuid::Uuid::new_v4().to_string());
    let identity = control.claim(claim.clone()).await.unwrap().claim.unwrap();
    assert!(control.finish_destination(&identity).is_err());
    fixture.arrive(&control, "arrived").await;
    control.activate(identity.clone()).await.unwrap();
    let mut stale = identity.clone();
    stale.delivery_generation += 1;
    assert!(control.finish_destination(&stale).is_err());
    control.finish_destination(&identity).unwrap();
    eventually(|| control.state().unwrap().sessions.values().all(|session| session.finished)).await;
    assert!(control.finish_destination(&identity).is_err());
    fixture.close().await;
}

#[tokio::test]
async fn a_session_that_fails_to_start_is_logged_once_with_its_cause() {
    let log = tempfile::NamedTempFile::new().unwrap();
    let writer = Arc::new(log.reopen().unwrap());
    let subscriber = tracing_subscriber::fmt().with_writer(writer).with_ansi(false).finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    let fixture = Fixture::new();
    let control = fixture.control().await;
    fixture.runtime.failed_creation.store(true, Ordering::Release);
    let error = control.claim(request("failed", &uuid::Uuid::new_v4().to_string())).await.unwrap_err();
    // The player's side learns only that the claim failed.
    assert!(!error.to_string().contains("no map"));

    // The JVM keeps reporting the failure, also on the stream it opens after a reconnect.
    fixture.detach().await;
    let session = control.state().unwrap().claims["failed"].session.clone();
    let host = control.state().unwrap().sessions[&session].host.clone();
    let _replay = crate::jvm::Topic::open(&control, &host, "replay").unwrap();
    let report = chunk_proto::sync::v1::JvmReport { complete: true, ..fixture.host.report(&host) };
    for _ in 0..2 {
        control.report_jvm(&host, CREDENTIAL, "replay", &report).unwrap();
    }

    let log = std::fs::read_to_string(log.path()).unwrap();
    let failures: Vec<_> = log.lines().filter(|line| line.contains("failed to start")).collect();
    assert_eq!(failures.len(), 1, "{log}");
    for part in [
        "bridge/default session failed to start: IllegalStateException: no map named forest",
        &format!("host=\"{host}\""),
        "app=\"bridge\"",
        &format!("session={session}"),
    ] {
        assert!(failures[0].contains(part), "{}", failures[0]);
    }
}
