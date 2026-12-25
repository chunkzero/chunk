use std::time::Duration;

use crate::engine::Limits;
use serde_json::json;

use super::{call, id, open};
use crate::{Backend, Budgets, Error, Limit};

const SOURCE: &str = r"
export function slow(ctx, args) { let total = 0; for (let i = 0; i < args.n; i++) total += i; return total; }
export function fast() { return 1; }
";

#[tokio::test]
async fn queries_are_refused_once_queued_ones_wait_too_long_for_a_read_engine() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::with_workers("local".into(), Box::new(open(&directory)), 1, 1).unwrap();
    backend.register(id(), crate::tests::module(SOURCE), Limits::default()).await.unwrap();
    let slow: Vec<_> = (0..40)
        .map(|_| {
            let backend = backend.clone();
            tokio::spawn(async move { backend.query(call("slow", json!({"n": 50_000_000}))).await })
        })
        .collect();
    // Probes that are admitted wait behind the slow queries; dropping them cancels.
    let mut refused = None;
    for _ in 0..200 {
        if let Ok(Err(error)) =
            tokio::time::timeout(Duration::from_millis(20), backend.query(call("fast", json!({})))).await
        {
            refused = Some(error);
            break;
        }
    }
    assert!(matches!(refused, Some(Error::Overloaded(Limit::ReadQueue))), "{refused:?}");
    for query in slow {
        query.abort();
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while backend.query(call("fast", json!({}))).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queries run again once the slow ones are gone");
}

#[tokio::test]
async fn oversized_mutation_operation_ids_are_rejected_before_enqueue() {
    let (backend, mut incoming, memory) = Backend::held_ingress();
    let mut mutation = Box::pin(backend.mutate("x".repeat(1024 * 1024), call("bump", json!({"id": "p"}))));
    std::future::poll_fn(|cx| {
        assert!(
            matches!(mutation.as_mut().poll(cx), std::task::Poll::Ready(Err(Error::Invalid("operation identity")))),
            "oversized mutation operation ID was retained before validation"
        );
        std::task::Poll::Ready(())
    })
    .await;
    assert!(incoming.try_recv().is_err(), "invalid operation must never enter the actor queue");
    assert_eq!(memory.available_permits(), crate::Budgets::testing().requests);
}

pub(crate) fn assert_request_charge(memory: &tokio::sync::Semaphore, payload: usize) {
    let charged = crate::Budgets::testing().requests - memory.available_permits();
    let required = crate::limits::REQUEST_OVERHEAD + payload;
    assert!(charged >= required, "retained request charged {charged} bytes, but needs at least {required} bytes");
}

#[tokio::test]
async fn mutation_admission_charges_retained_operation_ids() {
    let (backend, _incoming, memory) = Backend::held_ingress();
    let operation = "x".repeat(256);
    let call = call("bump", json!({"id": "p"}));
    let bytes = operation.len() + call.arguments.as_str().len() + call.caller.as_str().len();
    let mut mutation = Box::pin(backend.mutate(operation, call));
    super::pending(mutation.as_mut()).await;
    assert_request_charge(&memory, bytes);
}

#[tokio::test]
async fn action_status_admission_charges_retained_ids_and_callers() {
    let (backend, _incoming, memory) = Backend::held_ingress();
    let id = crate::ActionId { incarnation: "test-incarnation".into(), sequence: 1 };
    let caller: crate::engine::Json = json!({"player": "x".repeat(4096)}).into();
    let bytes = id.incarnation.len() + caller.as_str().len();
    let mut status = Box::pin(backend.action_status(id, caller));
    super::pending(status.as_mut()).await;
    assert_request_charge(&memory, bytes);
}

#[tokio::test]
async fn job_status_admission_charges_retained_ids_and_callers() {
    let (backend, _incoming, memory) = Backend::held_ingress();
    let id = "j".repeat(256);
    let caller: crate::engine::Json = json!({"player": "x".repeat(4096)}).into();
    let bytes = id.len() + caller.as_str().len();
    let mut status = Box::pin(backend.job(id, caller));
    super::pending(status.as_mut()).await;
    assert_request_charge(&memory, bytes);
}

#[tokio::test]
async fn forget_job_admission_charges_retained_ids_and_callers() {
    let (backend, _incoming, memory) = Backend::held_ingress();
    let id = "j".repeat(256);
    let caller: crate::engine::Json = json!({"player": "x".repeat(4096)}).into();
    let bytes = id.len() + caller.as_str().len();
    let mut forgotten = Box::pin(backend.forget_job(id, caller));
    super::pending(forgotten.as_mut()).await;
    assert_request_charge(&memory, bytes);
}

#[test]
fn cgroup_limits_take_the_strictest_group_up_to_the_controller_mount() {
    use std::{io, path::Path};
    const GIB: usize = 1024 * 1024 * 1024;
    const UNREADABLE: &str = "<unreadable>";
    let read = |files: &[(&str, &str)], path: &Path| match files.iter().find(|(file, _)| Path::new(file) == path) {
        None => Err(io::ErrorKind::NotFound.into()),
        Some((_, UNREADABLE)) => Err(io::ErrorKind::PermissionDenied.into()),
        Some((_, text)) => Ok((*text).to_owned()),
    };
    // Memory on a 64 GiB machine; `None` falls back to the budget's floor.
    let memory = |mountinfo: &str, groups: &str, files: &[(&str, &str)]| {
        let proc = [("/proc/meminfo", "MemTotal:       67108864 kB\n"), ("/proc/self/mountinfo", mountinfo)];
        let files: Vec<_> =
            proc.into_iter().chain([("/proc/self/cgroup", groups)]).chain(files.iter().copied()).collect();
        crate::limits::machine_memory(|path| read(&files, path))
    };
    let v2 = "30 23 0:26 / /sys/fs/cgroup rw,nosuid shared:4 - cgroup2 cgroup2 rw,nsdelegate\n";
    // The hierarchy's root has no `memory.max`, nor a `cgroup.type`.
    let root = ("/sys/fs/cgroup/cgroup.controllers", "cpu memory pids\n");
    let parent = ("/sys/fs/cgroup/parent/memory.max", "2147483648\n");
    assert_eq!(
        memory(v2, "0::/parent/leaf\n", &[root, parent, ("/sys/fs/cgroup/parent/leaf/memory.max", "4294967296\n")]),
        Some(2 * GIB)
    );
    assert_eq!(
        memory(v2, "0::/parent/leaf\n", &[root, parent, ("/sys/fs/cgroup/parent/leaf/memory.max", "max\n")]),
        Some(2 * GIB)
    );
    assert_eq!(memory(v2, "0::/\n", &[root]), Some(64 * GIB));
    // A group whose parent doesn't enable the memory controller has no memory files.
    let uncontrolled = ("/sys/fs/cgroup/parent/leaf/cgroup.controllers", "cpu pids\n");
    assert_eq!(memory(v2, "0::/parent/leaf\n", &[root, parent, uncontrolled]), Some(2 * GIB));
    // Mountinfo escapes spaces in mount roots and mount points.
    assert_eq!(
        memory(
            "30 23 0:26 /pods\\040a /mnt/cgroup\\040memory rw - cgroup2 cgroup2 rw\n",
            "0::/pods a/leaf\n",
            &[("/mnt/cgroup memory/memory.max", "max\n"), ("/mnt/cgroup memory/leaf/memory.max", "1073741824\n")]
        ),
        Some(GIB)
    );
    // A v1 memory controller mounted from inside the hierarchy, beside other controllers.
    let v1 = "34 25 0:29 / /sys/fs/cgroup/cpu rw shared:14 - cgroup cgroup rw,cpu,cpuacct\n\
              35 25 0:30 /pods /mnt/memory rw,nosuid shared:15 - cgroup cgroup rw,memory\n";
    let groups = "5:cpu,cpuacct:/elsewhere\n4:memory:/pods/pod\n1:name=systemd:/pods/pod\n0::/\n";
    let unlimited = "9223372036854771712";
    let v1_files = [
        ("/sys/fs/cgroup/cpu/memory.limit_in_bytes", "1"),
        ("/mnt/memory/memory.limit_in_bytes", unlimited),
        ("/mnt/memory/pod/memory.limit_in_bytes", "1073741824"),
        ("/mnt/memory/pod/memory.stat", "hierarchical_memory_limit 9223372036854771712\n"),
    ];
    assert_eq!(memory(v1, groups, &v1_files), Some(GIB));
    // The subtree mount hides `/`, whose limit only the group's hierarchical limit reveals.
    let hidden = [
        ("/mnt/memory/memory.limit_in_bytes", unlimited),
        ("/mnt/memory/pod/memory.limit_in_bytes", unlimited),
        ("/mnt/memory/pod/memory.stat", "cache 0\nhierarchical_memory_limit 2147483648\nrss 0\n"),
    ];
    assert_eq!(memory(v1, groups, &hidden), Some(2 * GIB));
    // Unknown limits fall back to the floor rather than the machine's memory.
    assert_eq!(crate::limits::machine_memory(|path| read(&[], path)), None);
    assert_eq!(memory(v2, "", &[]), None);
    assert_eq!(memory(v2, groups, &[]), None);
    assert_eq!(memory(v1, "0::/parent/leaf\n", &[]), None);
    assert_eq!(memory(v2, "0::/../outside\n", &[]), None);
    assert_eq!(memory(v1, "4:memory:/elsewhere/pod\n", &[]), None);
    assert_eq!(memory(v2, "0::/parent/leaf\n", &[(parent.0, UNREADABLE)]), None);
    // Missing files are unknown, as when the process moved and its old group was removed.
    assert_eq!(memory(v2, "0::/parent/leaf\n", &[root]), None);
    assert_eq!(memory(v2, "0::/parent/leaf\n", &[root, parent]), None);
    assert_eq!(memory(v2, "0::/\n", &[root, ("/sys/fs/cgroup/cgroup.type", "domain\n")]), None);
    assert_eq!(memory(v1, groups, &v1_files[..3]), None);
    assert_eq!(memory(v2, "0::/parent/leaf\n", &[(parent.0, "2 GiB")]), None);
    assert_eq!(memory(v1, groups, &[("/mnt/memory/pod/memory.stat", UNREADABLE)]), None);
    assert_eq!(memory(v1, groups, &[("/mnt/memory/pod/memory.stat", "cache 0\n")]), None);
}

#[test]
fn budgets_from_a_small_limit_leave_room_and_give_every_component_a_usable_floor() {
    const MIB: usize = 1024 * 1024;
    let parts = |budgets: Budgets| {
        let Budgets {
            requests,
            mutations,
            subscriptions,
            actions,
            sends,
            retained,
            history,
            recent,
            jobs,
            system,
            cache,
        } = budgets;
        [requests, mutations, subscriptions, actions, sends, retained, history, recent, jobs, system, cache]
    };
    for memory in [256 * MIB, 1024 * MIB] {
        let budgets = Budgets::new(memory);
        assert!(parts(budgets).iter().sum::<usize>() <= memory * 7 / 10, "{memory}: {budgets:?}");
        // Thirty-two live actions on a runner, and four thousand retained jobs.
        assert!(budgets.actions >= 32 * crate::limits::REMOTE_ACTION_BYTES && budgets.job_limits().jobs >= 4096);
    }
    let floors = Budgets::new(16 * MIB);
    assert!(parts(floors).iter().all(|&budget| budget >= MIB), "{floors:?}");
    // One mutation of the largest writes always fits.
    assert_eq!(floors.mutations, 20 * MIB);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mutations_are_refused_while_the_log_lags_behind_object_storage_until_uploads_catch_up() {
    let directory = tempfile::tempdir().unwrap();
    // Uploads wait five seconds for later commits, so a commit's entry stays pending until a flush.
    let replication = chunk_store::Replication::new(std::sync::Arc::new(Bucket::default())).with_lag_limit(1);
    let path = directory.path().join("data.db");
    let (mut store, replicator) = chunk_store::SqliteStore::open_replicated(path, "local", replication).unwrap();
    chunk_store::Storage::apply_schema(&mut store, &super::schema()).unwrap();
    let replicator = std::sync::Arc::new(replicator);
    let flush = || {
        let replicator = replicator.clone();
        async move { tokio::task::spawn_blocking(move || replicator.flush()).await.unwrap().unwrap() }
    };
    let backend = Backend::with_workers("local".into(), Box::new(store), 1, 1).unwrap();
    backend.register(id(), crate::tests::module(super::SOURCE), Limits::default()).await.unwrap();
    flush().await;

    backend.mutate("a".into(), call("bump", json!({"id": "p"}))).await.unwrap();
    let refused = backend.mutate("b".into(), call("bump", json!({"id": "p"}))).await;
    assert!(matches!(refused, Err(Error::Overloaded(Limit::Durability))), "{refused:?}");
    flush().await;
    backend.mutate("b".into(), call("bump", json!({"id": "p"}))).await.unwrap();
    tokio::task::spawn_blocking(move || drop(backend)).await.unwrap();
}

/// Object storage in memory.
#[derive(Default)]
struct Bucket(std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>);

impl chunk_store::ObjectStorage for Bucket {
    fn put(&self, key: &str, bytes: Vec<u8>) -> std::io::Result<()> {
        self.0.lock().unwrap().insert(key.into(), bytes);
        Ok(())
    }

    fn create(&self, key: &str, bytes: Vec<u8>) -> std::io::Result<bool> {
        let mut objects = self.0.lock().unwrap();
        if objects.contains_key(key) {
            return Ok(false);
        }
        objects.insert(key.into(), bytes);
        Ok(true)
    }

    fn get(&self, key: &str) -> std::io::Result<Vec<u8>> {
        self.0.lock().unwrap().get(key).cloned().ok_or_else(|| std::io::ErrorKind::NotFound.into())
    }

    fn list(&self, prefix: &str) -> std::io::Result<Vec<chunk_store::Listed>> {
        let prefix = format!("{prefix}/");
        let objects = self.0.lock().unwrap();
        let listed = objects.iter().filter(|(key, _)| key.starts_with(&prefix)).map(|(key, bytes)| {
            chunk_store::Listed { key: key.clone(), size: bytes.len() as u64, modified: std::time::SystemTime::now() }
        });
        Ok(listed.collect())
    }

    fn delete(&self, key: &str) -> std::io::Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
}
