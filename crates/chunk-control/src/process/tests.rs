use super::*;
use std::os::unix::fs::PermissionsExt;

fn launch<'a>(release: &'a Release, app: &'a str, profile: &'a str) -> HostLaunch<'a> {
    HostLaunch { release, app, profile, startup_cache: None }
}

fn manifest_jar(manifest: &str) -> Vec<u8> {
    let mut jar = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    jar.start_file("META-INF/MANIFEST.MF", zip::write::SimpleFileOptions::default()).unwrap();
    jar.write_all(manifest.as_bytes()).unwrap();
    jar.finish().unwrap().into_inner()
}

#[tokio::test]
async fn launch_registration_is_frozen_and_only_owned_children_can_be_released() {
    let directory = tempfile::tempdir().unwrap();
    let java = directory.path().join("java");
    std::fs::write(&java, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut artifact = crate::tests::test_app();
    let unpacked = unpacked(&directory);
    let library = manifest_jar("Manifest-Version: 1.0\r\n\r\n");
    let library_path = unpacked.join(format!("libs/{:x}.jar", Sha256::digest(&library)));
    std::fs::create_dir_all(unpacked.join("libs")).unwrap();
    std::fs::write(&library_path, &library).unwrap();
    let launcher = manifest_jar(&format!(
        "Manifest-Version: 1.0\r\nClass-Path: {}\r\n\r\n",
        library_path.strip_prefix(&unpacked).unwrap().display()
    ));
    std::fs::write(unpacked.join(artifact.program.file()), &launcher).unwrap();
    artifact.sha256 = format!("{:x}", Sha256::digest(&launcher));
    let mut release = release(artifact);
    release.profiles.insert("large".into(), crate::MachineProfile { memory_mib: 1024, max_sessions: 2 });
    let host = host(directory.path(), java);
    host.configure("http://127.0.0.1:1".into()).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let process = host.launch(&id, &release, "bridge", "local").unwrap().unwrap();
    // Destinations may host an app's session on a profile other than the session's default.
    host.launch(&uuid::Uuid::new_v4().to_string(), &release, "bridge", "large").unwrap();
    host.prune(&BTreeSet::new()).unwrap();
    assert!(host.process(&id).unwrap().is_some());
    let registration = Registration { identity: process.identity.clone(), player_endpoint: "127.0.0.1:2".into() };
    let token = format!("Bearer {}", process.token);
    assert!(host.connection(&id).is_none());
    assert!(host.register("wrong-token", registration.clone()).is_err());
    let changed = JvmIdentity { app: "changed".into(), ..process.identity.clone() };
    assert!(host.register(&token, Registration { identity: changed, ..registration.clone() }).is_err());
    host.register(&token, registration.clone()).unwrap();
    host.register(&token, registration.clone()).unwrap();
    assert!(host.register(&token, Registration { player_endpoint: "127.0.0.1:3".into(), ..registration }).is_err());
    assert!(matches!(host.ensure(&id, &launch(&release, "changed", "local")).await, Ok(Progress::Failed(_))));
    assert!(matches!(host.ensure(&id, &launch(&release, "bridge", "local")).await, Ok(Progress::Ready(_))));
    assert!(host.release(&id).await.unwrap());
    assert!(host.stopped(&id));
    assert!(matches!(host.ensure(&id, &launch(&release, "bridge", "local")).await, Ok(Progress::Failed(_))));
    assert!(host.release(&id).await.unwrap());
    let stale = uuid::Uuid::new_v4().to_string();
    std::fs::write(host.path(&stale, "launch").unwrap(), b"").unwrap();
    let held = File::open(host.path(&stale, "launch").unwrap()).unwrap();
    held.lock().unwrap();
    assert!(!host.release(&stale).await.unwrap());
    assert!(!host.stopped(&stale));
    let invalid = uuid::Uuid::new_v4().to_string();
    let jar = unpacked.join("app.jar");
    std::fs::write(&jar, b"changed artifact").unwrap();
    assert!(matches!(host.ensure(&invalid, &launch(&release, "bridge", "local")).await, Ok(Progress::Failed(_))));
    assert!(!host.path(&invalid, "launch").unwrap().exists());
    assert!(host.release(&invalid).await.unwrap());
    assert!(host.stopped(&invalid));
    std::fs::write(&jar, &launcher).unwrap();
    assert!(matches!(host.ensure(&invalid, &launch(&release, "bridge", "local")).await, Ok(Progress::Failed(_))));
    // A classpath JAR replaced under its digest name no longer matches the app identity.
    let replaced = uuid::Uuid::new_v4().to_string();
    std::fs::write(&library_path, manifest_jar("Manifest-Version: 1.0\r\nCreated-By: replacement\r\n\r\n")).unwrap();
    assert!(matches!(
        host.ensure(&replaced, &launch(&release, "bridge", "local")).await,
        Ok(Progress::Failed(reason)) if reason.ends_with("app classpath digest mismatch")
    ));
    assert!(!host.path(&replaced, "launch").unwrap().exists());
    std::fs::write(&library_path, &library).unwrap();
    let failed_log = uuid::Uuid::new_v4().to_string();
    std::fs::create_dir(host.path(&failed_log, "jvm.log").unwrap()).unwrap();
    assert!(matches!(host.ensure(&failed_log, &launch(&release, "bridge", "local")).await, Ok(Progress::Failed(_))));
    assert!(host.stopped(&failed_log));
    assert!(host.release(&failed_log).await.unwrap());
    std::fs::remove_dir(host.path(&failed_log, "jvm.log").unwrap()).unwrap();
    assert_stopped_hosts_are_pruned(&host, &invalid, &stale).await;
    drop(held);
}

#[tokio::test]
async fn jvms_learn_the_machines_private_address_the_environments_name_and_their_assets() {
    let directory = tempfile::tempdir().unwrap();
    let java = directory.path().join("java");
    let script = "#!/bin/sh\necho \"$CHUNK_PLAYER_ADDRESS $CHUNK_ENVIRONMENT_NAME\"\ncat \"$CHUNK_ASSETS/shared/game.json\"\n\
                  exec sleep 60\n";
    std::fs::write(&java, script).unwrap();
    std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut artifact = crate::tests::test_app();
    let jar = manifest_jar("Manifest-Version: 1.0\r\n\r\n");
    std::fs::write(unpacked(&directory).join(artifact.program.file()), &jar).unwrap();
    artifact.sha256 = format!("{:x}", Sha256::digest(&jar));
    let mut release = release(artifact);
    let store = chunk_build::assets::Store::new(directory.path().join("assets"));
    let sha256 = format!("{:x}", Sha256::digest(b"{}\n"));
    store.insert(&sha256, b"{}\n").unwrap();
    let mut revision = release.assets.revision(&store).unwrap();
    revision.shared.insert("game.json".into(), chunk_contract::AssetBlob { sha256, size: 3 });
    store.write_revision(&revision).unwrap();
    release.assets = crate::DeploymentAssets::new(&revision, chunk_contract::AssetContract::default(), None);
    let host = ProcessHost::new(ProcessHostConfig {
        environment_name: Some("prod".into()),
        ..config(directory.path(), java, Some("fdaa::2".parse().unwrap()))
    });
    host.configure("http://127.0.0.1:1".into()).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let process = host.launch(&id, &release, "bridge", "local").unwrap().unwrap();
    let log = host.path(&id, "jvm.log").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(&log).unwrap().lines().count() < 2 {
        assert!(Instant::now() < deadline, "the JVM logged its player address and assets");
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "fdaa::2 prod\n{}\n");
    let registration =
        |endpoint: &str| Registration { identity: process.identity.clone(), player_endpoint: endpoint.into() };
    let token = format!("Bearer {}", process.token);
    for refused in ["[fdaa::3]:25565", "10.0.0.2:25565", "[fdaa::2]:0"] {
        assert!(host.register(&token, registration(refused)).is_err(), "{refused}");
    }
    host.register(&token, registration("[fdaa::2]:25565")).unwrap();
    assert!(host.release(&id).await.unwrap());
}

#[tokio::test]
async fn a_native_app_runs_without_java_on_the_platform_it_was_built_for() {
    let directory = tempfile::tempdir().unwrap();
    let mut artifact = crate::tests::test_app();
    let program = b"#!/bin/sh\necho \"$CHUNK_APP_ID\"\nexec sleep 60\n";
    let native = |platform: &str| chunk_contract::Program::Native {
        executable: "apps/bridge/program".into(),
        platform: platform.into(),
    };
    artifact.program = native(&chunk_contract::platform());
    artifact.sha256 = format!("{:x}", Sha256::digest(program));
    let path = unpacked(&directory).join(artifact.program.file());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, program).unwrap();
    let mut release = release(artifact);
    let host = host(directory.path(), "no-java".into());
    host.configure("http://127.0.0.1:1".into()).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    host.launch(&id, &release, "bridge", "local").unwrap().unwrap();
    let log = host.path(&id, "jvm.log").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(&log).unwrap() != "bridge\n" {
        assert!(Instant::now() < deadline, "the app logged its ID");
        sleep(Duration::from_millis(10)).await;
    }
    assert!(host.release(&id).await.unwrap());

    release.apps.get_mut("bridge").unwrap().program = native("other");
    let elsewhere = uuid::Uuid::new_v4().to_string();
    let error = host.launch(&elsewhere, &release, "bridge", "local").err().unwrap();
    assert!(error.to_string().contains("another platform"), "{error}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_native_app_that_outgrows_its_profile_is_stopped() {
    let directory = tempfile::tempdir().unwrap();
    let mut artifact = crate::tests::test_app();
    let program = b"#!/bin/sh\nheld=$(head -c 150000000 /dev/zero | tr '\\0' x)\nread -r _\nsleep 60\n";
    artifact.program = chunk_contract::Program::Native {
        executable: "apps/bridge/program".into(),
        platform: chunk_contract::platform(),
    };
    artifact.sha256 = format!("{:x}", Sha256::digest(program));
    let path = unpacked(&directory).join(artifact.program.file());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, program).unwrap();
    let mut release = release(artifact);
    for (profile, memory_mib) in [("small", 128), ("large", 1024)] {
        release.profiles.insert(profile.into(), crate::MachineProfile { memory_mib, max_sessions: 1 });
    }
    let host = host(directory.path(), "no-java".into());
    host.configure("http://127.0.0.1:1".into()).unwrap();
    let [small, large] = ["small", "large"].map(|profile| {
        let id = uuid::Uuid::new_v4().to_string();
        host.launch(&id, &release, "bridge", profile).unwrap().unwrap();
        id
    });
    assert!(host.exits(&small, Duration::from_secs(20)).await);
    assert!(!host.stopped(&large));
    assert!(host.release(&large).await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authentication_does_not_wait_for_a_launch_reading_its_artifact() {
    let directory = tempfile::tempdir().unwrap();
    let java = directory.path().join("java");
    std::fs::write(&java, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut artifact = crate::tests::test_app();
    let jar = manifest_jar("Manifest-Version: 1.0\r\n\r\n");
    artifact.sha256 = format!("{:x}", Sha256::digest(&jar));
    // Reading the artifact blocks until the test writes it, as a slow disk would.
    let path = unpacked(&directory).join(artifact.program.file());
    assert!(std::process::Command::new("mkfifo").arg(&path).status().unwrap().success());
    let release = release(artifact);
    let host = Arc::new(host(directory.path(), java));
    host.configure("http://127.0.0.1:1".into()).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let launching = tokio::task::spawn_blocking({
        let (host, id, release) = (host.clone(), id.clone(), release.clone());
        move || host.launch(&id, &release, "bridge", "local")
    });
    while !host.processes.lock().unwrap().launching.contains(&id) {
        sleep(Duration::from_millis(5)).await;
    }
    assert!(host.authenticate("unknown").is_none());
    // The launch under way is this host's own: neither another launch nor an unowned one.
    assert!(host.launch(&id, &release, "bridge", "local").unwrap().is_none());
    assert!(!host.stopped(&id));
    assert!(!host.unresolved(&id));
    assert!(!host.release(&id).await.unwrap());
    std::fs::write(&path, &jar).unwrap();
    let process = launching.await.unwrap().unwrap().unwrap();
    assert_eq!(host.authenticate(&process.token), Some(id.clone()));
    assert!(host.release(&id).await.unwrap());
}

async fn assert_stopped_hosts_are_pruned(host: &ProcessHost, retained: &str, unconfirmed: &str) {
    // The unconfirmed launch's JVM may still run.
    assert!(matches!(host.shutdown().await, Err(Error::Unresolved(_))));
    host.prune(&BTreeSet::from([retained.into()])).unwrap();
    assert!(host.stopped(retained));
    host.prune(&BTreeSet::new()).unwrap();
    let processes = host.processes.lock().unwrap();
    assert!(processes.running.is_empty());
    assert!(processes.failed.is_empty());
    assert!(!host.path(retained, "exit").unwrap().exists());
    assert!(host.path(unconfirmed, "launch").unwrap().exists());
}

#[tokio::test]
async fn a_jvm_whose_host_crashed_after_registration_re_attaches_by_its_launch_record() {
    let directory = tempfile::tempdir().unwrap();
    let java = directory.path().join("java");
    // The JVM closes its stdin, as app code calling `System.in.close()` does, logs its PID, and ignores requests to
    // stop.
    std::fs::write(&java, "#!/bin/sh\nexec 0<&-\necho $$\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut artifact = crate::tests::test_app();
    let jar = manifest_jar("Manifest-Version: 1.0\r\n\r\n");
    std::fs::write(unpacked(&directory).join(artifact.program.file()), &jar).unwrap();
    artifact.sha256 = format!("{:x}", Sha256::digest(&jar));
    let release = release(artifact);
    let crashed = host(directory.path(), java.clone());
    crashed.configure("http://127.0.0.1:1".into()).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let process = crashed.launch(&id, &release, "bridge", "local").unwrap().unwrap();
    // Registered over sync, the JVM serves no control endpoint.
    let registration = Registration { identity: process.identity.clone(), player_endpoint: "127.0.0.1:2".into() };
    crashed.register(&format!("Bearer {}", process.token), registration.clone()).unwrap();
    // Control dies after acknowledging registration and before committing anything; the JVM survives.
    std::mem::forget(crashed);

    let host = host(directory.path(), java);
    assert!(host.unresolved(&id));
    assert_eq!(host.unowned().unwrap(), BTreeSet::from([id.clone()]));
    // Until re-attached, only the launch record knows the JVM's credential.
    assert_eq!((host.authenticate(&process.token), host.unadopted(&process.token)), (None, Some(id.clone())));
    assert!(host.unadopted("another-credential").is_none());
    assert!(host.adopt("another-credential", registration.clone()).is_err());
    let mut changed = registration.clone();
    changed.identity.process_id = "another-process".into();
    assert!(host.adopt(&process.token, changed).is_err());
    assert!(host.unresolved(&id));
    host.adopt(&process.token, registration.clone()).unwrap();
    assert!(!host.unresolved(&id));
    assert!(host.unowned().unwrap().is_empty());
    assert_eq!((host.authenticate(&process.token), host.unadopted(&process.token)), (Some(id.clone()), None));
    assert_eq!(host.connection(&id).unwrap().token, process.token);
    assert!(host.adopt(&process.token, registration).is_err());
    assert!(!host.stopped(&id));
    // Without evidence that its PID still names the JVM, the JVM is never killed, and the release stays unresolved.
    // On Linux the recorded PID's process started at another time; elsewhere no PID was recorded.
    let record = host.path(&id, "pid").unwrap();
    #[cfg(target_os = "linux")]
    let spawned = {
        let spawned = std::fs::read(&record).unwrap();
        let mut reused: serde_json::Value = serde_json::from_slice(&spawned).unwrap();
        reused["started"] = (reused["started"].as_u64().unwrap() + 1).into();
        std::fs::write(&record, serde_json::to_vec(&reused).unwrap()).unwrap();
        spawned
    };
    #[cfg(not(target_os = "linux"))]
    assert!(!record.exists());
    assert!(!host.release(&id).await.unwrap());
    assert!(!host.stopped(&id));
    #[cfg(target_os = "linux")]
    {
        // The JVM ignores its stop, so the host kills it after the grace; only its launch marker's lock confirms the
        // exit.
        std::fs::write(&record, &spawned).unwrap();
        let releasing = Instant::now();
        assert!(host.release(&id).await.unwrap());
        assert!(releasing.elapsed() >= EXIT_GRACE);
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Once the JVM exits, its launch marker's lock confirms it.
        let log = std::fs::read_to_string(host.path(&id, "jvm.log").unwrap()).unwrap();
        assert!(std::process::Command::new("kill").arg(log.trim()).status().unwrap().success());
        assert!(host.release(&id).await.unwrap());
    }
    assert!(host.stopped(&id));
}

/// The test environment's release `build`, running `artifact`.
fn release(artifact: chunk_contract::AppArtifact) -> Release {
    Release {
        apps: BTreeMap::from([("bridge".into(), artifact)]),
        deployment: chunk_proto::control::v1::DeploymentRef { environment: "test".into(), deployment: "build".into() },
        profiles: BTreeMap::from([("local".into(), crate::MachineProfile { memory_mib: 512, max_sessions: 2 })]),
        ..crate::tests::release()
    }
}

/// A host in `directory` that launches releases with `java`.
fn host(directory: &std::path::Path, java: std::path::PathBuf) -> ProcessHost {
    ProcessHost::new(config(directory, java, None))
}

/// The configuration of a host as [`host`] makes, on a machine whose private address is `private_address`.
fn config(
    directory: &std::path::Path,
    java: std::path::PathBuf,
    private_address: Option<std::net::IpAddr>,
) -> ProcessHostConfig {
    ProcessHostConfig {
        directory: directory.join("nodes"),
        releases: directory.join("releases"),
        assets: directory.join("assets"),
        java,
        environment: "test".into(),
        environment_name: None,
        private_address,
    }
}

/// Where a host in `directory` finds the tests' release unpacked.
fn unpacked(directory: &tempfile::TempDir) -> std::path::PathBuf {
    let path = directory.path().join("releases").join(crate::tests::release().release_id);
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// A host that launches nothing in `directory`.
fn idle_host(directory: &tempfile::TempDir) -> ProcessHost {
    host(directory.path(), directory.path().join("java"))
}

/// Publishes a launch marker for a new host ID, returning the lock control holds until it spawns the JVM.
fn marked(host: &ProcessHost, directory: &tempfile::TempDir) -> (String, File) {
    let id = uuid::Uuid::new_v4().to_string();
    let record = LaunchRecord {
        process_id: "jvm".into(),
        generation: 1,
        token_sha256: digest("token"),
        control_endpoint: String::new(),
    };
    std::fs::create_dir_all(directory.path().join("nodes")).unwrap();
    let lock = host.record_launch(&id, &record).unwrap();
    (id, lock)
}

/// Whether `host` confirms `id` stopped within a second. A process another test forks holds a copy of every open lock
/// until it executes its program.
fn confirmed_stopped(host: &ProcessHost, id: &str) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while !host.stopped(id) {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

#[test]
fn a_launch_is_unresolved_while_a_process_holds_its_lock_and_confirmed_exited_once_none_does() {
    let directory = tempfile::tempdir().unwrap();
    let host = idle_host(&directory);
    let (id, lock) = marked(&host, &directory);
    let mut child = std::process::Command::new("sleep").arg("60").stdin(Stdio::from(lock)).spawn().unwrap();
    assert!(!host.stopped(&id));
    assert_eq!(host.unowned().unwrap(), BTreeSet::from([id.clone()]));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(confirmed_stopped(&host, &id));
    assert!(host.path(&id, "exit").unwrap().is_file());
    assert!(host.unowned().unwrap().is_empty());
}

#[test]
fn a_launch_interrupted_before_its_spawn_is_confirmed_exited() {
    let directory = tempfile::tempdir().unwrap();
    let host = idle_host(&directory);
    let (id, lock) = marked(&host, &directory);
    assert!(host.unresolved(&id));
    // Control stops before spawning, which releases its lock.
    drop(lock);
    assert!(confirmed_stopped(&host, &id));
}

#[test]
fn a_launch_whose_marker_cannot_be_looked_up_stays_unresolved() {
    let directory = tempfile::tempdir().unwrap();
    let host = idle_host(&directory);
    let (id, lock) = marked(&host, &directory);
    drop(lock);
    let nodes = directory.path().join("nodes");
    std::fs::set_permissions(&nodes, std::fs::Permissions::from_mode(0o000)).unwrap();
    let unresolved = host.unresolved(&id);
    std::fs::set_permissions(&nodes, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(unresolved);
}

#[tokio::test]
async fn a_launch_marker_without_a_record_is_never_adopted() {
    let directory = tempfile::tempdir().unwrap();
    let host = idle_host(&directory);
    let id = uuid::Uuid::new_v4().to_string();
    let registration = Registration {
        identity: JvmIdentity { host: id.clone(), app: "bridge".into(), ..JvmIdentity::default() },
        player_endpoint: "127.0.0.1:2".into(),
    };
    assert!(host.adopt("credential", registration.clone()).is_err());
    std::fs::create_dir_all(directory.path().join("nodes")).unwrap();
    std::fs::write(host.path(&id, "launch").unwrap(), b"").unwrap();
    assert!(host.adopt("credential", registration).is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_jvm_whose_pid_cannot_be_recorded_never_starts() {
    let directory = tempfile::tempdir().unwrap();
    let (java, started) = (directory.path().join("java"), directory.path().join("started"));
    std::fs::write(&java, format!("#!/bin/sh\ntouch {}\nexec sleep 60\n", started.display())).unwrap();
    std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut artifact = crate::tests::test_app();
    let jar = manifest_jar("Manifest-Version: 1.0\r\n\r\n");
    std::fs::write(unpacked(&directory).join(artifact.program.file()), &jar).unwrap();
    artifact.sha256 = format!("{:x}", Sha256::digest(&jar));
    let host = host(directory.path(), java);
    host.configure("http://127.0.0.1:1".into()).unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    std::fs::create_dir_all(host.path(&id, "pid").unwrap()).unwrap();
    assert!(matches!(host.ensure(&id, &launch(&release(artifact), "bridge", "local")).await, Ok(Progress::Failed(_))));
    assert!(host.stopped(&id));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!started.exists());
}
