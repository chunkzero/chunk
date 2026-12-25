use std::sync::Arc;

use chunk_contract::{
    Contracts, DatabaseSchema, Deployment, Function, FunctionKind, Migration, MigrationKind, MigrationTable, Schema,
    Visibility,
};
use chunk_store::{SqliteStore, Storage};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc, oneshot};

use super::MAX_EXECUTIONS;
use crate::{
    Error, Limit, Result,
    actor::{Actor, Evaluated, State, workers::Ticket},
    engine::{Cancellation, DeploymentId, Limits},
    service::{Call, Command, Event, Request, Update},
};

const SOURCE: &str = r"
export function bump(ctx, args) {
  const coins = (ctx.db.get('profiles', args.id)?.coins ?? 0) + 1;
  ctx.db.put('profiles', args.id, {coins});
  return coins;
}
export function put(ctx, args) { ctx.db.put('profiles', args.id, args.value); return null; }
export function tallyKeys(ctx) {
  const count = ctx.db.scan('profiles', 'x', 'z').length;
  ctx.db.put('profiles', 'keys', {selected: String(count)});
  return count;
}
export function tallyCoins(ctx) {
  const query = {table: 'profiles', index: 'by_coins', prefix: [], start: 1, end: 4, limit: 10};
  const count = ctx.db.scanIndex(query).length;
  ctx.db.put('profiles', 'coins', {selected: String(count)});
  return count;
}
export function bumpLater(ctx, args) {
  const coins = bump(ctx, args);
  return ctx.scheduler.runAt(args.at, 'later', null);
}
export function later() { return null; }
";

/// Drives an actor event by event, holding each mutation's execution result until a test delivers it.
struct Driver {
    actor: Actor,
    incoming: mpsc::Receiver<Event>,
    held: Vec<Evaluated>,
}

impl Driver {
    fn new(store: Box<dyn Storage>, writers: usize) -> Self {
        let (events, incoming) = mpsc::channel(256);
        let actor = Actor::new(
            store,
            events,
            crate::ActionEffects::new("test".into()).unwrap(),
            crate::limits::Budgets::testing(),
            (1, writers),
            Arc::default(),
            Arc::new(Semaphore::new(crate::limits::Budgets::testing().requests)),
        )
        .unwrap();
        Self { actor, incoming, held: Vec::new() }
    }

    fn sqlite(directory: &tempfile::TempDir, writers: usize) -> Self {
        Self::new(Box::new(crate::tests::open(directory)), writers)
    }

    fn command<T>(&mut self, command: impl FnOnce(Request<T>) -> Command) -> oneshot::Receiver<Result<T>> {
        let (sender, receiver) = oneshot::channel();
        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        let command = command(Request::new(Cancellation::default(), sender, permit));
        self.actor.handle(Event::Request { command: Box::new(command), admitted: std::time::Instant::now() }, false);
        receiver
    }

    fn register(&mut self) {
        let mut registered = self.command(|reply| Command::Register {
            id: DeploymentId::new("build").unwrap(),
            module: crate::tests::module(SOURCE),
            limits: Limits::default(),
            reply,
        });
        self.settle(&mut registered).unwrap();
    }

    fn mutate(&mut self, operation: &str, function: &str, arguments: Value) -> oneshot::Receiver<Result<Update>> {
        self.mutate_on("build", operation, function, arguments)
    }

    fn mutate_on(
        &mut self,
        deployment: &str,
        operation: &str,
        function: &str,
        arguments: Value,
    ) -> oneshot::Receiver<Result<Update>> {
        let call =
            Call { deployment: DeploymentId::new(deployment).unwrap(), ..crate::tests::call(function, arguments) };
        self.command(|reply| Command::Mutate { operation: operation.into(), call, reply })
    }

    fn handle(&mut self, event: Event) {
        self.actor.handle(event, false);
    }

    /// Handles events until `count` mutation results are held.
    fn execute(&mut self, count: usize) {
        while self.held.len() < count {
            match self.incoming.blocking_recv().expect("actor events") {
                Event::Evaluated(evaluated) if matches!(evaluated.task.ticket, Ticket::Mutation { .. }) => {
                    self.held.push(*evaluated);
                }
                event => self.handle(event),
            }
        }
    }

    /// Handles events until `operation` is prepared and waits for a worker.
    fn prepared(&mut self, operation: &str) {
        while self.state(operation) != Some(State::Ready) {
            let event = self.incoming.blocking_recv().expect("actor events");
            assert!(!matches!(event, Event::Evaluated(_)), "executed before a worker was free");
            self.handle(event);
        }
    }

    /// Delivers the held result of `operation`, waiting for it if needed.
    fn deliver(&mut self, operation: &str) {
        let index = loop {
            let found = self.held.iter().position(|evaluated| {
                matches!(&evaluated.task.ticket, Ticket::Mutation { operation: held, .. } if held == operation)
            });
            match found {
                Some(index) => break index,
                None => self.execute(self.held.len() + 1),
            }
        };
        let evaluated = self.held.remove(index);
        self.handle(Event::Evaluated(Box::new(evaluated)));
    }

    /// Handles every event, results included, until `reply` arrives.
    fn settle<T>(&mut self, reply: &mut oneshot::Receiver<Result<T>>) -> Result<T> {
        for evaluated in std::mem::take(&mut self.held) {
            self.handle(Event::Evaluated(Box::new(evaluated)));
        }
        loop {
            match reply.try_recv() {
                Ok(result) => return result,
                Err(oneshot::error::TryRecvError::Empty) => {
                    let event = self.incoming.blocking_recv().expect("actor events");
                    self.handle(event);
                }
                Err(oneshot::error::TryRecvError::Closed) => panic!("reply dropped"),
            }
        }
    }

    fn value(&mut self, reply: &mut oneshot::Receiver<Result<Update>>) -> Value {
        serde_json::from_str(&self.settle(reply).unwrap().json).unwrap()
    }

    fn state(&self, operation: &str) -> Option<State> {
        self.actor.mutations.get(operation).map(|mutation| mutation.state)
    }
}

#[test]
fn conflicting_executions_rerun_while_independent_ones_commit_and_a_hot_key_holds_for_its_contended_mutation() {
    let directory = tempfile::tempdir().unwrap();
    let mut driver = Driver::sqlite(&directory, 3);
    driver.register();
    let mut replies: Vec<_> = ["a", "b", "c"].map(|name| driver.mutate(name, "bump", json!({"id": "p"}))).into();
    let mut independent = driver.mutate("d", "bump", json!({"id": "q"}));
    // All three read p at the same snapshot; d waits for a worker once it is prepared.
    driver.execute(3);
    driver.prepared("d");
    driver.deliver("a");
    assert_eq!(driver.state("a"), Some(State::Staged));
    // b read p before a staged, so it runs again, alone in the contended lane.
    driver.deliver("b");
    assert!(matches!(driver.state("b"), Some(State::Running(_))));
    // c's write would change what b read, so it waits for b; d's doesn't, so it commits meanwhile.
    driver.deliver("c");
    assert_eq!(driver.state("c"), Some(State::Held));
    driver.deliver("d");
    assert_eq!(driver.state("d"), Some(State::Staged));
    assert_eq!(driver.value(&mut independent), json!(1));
    let values: Vec<_> = replies.iter_mut().map(|reply| driver.value(reply)).collect();
    assert_eq!(values, [json!(1), json!(2), json!(3)]);
}

#[test]
fn inserts_into_scanned_key_and_index_ranges_conflict_and_writes_outside_them_do_not() {
    let directory = tempfile::tempdir().unwrap();
    let mut driver = Driver::sqlite(&directory, 4);
    driver.register();
    let mut keys = driver.mutate("keys", "tallyKeys", json!({}));
    let mut coins = driver.mutate("coins", "tallyCoins", json!({}));
    let mut outside = driver.mutate("outside", "put", json!({"id": "b", "value": {"coins": 9}}));
    let mut inside = driver.mutate("inside", "put", json!({"id": "x1", "value": {"coins": 2}}));
    driver.execute(4);
    driver.deliver("outside");
    driver.deliver("inside");
    // Both tallies read their empty ranges before x1 was inserted into them.
    driver.deliver("keys");
    driver.deliver("coins");
    assert!(matches!(driver.state("keys"), Some(State::Running(_) | State::Ready)));
    assert!(matches!(driver.state("coins"), Some(State::Running(_) | State::Ready | State::Held)));
    assert_eq!(driver.value(&mut keys), json!(1));
    assert_eq!(driver.value(&mut coins), json!(1));
    driver.settle(&mut outside).unwrap();
    driver.settle(&mut inside).unwrap();

    let mut keys = driver.mutate("keys-again", "tallyKeys", json!({}));
    let mut coins = driver.mutate("coins-again", "tallyCoins", json!({}));
    let mut outside = driver.mutate("outside-again", "put", json!({"id": "c", "value": {"coins": 10}}));
    driver.execute(3);
    driver.deliver("outside-again");
    driver.deliver("keys-again");
    driver.deliver("coins-again");
    assert_eq!(driver.state("keys-again"), Some(State::Staged));
    assert_eq!(driver.state("coins-again"), Some(State::Staged));
    assert_eq!(driver.value(&mut keys), json!(1));
    assert_eq!(driver.value(&mut coins), json!(1));
    driver.settle(&mut outside).unwrap();
}

#[test]
fn a_reexecuted_mutation_schedules_once_and_a_retry_returns_its_stored_outcome() {
    let directory = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(directory.path().join("jobs.db"), "jobs").unwrap();
    let mut driver = Driver::new(Box::new(store), 2);
    let schema = |value| serde_json::from_value::<Schema>(value).unwrap();
    let function = |name: &str, kind, arguments, result| {
        let function = Function { kind, visibility: Visibility::Public, export: name.into(), arguments, result };
        (name.to_owned(), function)
    };
    let id = json!({"type": "object", "fields": {"id": {"schema": {"type": "string"}}}});
    let later = json!({"type": "object", "fields": {
        "id": {"schema": {"type": "string"}}, "at": {"schema": {"type": "integer"}}
    }});
    let deployment = Deployment {
        contracts: chunk_contract::Contracts::default(),
        contract_version: chunk_contract::CONTRACT_VERSION,
        runtime_profile: chunk_contract::RuntimeProfile::WasmV1,
        id: "build".into(),
        module: crate::tests::module(SOURCE),
        tables: serde_json::from_value(json!({"profiles": {"fields": {
            "coins": {"schema": {"type": "integer"}, "optional": true},
            "selected": {"schema": {"type": "string"}, "optional": true}
        }}}))
        .unwrap(),
        functions: [
            function("bump", FunctionKind::Mutation, schema(id), Schema::Integer),
            function("bumpLater", FunctionKind::Mutation, schema(later), Schema::String),
            function("later", FunctionKind::Action, Schema::Null, Schema::Null),
        ]
        .into(),
    };
    let mut installed = driver.command(|reply| Command::Install { deployment: Arc::new(deployment), reply });
    driver.settle(&mut installed).unwrap();

    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
    let arguments = json!({"id": "p", "at": u64::try_from(now).unwrap() + 3_600_000});
    let mut first = driver.mutate("bump", "bump", json!({"id": "p"}));
    let mut scheduled = driver.mutate("later", "bumpLater", arguments.clone());
    driver.execute(2);
    driver.deliver("bump");
    driver.deliver("later");
    driver.settle(&mut first).unwrap();
    let job = driver.value(&mut scheduled);
    assert_eq!(driver.actor.mutations.len(), 0);
    let jobs = &driver.actor.scheduled.snapshot.records;
    assert_eq!(jobs.iter().map(|job| json!(job.id)).collect::<Vec<_>>(), std::slice::from_ref(&job));

    let mut retried = driver.mutate("later", "bumpLater", arguments);
    assert_eq!(driver.value(&mut retried), job);
    assert_eq!(driver.actor.scheduled.snapshot.records.len(), 1);
    let mut read = driver.mutate("read", "bump", json!({"id": "p"}));
    assert_eq!(driver.value(&mut read), json!(3));
}

#[test]
fn a_mutation_that_conflicts_on_its_last_execution_fails_without_committing() {
    let directory = tempfile::tempdir().unwrap();
    let mut driver = Driver::sqlite(&directory, 2);
    driver.register();
    let mut first = driver.mutate("first", "bump", json!({"id": "p"}));
    let mut contended = driver.mutate("contended", "bump", json!({"id": "p"}));
    driver.execute(2);
    driver.deliver("first");
    driver.actor.mutations.get_mut("contended").unwrap().executions = MAX_EXECUTIONS;
    driver.deliver("contended");
    assert!(matches!(driver.settle(&mut contended), Err(Error::Overloaded(Limit::Contention))));
    assert_eq!(driver.value(&mut first), json!(1));
    let mut retried = driver.mutate("contended", "bump", json!({"id": "p"}));
    assert_eq!(driver.value(&mut retried), json!(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_mutations_on_a_hot_key_all_commit_beside_independent_ones() {
    let directory = tempfile::tempdir().unwrap();
    let backend = crate::Backend::with_workers("local".into(), Box::new(crate::tests::open(&directory)), 2, 4).unwrap();
    backend
        .register(DeploymentId::new("build").unwrap(), crate::tests::module(SOURCE), Limits::default())
        .await
        .unwrap();
    let call = |id: String| Call {
        deployment: DeploymentId::new("build").unwrap(),
        ..crate::tests::call("bump", json!({"id": id}))
    };
    let requests: Vec<_> = (0..48)
        .map(|index| {
            let (backend, id) = (backend.clone(), if index % 2 == 0 { "hot".into() } else { format!("cold-{index}") });
            tokio::spawn(async move { backend.mutate(format!("op-{index}"), call(id)).await })
        })
        .collect();
    let mut hot = Vec::new();
    for (index, request) in requests.into_iter().enumerate() {
        let value: u64 = serde_json::from_str(&request.await.unwrap().unwrap().json).unwrap();
        if index % 2 == 0 {
            hot.push(value);
        } else {
            assert_eq!(value, 1);
        }
    }
    hot.sort_unstable();
    assert_eq!(hot, (1..=24).collect::<Vec<_>>());
    tokio::task::spawn_blocking(move || drop(backend)).await.unwrap();
}

const RANKS: &str = r"
export function __chunk_migrate(_, {direction, rows}) {
  return rows.map((row) => (direction === 'to' ? {newRank: row.oldRank} : {oldRank: row.newRank}));
}
export function putOld(ctx) { ctx.db.put('ranks', 'old', {oldRank: 2}); return null; }
export function putNew(ctx) { ctx.db.put('ranks', 'new', {newRank: 2}); return null; }
export function tally(ctx) {
  const query = {table: 'ranks', index: 'by_newRank', prefix: [], start: 1, end: 4, limit: 10};
  const count = ctx.db.scanIndex(query).length;
  ctx.db.put('ranks', 'tally', {newRank: 9});
  return count;
}
";

/// A deployment whose journal has the first `length` entries of a rename of `ranks.oldRank` to the indexed `newRank`.
fn ranks(id: &str, length: usize) -> Deployment {
    let schema = |field: &str, indexes: Value| -> DatabaseSchema {
        serde_json::from_value(
            json!({"ranks": {"fields": {field: {"schema": {"type": "integer"}}}, "indexes": indexes}}),
        )
        .unwrap()
    };
    let entry = |id: &str, kind, schema| {
        let change = MigrationTable { added: vec!["newRank".into()], removed: vec!["oldRank".into()], back: true };
        let tables = if kind == MigrationKind::Baseline {
            std::collections::BTreeMap::new()
        } else {
            [("ranks".into(), change)].into()
        };
        Migration { id: id.into(), hash: "0".repeat(64), kind, finishes: None, tables, schema }
    };
    let mut migrations = vec![
        entry("0001_init", MigrationKind::Baseline, schema("oldRank", json!({}))),
        entry("0002_rank", MigrationKind::Expand, schema("newRank", json!({"by_newRank": ["newRank"]}))),
    ];
    migrations.truncate(length);
    let function = |name: &str, result| {
        let function = Function {
            kind: FunctionKind::Mutation,
            visibility: Visibility::Public,
            export: name.into(),
            arguments: Schema::Null,
            result,
        };
        (name.to_owned(), function)
    };
    Deployment {
        contracts: Contracts { migrations: migrations.clone(), ..Contracts::default() },
        contract_version: chunk_contract::CONTRACT_VERSION,
        runtime_profile: chunk_contract::RuntimeProfile::WasmV1,
        id: id.into(),
        module: crate::tests::module(RANKS),
        tables: migrations.last().unwrap().schema.clone(),
        functions: [
            function("putOld", Schema::Null),
            function("putNew", Schema::Null),
            function("tally", Schema::Integer),
        ]
        .into(),
    }
}

#[test]
fn a_write_whose_migration_transform_lands_in_the_priority_scan_is_held_for_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut driver = Driver::new(Box::new(SqliteStore::open(directory.path().join("ranks.db"), "test").unwrap()), 3);
    for (id, length) in [("old", 1), ("new", 2)] {
        let mut installed = driver.command(|reply| Command::Install { deployment: Arc::new(ranks(id, length)), reply });
        driver.settle(&mut installed).unwrap();
        let mut ready = driver.command(|reply| Command::Ready { id: DeploymentId::new(id).unwrap(), reply });
        driver.settle(&mut ready).unwrap();
    }
    let mut inside = driver.mutate_on("new", "inside", "putNew", json!(null));
    let mut tally = driver.mutate_on("new", "tally", "tally", json!(null));
    let mut old = driver.mutate_on("old", "old", "putOld", json!(null));
    driver.execute(3);
    driver.deliver("inside");
    // The tally scanned the range before `inside` was staged into it, so it runs again as the priority execution.
    driver.deliver("tally");
    assert!(matches!(driver.state("tally"), Some(State::Running(_))));
    // The old write has no `newRank`, but staging transforms its `oldRank` into the scanned range.
    driver.deliver("old");
    assert_eq!(driver.state("old"), Some(State::Held));
    driver.deliver("tally");
    assert_eq!(driver.state("tally"), Some(State::Staged));
    assert_eq!(driver.value(&mut tally), json!(1));
    driver.settle(&mut inside).unwrap();
    driver.settle(&mut old).unwrap();
}
