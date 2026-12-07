use crate::engine::Limits;
use serde_json::{Value, json};

use super::{call, console_logs, id, open};
use crate::{Backend, Call, GroupSubscription, engine::DeploymentId};

const SOURCE: &str = r"
export function board(ctx) {
  console.log('evaluated board');
  const coins = ctx.db.get('profiles', 'board')?.coins ?? 0;
  return coins > 1 ? ctx.caller.player : coins;
}
export function clock() { return Date.now(); }
export function put(ctx, args) { ctx.db.put('profiles', args.id, args.value); return null; }
";

fn player(name: &str) -> Call {
    let mut call = call("board", json!({}));
    call.caller = json!({ "player": name }).into();
    call
}

/// The deployment whose evaluations of `board` [`evaluated`] counts.
const SHARED: &str = "shared-evaluations";

/// How many times deployment [`SHARED`] has evaluated `board`.
fn evaluated() -> usize {
    let deployment = format!("deployment=\"{SHARED}\"");
    console_logs().lines().filter(|line| line.contains(&deployment) && line.contains("evaluated board")).count()
}

fn shared(mut call: Call) -> Call {
    call.deployment = DeploymentId::new(SHARED).unwrap();
    call
}

async fn put(backend: &Backend, key: &str, coins: i64) {
    let arguments = json!({"id": key, "value": {"coins": coins}});
    backend.mutate(format!("{key}-{coins}"), call("put", arguments)).await.unwrap();
}

async fn put_shared(backend: &Backend, key: &str, coins: i64) {
    let arguments = json!({"id": key, "value": {"coins": coins}});
    backend.mutate(format!("{key}-{coins}"), shared(call("put", arguments))).await.unwrap();
}

async fn results(group: &mut GroupSubscription) -> Vec<Value> {
    let update = group.next().await.unwrap();
    update.results.into_iter().map(|result| serde_json::from_slice(&result.unwrap()).unwrap()).collect()
}

#[tokio::test]
async fn identical_subscriptions_share_one_evaluation_until_they_read_the_caller() {
    let directory = tempfile::tempdir().unwrap();
    // One read engine, so the evaluation counter covers every query.
    let backend = Backend::with_workers("local".into(), Box::new(open(&directory)), 1, 1).unwrap();
    console_logs();
    let deployment = DeploymentId::new(SHARED).unwrap();
    backend.register(deployment, crate::tests::module(SOURCE), Limits::default()).await.unwrap();
    put_shared(&backend, "board", 1).await;
    let mut groups = Vec::new();
    for group in 0..3 {
        let calls = (0..4).map(|index| shared(player(&format!("p{}", group * 4 + index)))).collect();
        groups.push(backend.subscribe_group(calls).await.unwrap());
    }
    for group in &mut groups {
        assert_eq!(results(group).await, vec![json!(1); 4]);
    }
    assert_eq!(evaluated(), 1);

    // Unrelated commits rerun nothing.
    put_shared(&backend, "other", 5).await;
    assert_eq!(evaluated(), 1);

    // Now the query reads its caller: every subscriber gets its own evaluation.
    put_shared(&backend, "board", 2).await;
    for (index, group) in groups.iter_mut().enumerate() {
        let expected: Vec<_> = (0..4).map(|player| json!(format!("p{}", index * 4 + player))).collect();
        assert_eq!(results(group).await, expected);
    }
    assert_eq!(evaluated(), 1 + 12);

    // A new subscriber with a known caller joins that caller's query.
    let mut late = backend.subscribe_group(vec![shared(player("p0")), shared(player("p0"))]).await.unwrap();
    assert_eq!(results(&mut late).await, vec![json!("p0"); 2]);
    assert_eq!(evaluated(), 1 + 12);
}

#[tokio::test]
async fn cached_results_that_read_the_time_rerun_with_every_commit() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::new("local".into(), Box::new(open(&directory))).unwrap();
    backend.register(id(), crate::tests::module(SOURCE), Limits::default()).await.unwrap();
    let mut group = backend.subscribe_group(vec![call("clock", json!({})), player("p0")]).await.unwrap();
    let [before, coins] = <[Value; 2]>::try_from(results(&mut group).await).unwrap();
    assert_eq!(coins, json!(0));
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    put(&backend, "board", 1).await;
    let [after, coins] = <[Value; 2]>::try_from(results(&mut group).await).unwrap();
    assert_eq!(coins, json!(1));
    assert!(after.as_i64() > before.as_i64(), "the clock kept its old snapshot time: {before} then {after}");
}
