//! The `watches/<host>` topic: every query one JVM follows, for all its sessions and players, on one stream.
//! `chunk:watch` adds a query to it and `chunk:unwatch` drops some, so what a JVM follows changes without a new
//! stream. Each query is a backend group of its own, run as its own caller.

use super::super::{
    CallRequest, NAME_BYTES, SyncService,
    auth::{Class, Principal},
    caller::Grant,
    errors,
    streams::Sender,
};
use super::changed;
use chunk_backend::{Call, GroupSubscription};
use chunk_proto::sync::v1::{Entry, Error, JvmUnwatch, JvmWatch, SubscribeRequest, Update, entry::State, error::Code};
use prost::Message;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};
use tokio_util::sync::CancellationToken;

pub(in super::super) const PREFIX: &str = "watches/";

/// The most queries one JVM follows at once.
const WATCHES: usize = 4096;

/// The current stream of each host's topic.
#[derive(Default)]
pub(in super::super) struct Streams(Mutex<HashMap<String, Arc<Stream>>>);

struct Stream {
    id: String,
    sender: Sender,
    /// What ends each query the stream follows, by key.
    watches: Mutex<HashMap<String, CancellationToken>>,
    ended: CancellationToken,
}

pub(in super::super) struct Watches {
    host: String,
    id: String,
    grant: Grant,
    streams: Arc<Streams>,
}

pub(super) fn open(service: &SyncService, principal: Principal, request: &SubscribeRequest) -> Result<Watches, Error> {
    let host = request.topic.strip_prefix(PREFIX).unwrap_or_default().to_owned();
    if principal.class != (Class::Jvm { host: host.clone() }) {
        return Err(errors::denied("only the host's own JVM follows its topic"));
    }
    if !request.arguments.is_empty() || !request.deployment.is_empty() || request.caller.is_some() {
        return Err(errors::invalid("the watches topic takes no arguments, deployment or caller"));
    }
    let id = service.streams.id(request, &principal.credential);
    let grant = Grant::new(service.credentials.clone(), principal, "", None);
    Ok(Watches { host, id, grant, streams: service.watches.clone() })
}

impl Watches {
    /// Sends an empty snapshot, and then what the stream's queries send, until the client leaves, core stops, the
    /// JVM's credential is revoked or a newer stream takes over.
    pub async fn run(self, sender: Sender, stop: CancellationToken) {
        let Self { host, id, grant, streams } = self;
        let first = Update { snapshot: true, stream: id.clone(), ..Update::default() };
        let stream = Arc::new(Stream { id, sender, watches: Mutex::default(), ended: CancellationToken::new() });
        // A client names the stream once it read this, so the stream is found by then.
        streams.replace(host.clone(), stream.clone());
        stream.sender.send(first);
        let error = tokio::select! {
            () = stop.cancelled() => Some(errors::error(Code::Unavailable, "core is stopping")),
            () = stream.ended.cancelled() => Some(errors::error(Code::Stopped, "a newer stream superseded this one")),
            error = grant.revoked() => Some(error),
            () = stream.sender.closed() => None,
        };
        streams.remove(&host, &stream);
        if let Some(error) = error {
            stream.sender.fail(error);
        }
    }
}

impl Streams {
    fn replace(&self, host: String, stream: Arc<Stream>) {
        let old = self.0.lock().unwrap_or_else(PoisonError::into_inner).insert(host, stream);
        if let Some(old) = old {
            old.ended.cancel();
        }
    }

    fn remove(&self, host: &str, stream: &Arc<Stream>) {
        stream.ended.cancel();
        let mut streams = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if streams.get(host).is_some_and(|current| Arc::ptr_eq(current, stream)) {
            streams.remove(host);
        }
    }

    fn current(&self, host: &str, id: &str) -> Result<Arc<Stream>, Error> {
        let streams = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let current = streams.get(host).filter(|stream| stream.id == id).cloned();
        current.ok_or_else(|| errors::error(Code::Stopped, "the stream was superseded or is unknown"))
    }
}

/// Adds the query `request` names to the JVM's current stream. A key the stream already follows changes nothing.
pub(in super::super) async fn watch(
    service: &SyncService,
    principal: &Principal,
    request: &CallRequest,
) -> Result<(), Error> {
    let stream = stream(service, principal, request)?;
    let (deployment, caller) = service.scope(principal, &request.deployment, request.caller.as_ref())?;
    let JvmWatch { key, function, arguments_json } = decode(&request.arguments)?;
    if key.is_empty() || key.len() > NAME_BYTES {
        return Err(errors::invalid("a watch's key has between 1 and 512 bytes"));
    }
    let arguments = std::str::from_utf8(&arguments_json).ok().and_then(|text| chunk_backend::Json::parse(text).ok());
    let arguments = arguments.ok_or_else(|| errors::invalid("arguments are not JSON"))?;
    let call = Call { deployment, function, arguments, caller };
    let group = service.app.backend().subscribe_group(vec![call]).await;
    let group = group.map_err(|failure| errors::backend(&failure))?;
    let grant =
        Grant::new(service.credentials.clone(), principal.clone(), &request.deployment, request.caller.as_ref());
    let ended = stream.ended.child_token();
    {
        let mut watches = stream.watches.lock().unwrap_or_else(PoisonError::into_inner);
        if watches.contains_key(&key) {
            return Ok(());
        }
        if watches.len() >= WATCHES {
            return Err(errors::invalid(format!("a JVM watches at most {WATCHES} queries")));
        }
        watches.insert(key.clone(), ended.clone());
    }
    drop(tokio::spawn(follow(stream, key, group, grant, ended)));
    Ok(())
}

/// Drops the queries `request` names from the JVM's current stream, if it follows them.
pub(in super::super) fn unwatch(
    service: &SyncService,
    principal: &Principal,
    request: &CallRequest,
) -> Result<(), Error> {
    if !request.deployment.is_empty() || request.caller.is_some() {
        return Err(errors::invalid("chunk:unwatch takes no deployment or caller"));
    }
    let stream = stream(service, principal, request)?;
    let JvmUnwatch { keys } = decode(&request.arguments)?;
    stream.unwatch(keys);
    Ok(())
}

fn stream(service: &SyncService, principal: &Principal, request: &CallRequest) -> Result<Arc<Stream>, Error> {
    let Class::Jvm { host } = &principal.class else {
        return Err(errors::denied("only a JVM watches queries"));
    };
    service.watches.current(host, &request.stream)
}

fn decode<T: Message + Default>(arguments: &[u8]) -> Result<T, Error> {
    T::decode(arguments).map_err(|_| errors::invalid("arguments are not the method's message"))
}

impl Stream {
    /// Sends `key`'s state unless the key was dropped.
    fn send(&self, key: &str, state: State) {
        let watches = self.watches.lock().unwrap_or_else(PoisonError::into_inner);
        if watches.contains_key(key) {
            let upserts = vec![Entry { key: key.to_owned(), state: Some(state) }];
            self.sender.send(Update { upserts, ..Update::default() });
        }
    }

    fn unwatch(&self, keys: Vec<String>) {
        let mut watches = self.watches.lock().unwrap_or_else(PoisonError::into_inner);
        let mut removed = keys;
        removed.retain(|key| watches.remove(key).map(|ended| ended.cancel()).is_some());
        if !removed.is_empty() {
            self.sender.send(Update { removed, ..Update::default() });
        }
    }
}

/// Sends each new result of `key`'s query. Drops the key once its caller is gone or its group ends, as when its
/// deployment retires.
async fn follow(
    stream: Arc<Stream>,
    key: String,
    mut group: GroupSubscription,
    grant: Grant,
    ended: CancellationToken,
) {
    let mut changes = grant.changes();
    loop {
        let update = tokio::select! {
            () = ended.cancelled() => return,
            () = changed(&mut changes) => None,
            update = group.next() => match update {
                Ok(update) => Some(update),
                Err(_) => break,
            },
        };
        if grant.check().is_err() {
            break;
        }
        for result in update.into_iter().flat_map(|update| update.results) {
            let state = match result {
                Ok(json) => State::Value(json),
                Err(failure) => State::Error(errors::backend(&failure)),
            };
            stream.send(&key, state);
        }
    }
    stream.unwatch(vec![key]);
}
