use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::engine::{IndexRows, Key, ReadHost};
use chunk_contract::IndexQuery;
use chunk_store::{
    Document, DocumentKey, IndexDefinition, IndexRange, KeyRange, ReadBudget, Revision, Snapshot, Write,
};
use serde_json::Value;

use crate::{Error, Result};

#[derive(Clone)]
pub(crate) struct View {
    pub base: Snapshot,
    pub revision: Revision,
    pub overlay: BTreeMap<DocumentKey, Option<Document>>,
}

impl View {
    pub fn new(base: Snapshot) -> Self {
        Self { revision: base.revision, base, overlay: BTreeMap::new() }
    }

    pub fn get(&self, key: &DocumentKey, budget: &mut ReadBudget) -> Result<Option<Document>> {
        match self.overlay.get(key) {
            Some(value) => {
                if let Some(document) = value {
                    budget.charge(serde_json::to_vec(&document.value)?.len() + key.id.len())?;
                }
                Ok(value.clone())
            }
            None => Ok(self.base.get_bounded(key, budget)?),
        }
    }

    pub fn scan(&self, range: &KeyRange, budget: &mut ReadBudget) -> Result<BTreeMap<String, Value>> {
        let mut rows: BTreeMap<_, _> =
            self.base.scan_bounded(range, budget)?.into_iter().map(|(id, doc)| (id, doc.value)).collect();
        for (key, value) in &self.overlay {
            if covers(range, key) {
                match value {
                    Some(doc) => {
                        budget.charge(serde_json::to_vec(&doc.value)?.len() + key.id.len())?;
                        rows.insert(key.id.clone(), doc.value.clone());
                    }
                    None => {
                        rows.remove(&key.id);
                    }
                }
            }
        }
        Ok(rows)
    }

    /// Reads the physical index of `fields`, the definition of `query`'s index the caller declares.
    pub fn index(&self, query: &IndexQuery, fields: &[String], budget: &mut ReadBudget) -> Result<IndexRows> {
        let extra = self.overlay.keys().filter(|key| key.table == query.table).count();
        let index = IndexDefinition { table: query.table.clone(), name: query.index.clone(), fields: fields.to_vec() };
        let range = IndexRange {
            index,
            prefix: query.prefix.clone(),
            start: query.start.clone(),
            end: query.end.clone(),
            limit: query.limit + extra,
        };
        let mut rows: BTreeMap<_, _> = self
            .base
            .scan_index_bounded(&range, budget)?
            .into_iter()
            .map(|(id, document)| (id, document.value))
            .collect();
        for (key, document) in &self.overlay {
            if key.table == query.table {
                rows.remove(&key.id);
                if let Some(document) = document
                    && query.matches(fields, &document.value)
                {
                    budget.charge(serde_json::to_vec(&document.value)?.len() + key.id.len())?;
                    rows.insert(key.id.clone(), document.value.clone());
                }
            }
        }
        let mut rows: Vec<_> = rows.into_iter().collect();
        rows.sort_by(|a, b| IndexQuery::compare(fields, a, b));
        rows.truncate(query.limit);
        Ok(IndexRows { fields: fields.to_vec(), rows })
    }

    pub fn changes(&self, writes: &[Write]) -> Result<Vec<Change>> {
        let mut budget = ReadBudget::default();
        writes
            .iter()
            .map(|write| {
                Ok(Change {
                    key: write.key.clone(),
                    before: self.get(&write.key, &mut budget)?.map(|d| d.value),
                    after: write.value.clone(),
                })
            })
            .collect()
    }

    pub fn apply(&mut self, revision: Revision, writes: &[Write]) {
        for write in writes {
            self.overlay.insert(write.key.clone(), write.value.clone().map(|value| Document { revision, value }));
        }
        self.revision = revision;
    }

    pub fn validate(&self, writes: &[Write]) -> Result<usize> {
        let mut bytes = 0;
        for write in writes {
            write.key.validate()?;
            let table = self.base.schema().get(&write.key.table).ok_or(Error::Invalid("undeclared table"))?;
            if let Some(value) = &write.value {
                if !table.accepts(value) {
                    return Err(Error::Invalid("document does not match schema"));
                }
                bytes += serde_json::to_vec(value)?.len();
            }
            bytes += write.key.table.len() + write.key.id.len();
        }
        Ok(bytes)
    }
}

#[derive(Clone)]
pub(crate) struct Change {
    pub key: DocumentKey,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

/// Bookkeeping charged per read beyond its key.
const KEY_BYTES: usize = 64;

/// What one evaluation read. Reading the caller counts: the result may then differ per caller.
/// Reading the time counts too: every commit advances the snapshot time.
#[derive(Default)]
pub(crate) struct Dependencies {
    pub points: BTreeSet<DocumentKey>,
    pub ranges: Vec<KeyRange>,
    pub indexes: Vec<(IndexQuery, Vec<String>)>,
    pub caller: bool,
    pub time: bool,
}

impl Dependencies {
    /// Estimates what the reads hold: each key, range or query plus bookkeeping.
    pub fn bytes(&self) -> usize {
        let points: usize = self.points.iter().map(|key| key.table.len() + key.id.len() + KEY_BYTES).sum();
        let ranges: usize = self
            .ranges
            .iter()
            .map(|range| {
                range.table.len()
                    + range.start.as_ref().map_or(0, String::len)
                    + range.end.as_ref().map_or(0, String::len)
                    + KEY_BYTES
            })
            .sum();
        let indexes: usize = self
            .indexes
            .iter()
            .map(|(query, fields)| {
                serde_json::to_vec(query).map_or(0, |key| key.len())
                    + fields.iter().map(String::len).sum::<usize>()
                    + KEY_BYTES
            })
            .sum();
        points + ranges + indexes
    }

    pub fn affected(&self, changes: &[Change]) -> bool {
        changes.iter().any(|change| {
            self.points.contains(&change.key)
                || self.ranges.iter().any(|range| covers(range, &change.key))
                || self.indexes.iter().any(|(query, fields)| change.matches(query, fields))
        })
    }

    /// Whether any read covers one of `tables`.
    pub fn touches(&self, tables: &BTreeSet<String>) -> bool {
        self.points.iter().any(|point| tables.contains(&point.table))
            || self.ranges.iter().any(|range| tables.contains(&range.table))
            || self.indexes.iter().any(|(query, _)| tables.contains(&query.table))
    }
}

impl Change {
    pub fn matches(&self, query: &IndexQuery, fields: &[String]) -> bool {
        query.table == self.key.table
            && self.before.iter().chain(self.after.iter()).any(|value| query.matches(fields, value))
    }
}

/// A logged commit, kept in full or, once a log outgrows its budget, collapsed to the tables it changed.
pub(crate) enum Commit {
    Changes(Arc<[Change]>),
    /// Any read of these tables may have missed a change.
    Tables(BTreeSet<String>),
}

impl Commit {
    pub fn affects(&self, reads: &Dependencies) -> bool {
        match self {
            Self::Changes(changes) => reads.affected(changes),
            Self::Tables(tables) => reads.touches(tables),
        }
    }

    /// The tables this commit changed.
    pub fn tables(self) -> BTreeSet<String> {
        match self {
            Self::Changes(changes) => changes.iter().map(|change| change.key.table.clone()).collect(),
            Self::Tables(tables) => tables,
        }
    }
}

pub(crate) struct Host {
    pub operation: Option<String>,
    pub view: Arc<View>,
    pub trace: Arc<Mutex<Dependencies>>,
    pub contract: Option<Arc<chunk_contract::Deployment>>,
    pub budget: ReadBudget,
}

pub(crate) fn project(table: &chunk_contract::TableSchema, value: &Value) -> Result<Value> {
    let object = value.as_object().ok_or(Error::Contract)?;
    let projected = Value::Object(
        object
            .iter()
            .filter(|(key, _)| table.fields.contains_key(*key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    if !table.accepts(&projected) {
        return Err(Error::Contract);
    }
    chunk_contract::validate_wire_value(&projected).map_err(Error::Invalid)?;
    Ok(projected)
}

impl Host {
    fn trace(&self) -> MutexGuard<'_, Dependencies> {
        self.trace.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn value(&self, table: &str, value: Value) -> Result<Value> {
        if let Some(contract) = &self.contract {
            project(contract.tables.get(table).ok_or(Error::Contract)?, &value)
        } else {
            Ok(value)
        }
    }

    fn table(&self, table: &str) -> std::result::Result<(), String> {
        if self.contract.as_ref().is_some_and(|c| !c.tables.contains_key(table))
            || !self.view.base.schema().contains_key(table)
        {
            return Err("undeclared table".into());
        }
        Ok(())
    }
}

impl ReadHost for Host {
    fn read_caller(&mut self) {
        self.trace().caller = true;
    }

    fn read_time(&mut self) {
        self.trace().time = true;
    }

    fn schedule_id(&self, sequence: u32) -> std::result::Result<String, String> {
        use sha2::Digest;
        let operation = self.operation.as_ref().ok_or("Scheduled jobs require a mutation operation")?;
        Ok(format!("{:x}-{sequence}", sha2::Sha256::digest(operation.as_bytes())))
    }

    fn get(&mut self, key: &Key) -> std::result::Result<Option<Value>, String> {
        let key = DocumentKey::new(&key.table, &key.id).map_err(|error| error.to_string())?;
        self.table(&key.table)?;
        self.trace().points.insert(key.clone());
        self.view
            .get(&key, &mut self.budget)
            .and_then(|document| document.map(|doc| self.value(&key.table, doc.value)).transpose())
            .map_err(|error| error.to_string())
    }
    fn scan(
        &mut self,
        table: &str,
        start: Option<&str>,
        end: Option<&str>,
    ) -> std::result::Result<Vec<(String, Value)>, String> {
        self.table(table)?;
        let range = KeyRange { table: table.into(), start: start.map(str::to_owned), end: end.map(str::to_owned) };
        range.validate().map_err(|error| error.to_string())?;
        self.trace().ranges.push(range.clone());
        self.view
            .scan(&range, &mut self.budget)
            .and_then(|rows| rows.into_iter().map(|(id, value)| Ok((id, self.value(table, value)?))).collect())
            .map_err(|error| error.to_string())
    }
    fn scan_index(&mut self, query: &IndexQuery) -> std::result::Result<IndexRows, String> {
        self.table(&query.table)?;
        // A deployment reads its own definition; code without a contract reads one the schema declares.
        let tables = self.contract.as_ref().map_or_else(|| self.view.base.schema(), |contract| &contract.tables);
        let fields = tables.get(&query.table).and_then(|table| table.indexes.get(&query.index));
        let fields = fields.ok_or("undeclared index")?.clone();
        self.trace().indexes.push((query.clone(), fields.clone()));
        let mut indexed = self.view.index(query, &fields, &mut self.budget).map_err(|e| e.to_string())?;
        indexed.rows = indexed
            .rows
            .into_iter()
            .map(|(id, value)| self.value(&query.table, value).map(|value| (id, value)))
            .collect::<Result<_>>()
            .map_err(|e| e.to_string())?;
        Ok(indexed)
    }
}

fn covers(range: &KeyRange, key: &DocumentKey) -> bool {
    range.table == key.table && in_range(range, &key.id)
}

fn in_range(range: &KeyRange, id: &str) -> bool {
    range.start.as_deref().is_none_or(|start| id >= start) && range.end.as_deref().is_none_or(|end| id < end)
}

pub(crate) fn read_budget() -> ReadBudget {
    ReadBudget::new(4096, 4 * 1024 * 1024)
}
