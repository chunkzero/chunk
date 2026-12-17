use chunk_backend::{ScopeLock, System};
use chunk_store::{DatabaseSchema, DocumentKey, KeyRange, ReadBudget, Revision, Snapshot, Write};
use imbl::{OrdMap, ordmap::DiffItem};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{Capacity, Generation, MachineKind, Meta, OperatorMethod, Phase, State, Withdrawal, entities::Stamp};
use crate::{Error, Result};

pub(crate) const CLAIMS: &str = "chunk_claims";
pub(crate) const MOVES: &str = "chunk_moves";
const META: &str = "chunk_control";
const RELEASES: &str = "chunk_releases";
const HOSTS: &str = "chunk_hosts";
const SESSIONS: &str = "chunk_sessions";
const PLAYERS: &str = "chunk_players";
const DRAINS: &str = "chunk_drains";
const ROSTERS: &str = "chunk_rosters";
const OPERATOR_CALLS: &str = "chunk_operator_calls";
const MACHINES: &str = "chunk_machines";
const LAUNCHES: &str = "chunk_launches";
const TABLES: [&str; 12] =
    [META, RELEASES, HOSTS, SESSIONS, PLAYERS, CLAIMS, MOVES, DRAINS, ROSTERS, OPERATOR_CALLS, MACHINES, LAUNCHES];

/// Control state as system tables in the environment's store, which one control authority owns exclusively.
pub(super) struct Store {
    system: System,
    /// Held until [`Store::close`]; a closed store neither loads nor commits.
    lock: Option<ScopeLock>,
}

impl Store {
    pub fn new(system: System) -> Result<Self> {
        let lock = system
            .lock_scope("control")
            .map_err(|_| Error::Invalid("another control authority already runs this environment"))?;
        Ok(Self { system, lock: Some(lock) })
    }

    /// Releases the environment for the next authority, even while tasks of this one still hold it.
    pub fn close(&mut self) {
        self.lock = None;
    }

    /// Fails once the store is closed.
    pub fn check_open(&self) -> Result<()> {
        if self.lock.is_none() {
            return Err(Error::Stopped);
        }
        Ok(())
    }

    /// Installs the system tables and deletes every row in them, as when a local session starts over. Rows are
    /// deleted by key, so rows an earlier version wrote need not parse.
    pub fn drop_all(&self) -> Result<()> {
        self.check_open()?;
        let snapshot = self.system.open(schema())?;
        let budget = &mut ReadBudget::new(usize::MAX, usize::MAX);
        let mut writes = Vec::new();
        for table in TABLES {
            for (id, _) in snapshot.scan_bounded(&KeyRange { table: table.into(), start: None, end: None }, budget)? {
                writes.push(Write { key: DocumentKey::new(table, id)?, value: None });
            }
        }
        if !writes.is_empty() {
            let bytes = writes.iter().map(|write| write.key.table.len() + write.key.id.len()).sum();
            self.system.commit(bytes, move |_| Ok(writes))?;
        }
        Ok(())
    }

    /// Installs the system tables and loads every row. Control holds its whole state in memory and commits accept any
    /// size, so no read budget applies: a smaller one could stop control from reopening state it already accepted.
    pub fn load(&self) -> Result<State> {
        self.check_open()?;
        let snapshot = self.system.open(schema())?;
        let budget = &mut ReadBudget::new(usize::MAX, usize::MAX);
        let meta: Option<Meta> = snapshot
            .get_bounded(&key(META, "control")?, budget)?
            .map(|document| serde_json::from_value(document.value))
            .transpose()?;
        let meta = meta.unwrap_or_default();
        let mut state = State {
            config: meta.config,
            method_sequence: meta.method_sequence,
            current: meta.current,
            stopping: meta.stopping,
            releases: scan(&snapshot, RELEASES, budget)?,
            hosts: scan(&snapshot, HOSTS, budget)?,
            sessions: scan(&snapshot, SESSIONS, budget)?,
            players: scan(&snapshot, PLAYERS, budget)?,
            claims: scan(&snapshot, CLAIMS, budget)?,
            moves: scan(&snapshot, MOVES, budget)?,
            move_sources: OrdMap::new(),
            drains: scan(&snapshot, DRAINS, budget)?,
            operator_calls: scan(&snapshot, OPERATOR_CALLS, budget)?,
            rosters: scan(&snapshot, ROSTERS, budget)?,
            machines: scan(&snapshot, MACHINES, budget)?,
            launches: scan(&snapshot, LAUNCHES, budget)?,
            epoch: self.system.epoch().0,
            revision: snapshot.revision.0,
        };
        let moves: Vec<_> = state.moves.keys().cloned().collect();
        state.index_moves(&State::default(), moves.iter().map(String::as_str));
        Ok(state)
    }

    /// The writes that turn `previous` into `next`.
    pub fn writes(previous: &State, next: &State) -> Result<Writes> {
        let mut writes = Writes::default();
        if previous.config != next.config
            || previous.method_sequence != next.method_sequence
            || previous.current != next.current
            || previous.stopping != next.stopping
        {
            let meta = Meta {
                config: next.config.clone(),
                method_sequence: next.method_sequence,
                current: next.current.clone(),
                stopping: next.stopping.clone(),
            };
            writes.put(key(META, "control")?, meta)?;
        }
        diff(RELEASES, &previous.releases, &next.releases, &mut writes)?;
        diff(HOSTS, &previous.hosts, &next.hosts, &mut writes)?;
        diff(SESSIONS, &previous.sessions, &next.sessions, &mut writes)?;
        diff(PLAYERS, &previous.players, &next.players, &mut writes)?;
        diff(CLAIMS, &previous.claims, &next.claims, &mut writes)?;
        diff(MOVES, &previous.moves, &next.moves, &mut writes)?;
        diff(DRAINS, &previous.drains, &next.drains, &mut writes)?;
        diff(ROSTERS, &previous.rosters, &next.rosters, &mut writes)?;
        diff(OPERATOR_CALLS, &previous.operator_calls, &next.operator_calls, &mut writes)?;
        diff(MACHINES, &previous.machines, &next.machines, &mut writes)?;
        diff(LAUNCHES, &previous.launches, &next.launches, &mut writes)?;
        Ok(writes)
    }
}

/// Commits `writes` ahead of queued app commits, stamped with the commit's generation, returning its revision. Blocks
/// until the commit is durable.
pub(super) fn commit(system: &System, epoch: u64, writes: Writes) -> Result<u64> {
    Ok(system.commit(writes.bytes, move |revision| writes.stamp(epoch, revision))?.0)
}

fn key(table: &str, id: &str) -> Result<DocumentKey> {
    Ok(DocumentKey::new(table, id)?)
}

fn scan<T: DeserializeOwned + Clone>(
    snapshot: &Snapshot,
    table: &str,
    budget: &mut ReadBudget,
) -> Result<OrdMap<String, T>> {
    let range = KeyRange { table: table.into(), start: None, end: None };
    let mut rows = OrdMap::new();
    for (id, document) in snapshot.scan_bounded(&range, budget)? {
        rows.insert(id, serde_json::from_value(document.value)?);
    }
    Ok(rows)
}

fn diff<T: Clone + PartialEq + Serialize + Stamp + Send + 'static>(
    table: &str,
    previous: &OrdMap<String, T>,
    next: &OrdMap<String, T>,
    writes: &mut Writes,
) -> Result<()> {
    for item in previous.diff(next) {
        match item {
            DiffItem::Remove(id, _) => {
                let key = key(table, id)?;
                writes.bytes += key.table.len() + key.id.len();
                writes.ready.push(Write { key, value: None });
            }
            DiffItem::Add(id, value) | DiffItem::Update { new: (id, value), .. } => {
                writes.put(key(table, id)?, value.clone())?;
            }
        }
    }
    Ok(())
}

/// Serializes a row that names [`Generation::PENDING`] once the commit's generation is known.
type Pending = Box<dyn FnOnce(Generation) -> serde_json::Result<Value> + Send>;

/// The writes of one update. Rows naming [`Generation::PENDING`] wait for their commit's revision, so the commit
/// thread serializes only those.
#[derive(Default)]
pub(super) struct Writes {
    ready: Vec<Write>,
    pending: Vec<(DocumentKey, Pending)>,
    /// What the writes hold as JSON, with their keys.
    bytes: usize,
}

impl Writes {
    pub fn is_empty(&self) -> bool {
        self.ready.is_empty() && self.pending.is_empty()
    }

    /// Every written key, and whether the write removes it.
    pub fn keys(&self) -> impl Iterator<Item = (&DocumentKey, bool)> {
        let ready = self.ready.iter().map(|write| (&write.key, write.value.is_none()));
        ready.chain(self.pending.iter().map(|(key, _)| (key, false)))
    }

    /// The keys of rows that name [`Generation::PENDING`].
    pub fn pending_keys(&self) -> impl Iterator<Item = &DocumentKey> {
        self.pending.iter().map(|(key, _)| key)
    }

    fn put<T: Serialize + Stamp + Send + 'static>(&mut self, key: DocumentKey, mut row: T) -> Result<()> {
        self.bytes += key.table.len() + key.id.len() + json_bytes(&row)?;
        if row.pending() {
            let stamp = move |generation| {
                row.restamp(Generation::PENDING, generation);
                serde_json::to_value(row)
            };
            self.pending.push((key, Box::new(stamp)));
        } else {
            self.ready.push(Write { key, value: Some(serde_json::to_value(row)?) });
        }
        Ok(())
    }

    fn stamp(self, epoch: u64, revision: Revision) -> chunk_backend::Result<Vec<Write>> {
        let mut writes = self.ready;
        if self.pending.is_empty() {
            return Ok(writes);
        }
        let generation = Generation::new(epoch, revision.0).map_err(|_| chunk_store::Error::Capacity)?;
        for (key, row) in self.pending {
            writes.push(Write { key, value: Some(row(generation)?) });
        }
        Ok(writes)
    }
}

/// The bytes `row` takes as JSON.
fn json_bytes(row: &impl Serialize) -> serde_json::Result<usize> {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, row)?;
    Ok(count.0)
}

/// Declares every system table. Later changes may only add optional fields, tables and indexes.
fn schema() -> DatabaseSchema {
    let string = json!({"type": "string"});
    let integer = json!({"type": "integer"});
    let boolean = json!({"type": "boolean"});
    let generation = json!({"type": "object", "fields": {
        "epoch": {"schema": integer}, "revision": {"schema": integer},
    }});
    let strings = json!({"type": "array", "items": string});
    let tables = json!({
        META: {"config": string, "method_sequence": integer, "current?": string, "stopping?": strings},
        RELEASES: {"release": string, "retired": boolean, "drain?": {"type": "object", "fields": {
            "since": {"schema": integer},
            "reconnects_until": {"schema": integer, "optional": true},
            "stops_at": {"schema": integer, "optional": true},
        }}, "idle_since_ms?": integer},
        HOSTS: {
            "release?": string, "app": string, "profile": string, "retired": boolean, "idle_since_ms?": integer,
            "capacity?": {"type": "enum", "values": Capacity::NAMES}, "failure?": string, "warm?": string,
            "one_session?": boolean, "admitted?": boolean,
        },
        SESSIONS: {
            "empty_since_ms?": integer, "finish_requested": boolean, "finished": boolean, "host": string,
            "session_type": string, "demand_key": string, "capacity": integer, "configuration": string,
            "retired": boolean,
        },
        PLAYERS: {"current?": string, "pending?": string},
        CLAIMS: {
            "request": string, "player": string, "proxy": string, "membership": generation,
            "generation": generation, "session": string, "phase": {"type": "enum", "values": Phase::NAMES},
            "assignment?": string, "activated": boolean, "created_at_ms": integer, "assigned_at_ms?": integer,
            "released_at_ms?": integer,
            "roster?": string, "canceled": boolean, "settled": boolean, "seating?": string,
            "withdrawal?": {"type": "enum", "values": Withdrawal::NAMES},
        },
        MOVES: {
            "request": string, "canceled": boolean, "sequence": integer,
            "failure?": {"type": "object", "fields": {"reason": {"schema": string}, "at_ms": {"schema": integer}}},
        },
        DRAINS: {"request": string, "host": string, "deadline_ms": integer, "automatic": boolean},
        ROSTERS: {"version": integer, "members": strings, "ready": strings, "admitted": boolean},
        OPERATOR_CALLS: {"method": {"type": "enum", "values": OperatorMethod::NAMES}, "digest": string},
        MACHINES: {
            "kind": {"type": "enum", "values": MachineKind::NAMES}, "created_at_ms": integer, "revoked": boolean,
        },
        LAUNCHES: {
            "deployment": string, "release": string, "app": string, "profile": string, "process_id": string,
            "generation": integer, "boot?": string,
        },
    });
    let tables = tables.as_object().into_iter().flatten().map(|(table, fields)| {
        let fields: serde_json::Map<_, _> = fields
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, schema)| {
                let (name, optional) = name.strip_suffix('?').map_or((name.as_str(), false), |name| (name, true));
                (name.to_owned(), json!({"schema": schema, "optional": optional}))
            })
            .collect();
        (table.clone(), json!({"fields": fields}))
    });
    serde_json::from_value(Value::Object(tables.collect())).expect("control system tables are a valid schema")
}

#[cfg(test)]
mod tests {
    #[test]
    fn system_tables_are_a_valid_schema() {
        chunk_contract::validate(&super::schema()).unwrap();
    }
}
