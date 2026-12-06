//! The capabilities every engine serves the same way, free of engine types: transactional reads and writes,
//! scheduled intents, controlled time and randomness, bounded logs and digests.

use std::{borrow::Cow, collections::BTreeMap};

use serde::Deserialize;
use serde_json::Value;

use crate::{
    ActionInvocation, Cancellation, Error, Invocation, Key, Log, Mode, Read, ReadHost, ScheduleIntent, Write,
    model::bounds,
};

/// The most JSON in an invocation's arguments or result, a read's result or an action effect's input or result.
pub const MESSAGE_BYTES: usize = bounds::JSON_BYTES;

/// Checks a query or mutation's export name, caller and arguments, which may hold `json_bytes` of JSON.
/// # Errors
/// Rejects an invalid export and oversized input.
pub fn check_input(invocation: &Invocation, json_bytes: usize) -> Result<(), Error> {
    if invocation.export.is_empty() || invocation.export.len() > bounds::NAME_BYTES {
        return Err(Error::Invalid("invalid export"));
    }
    if invocation.caller.as_str().len() > bounds::JSON_BYTES || invocation.arguments.as_str().len() > json_bytes {
        return Err(Error::Invalid("input exceeds size limit"));
    }
    Ok(())
}

/// Checks an action's export name, invocation ID, caller and arguments.
/// # Errors
/// Rejects an invalid export and oversized input.
pub fn check_action_input(invocation: &ActionInvocation) -> Result<(), Error> {
    if invocation.export.is_empty()
        || invocation.export.len() > bounds::NAME_BYTES
        || invocation.id.len() > bounds::INVOCATION_ID_BYTES
        || invocation.arguments.as_str().len() > bounds::JSON_BYTES
        || invocation.caller.as_str().len() > bounds::JSON_BYTES
    {
        return Err(Error::Invalid("action input limit"));
    }
    Ok(())
}

/// How long an action whose deadline is `deadline` may run from now.
/// # Errors
/// Reports a deadline that has passed, or one more than 30 seconds away.
pub fn action_duration(deadline: std::time::Instant) -> Result<std::time::Duration, Error> {
    let execution = deadline.saturating_duration_since(std::time::Instant::now());
    if execution.is_zero() {
        return Err(Error::Deadline);
    }
    if execution > bounds::MAX_EXECUTION {
        return Err(Error::Invalid("action duration limit"));
    }
    Ok(execution)
}

/// Why a capability refused a request. Engines raise it as an exception of class [`Refusal::name`].
#[derive(Debug)]
pub enum Refusal {
    Error(Cow<'static, str>),
    Range(&'static str),
    Type(&'static str),
    Json(serde_json::Error),
}

impl Refusal {
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Error(_) => "Error",
            Self::Range(_) => "RangeError",
            Self::Type(_) => "TypeError",
            Self::Json(_) => "SyntaxError",
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Error(message) => f.write_str(message),
            Self::Range(message) | Self::Type(message) => f.write_str(message),
            Self::Json(error) => error.fmt(f),
        }
    }
}

impl From<serde_json::Error> for Refusal {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self::Error(message.into())
    }
}

impl<T: ReadHost + ?Sized> ReadHost for Box<T> {
    fn schedule_id(&self, sequence: u32) -> Result<String, String> {
        (**self).schedule_id(sequence)
    }
    fn read_caller(&mut self) {
        (**self).read_caller();
    }
    fn read_time(&mut self) {
        (**self).read_time();
    }
    fn get(&mut self, key: &Key) -> Result<Option<Value>, String> {
        (**self).get(key)
    }
    fn scan(&mut self, table: &str, start: Option<&str>, end: Option<&str>) -> Result<Vec<(String, Value)>, String> {
        (**self).scan(table, start, end)
    }
    fn scan_index(&mut self, query: &chunk_contract::IndexQuery) -> Result<crate::IndexRows, String> {
        (**self).scan_index(query)
    }
}

struct Buffered {
    value: Option<Value>,
    bytes: usize,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WriteRequest {
    Put { key: Key, value: Value },
    Delete { key: Key },
}

/// One query or mutation's view of its snapshot: reads see its own buffered writes, which only a successful
/// invocation returns.
pub struct Transaction<H> {
    host: H,
    mode: Mode,
    cancellation: Cancellation,
    writes: BTreeMap<Key, Buffered>,
    jobs: Vec<ScheduleIntent>,
    calls: usize,
    write_bytes: usize,
}

impl<H: ReadHost> Transaction<H> {
    pub fn new(host: H, mode: Mode, cancellation: Cancellation) -> Self {
        Self { host, mode, cancellation, writes: BTreeMap::new(), jobs: Vec::new(), calls: 0, write_bytes: 0 }
    }

    fn charge(&mut self) -> Result<(), Refusal> {
        self.calls += 1;
        if self.cancellation.is_cancelled() || self.calls > bounds::CAPABILITY_CALLS {
            return Err(Refusal::Error("Capability budget exhausted".into()));
        }
        Ok(())
    }

    /// Serves a JSON [`Read`], returning its JSON result.
    /// # Errors
    /// Refuses an exhausted budget, an oversized request or result, and what the host refuses.
    pub fn read(&mut self, request: &str) -> Result<String, Refusal> {
        self.charge()?;
        if request.len() > bounds::READ_REQUEST_BYTES {
            return Err(Refusal::Error("Read request exceeds size limit".into()));
        }
        let value = match serde_json::from_str(request)? {
            Read::Get { table, id } => {
                let key = Key { table, id };
                let base = self.host.get(&key)?;
                self.writes.get(&key).map_or(base, |write| write.value.clone()).unwrap_or(Value::Null)
            }
            Read::Scan { table, start, end } => {
                let mut rows: BTreeMap<_, _> =
                    self.host.scan(&table, start.as_deref(), end.as_deref())?.into_iter().collect();
                for (key, write) in &self.writes {
                    if key.table == table
                        && start.as_deref().is_none_or(|start| key.id.as_str() >= start)
                        && end.as_deref().is_none_or(|end| key.id.as_str() < end)
                    {
                        if let Some(value) = &write.value {
                            rows.insert(key.id.clone(), value.clone());
                        } else {
                            rows.remove(&key.id);
                        }
                    }
                }
                serde_json::to_value(rows.into_iter().collect::<Vec<_>>())?
            }
            Read::Index { query } => {
                if query.limit == 0 || query.limit > 1024 {
                    return Err(Refusal::Error("Index result limit must be 1..1024".into()));
                }
                let extra = self.writes.keys().filter(|key| key.table == query.table).count();
                let candidates = chunk_contract::IndexQuery { limit: query.limit + extra, ..query.clone() };
                let indexed = self.host.scan_index(&candidates)?;
                let mut rows: BTreeMap<_, _> = indexed.rows.into_iter().collect();
                for (key, write) in &self.writes {
                    if key.table == query.table {
                        rows.remove(&key.id);
                        if let Some(value) = &write.value
                            && query.matches(&indexed.fields, value)
                        {
                            rows.insert(key.id.clone(), value.clone());
                        }
                    }
                }
                let mut rows: Vec<_> = rows.into_iter().collect();
                rows.sort_by(|a, b| chunk_contract::IndexQuery::compare(&indexed.fields, a, b));
                rows.truncate(query.limit);
                serde_json::to_value(rows)?
            }
        };
        let encoded = serde_json::to_string(&value)?;
        if encoded.len() > bounds::JSON_BYTES {
            return Err(Refusal::Error("Read result exceeds size limit".into()));
        }
        Ok(encoded)
    }

    /// Buffers a JSON put or delete of one document.
    /// # Errors
    /// Refuses queries, an exhausted budget, invalid keys and oversized or too many writes.
    pub fn write(&mut self, request: &str) -> Result<(), Refusal> {
        self.charge()?;
        if self.mode != Mode::Mutation {
            return Err(Refusal::Error("Query cannot write".into()));
        }
        if request.len() > bounds::JSON_BYTES {
            return Err(Refusal::Error("Document size limit exceeded".into()));
        }
        let bytes = request.len();
        let (key, value) = match serde_json::from_str(request)? {
            WriteRequest::Put { key, value } => (key, Some(value)),
            WriteRequest::Delete { key } => (key, None),
        };
        if key.table.is_empty()
            || key.table.len() > bounds::TABLE_BYTES
            || key.id.is_empty()
            || key.id.len() > bounds::DOCUMENT_ID_BYTES
        {
            return Err(Refusal::Error("Invalid document key".into()));
        }
        if self.writes.len() >= bounds::WRITES && !self.writes.contains_key(&key) {
            return Err(Refusal::Error("Write count limit exceeded".into()));
        }
        let previous = self.writes.get(&key).map_or(0, |write| write.bytes);
        if self.write_bytes - previous + bytes > bounds::WRITE_BYTES {
            return Err(Refusal::Error("Write byte limit exceeded".into()));
        }
        self.write_bytes = self.write_bytes - previous + bytes;
        self.writes.insert(key, Buffered { value, bytes });
        Ok(())
    }

    /// Records a mutation's JSON [`ScheduleIntent`], returning the job ID it assigns to a `run_at`, otherwise `null`.
    /// # Errors
    /// Refuses queries, cancelled invocations, oversized or too many intents, and client-chosen job IDs.
    pub fn schedule(&mut self, request: &str) -> Result<String, Refusal> {
        if self.mode != Mode::Mutation || self.cancellation.is_cancelled() {
            return Err(Refusal::Error("Mutation scheduler capability expired or unavailable".into()));
        }
        if request.len() > 64 * 1024 || self.jobs.len() >= 16 {
            return Err(Refusal::Range("Scheduled intent limit"));
        }
        let mut intent: ScheduleIntent = serde_json::from_str(request)?;
        let value = if let ScheduleIntent::RunAt { id, .. } = &mut intent {
            if id.is_some() {
                return Err(Refusal::Error("Job identity is host-owned".into()));
            }
            let sequence = u32::try_from(self.jobs.len()).unwrap_or(u32::MAX);
            let generated = self.host.schedule_id(sequence)?;
            *id = Some(generated.clone());
            Value::String(generated)
        } else {
            Value::Null
        };
        self.jobs.push(intent);
        Ok(serde_json::to_string(&value)?)
    }

    pub fn read_caller(&mut self) {
        self.host.read_caller();
    }

    pub fn read_time(&mut self) {
        self.host.read_time();
    }

    /// The buffered writes, in key order, and the scheduled intents.
    #[must_use]
    pub fn finish(self) -> (Vec<Write>, Vec<ScheduleIntent>) {
        let writes = self.writes.into_iter().map(|(key, write)| Write { key, value: write.value }).collect();
        (writes, self.jobs)
    }
}

/// An invocation's controlled time and randomness, and the logs it writes.
pub struct Profile {
    timestamp: i64,
    random: u64,
    logs: Vec<Log>,
    log_bytes: usize,
}

impl Profile {
    /// # Errors
    /// Rejects a timestamp outside JavaScript's `Date` range.
    pub fn new(timestamp: i64, seed: u64) -> Result<Self, Error> {
        // Date's range fits within the integers exactly represented by a JS number.
        if !(-8_640_000_000_000_000..=8_640_000_000_000_000).contains(&timestamp) {
            return Err(Error::Invalid("snapshot timestamp outside Date range"));
        }
        Ok(Self { timestamp, random: seed, logs: Vec::new(), log_bytes: 0 })
    }

    /// Milliseconds since the Unix epoch.
    #[must_use]
    pub fn timestamp(&self) -> i64 {
        self.timestamp
    }

    /// The next 64 bits of the invocation's `SplitMix64` stream.
    pub fn next_random(&mut self) -> u64 {
        self.random = self.random.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.random;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    /// A number in `[0, 1)` from the top 53 bits of [`Self::next_random`].
    #[allow(clippy::cast_precision_loss)]
    pub fn random(&mut self) -> f64 {
        (self.next_random() >> 11) as f64 / 9_007_199_254_740_992.0
    }

    /// # Errors
    /// Refuses a 33rd message or more than 16 KiB in all.
    pub fn log(&mut self, level: &str, message: &str) -> Result<(), Refusal> {
        if self.logs.len() >= 32 || self.log_bytes + message.len() > 16 * 1024 {
            return Err(Refusal::Range("Invocation log limit exceeded"));
        }
        self.log_bytes += message.len();
        self.logs.push(Log { level: level.into(), message: message.into() });
        Ok(())
    }

    #[must_use]
    pub fn into_logs(self) -> Vec<Log> {
        self.logs
    }
}

/// Hashes up to 1 MiB with SHA-1, SHA-256, SHA-384 or SHA-512.
/// # Errors
/// Refuses larger input and other algorithms.
pub fn digest(algorithm: &str, input: &[u8]) -> Result<Vec<u8>, Refusal> {
    use sha2::Digest;
    if input.len() > 1024 * 1024 {
        return Err(Refusal::Range("Digest input limit exceeded"));
    }
    Ok(match algorithm {
        "SHA-1" => sha1::Sha1::digest(input).to_vec(),
        "SHA-256" => sha2::Sha256::digest(input).to_vec(),
        "SHA-384" => sha2::Sha384::digest(input).to_vec(),
        "SHA-512" => sha2::Sha512::digest(input).to_vec(),
        _ => return Err(Refusal::Type("Unsupported digest algorithm")),
    })
}
