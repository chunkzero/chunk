use std::{
    collections::BTreeSet,
    fmt, io,
    sync::{Arc, PoisonError, RwLock},
};

use futures_util::{StreamExt, TryStreamExt, stream::BoxStream};
use object_store::{
    CredentialProvider, GetOptions, ObjectMeta, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload,
    aws::{AmazonS3Builder, AwsCredential},
    path::Path,
    prefix::PrefixStore,
};

use super::{Listed, ObjectStorage};
use crate::{Error, Result};

/// How much of an object each request of [`S3::get_into`] downloads, and how many requests run at once.
const RANGE_BYTES: u64 = 1 << 20;
const RANGES: usize = 8;

/// Where an S3-compatible bucket keeps the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct S3Bucket {
    pub name: String,
    pub region: String,
    /// The endpoint URL, for stores other than AWS; an `http://` URL allows plain HTTP.
    pub endpoint: Option<String>,
    /// A key prefix within the bucket.
    pub prefix: Option<String>,
}

impl S3Bucket {
    /// Reads `CHUNK_REPLICATION_BUCKET`, or `None` when it is unset, with the optional `CHUNK_REPLICATION_ENDPOINT`,
    /// `CHUNK_REPLICATION_REGION` (default `us-east-1`) and `CHUNK_REPLICATION_PREFIX`.
    pub(super) fn from_env() -> Option<Self> {
        Some(Self {
            name: variable("CHUNK_REPLICATION_BUCKET")?,
            region: variable("CHUNK_REPLICATION_REGION").unwrap_or_else(|| "us-east-1".into()),
            endpoint: variable("CHUNK_REPLICATION_ENDPOINT"),
            prefix: variable("CHUNK_REPLICATION_PREFIX"),
        })
    }
}

/// Keys that sign a bucket's requests. Clones share them, so [`Self::replace`] reaches every store that signs with
/// them from its next request on.
#[derive(Clone)]
pub struct S3Credentials(Arc<RwLock<Arc<AwsCredential>>>);

impl S3Credentials {
    /// `session_token` is set for temporary credentials.
    #[must_use]
    pub fn new(access_key_id: String, secret_access_key: String, session_token: Option<String>) -> Self {
        let keys = AwsCredential { key_id: access_key_id, secret_key: secret_access_key, token: session_token };
        Self(Arc::new(RwLock::new(Arc::new(keys))))
    }

    /// Signs later requests with `with`'s keys.
    pub fn replace(&self, with: &Self) {
        let keys = with.keys();
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = keys;
    }

    fn keys(&self) -> Arc<AwsCredential> {
        self.0.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub(super) fn from_env() -> Result<Self> {
        let (Some(key), Some(secret)) =
            (variable("CHUNK_REPLICATION_ACCESS_KEY_ID"), variable("CHUNK_REPLICATION_SECRET_ACCESS_KEY"))
        else {
            return Err(Error::Invalid("replication requires an access key ID and secret access key"));
        };
        Ok(Self::new(key, secret, None))
    }
}

impl fmt::Debug for S3Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("S3Credentials(..)")
    }
}

#[async_trait::async_trait]
impl CredentialProvider for S3Credentials {
    type Credential = AwsCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<AwsCredential>> {
        Ok(self.keys())
    }
}

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// S3-compatible storage with its own I/O runtime, callable from any thread.
pub(super) struct S3 {
    store: Arc<dyn ObjectStore>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl S3 {
    /// Uses `prefix`, or `CHUNK_REPLICATION_PREFIX` when it is `None`.
    pub fn from_env(prefix: Option<&str>) -> Result<Option<Self>> {
        let Some(mut bucket) = S3Bucket::from_env() else {
            return Ok(None);
        };
        if let Some(prefix) = prefix {
            bucket.prefix = Some(prefix.into());
        }
        Self::new(&bucket, S3Credentials::from_env()?).map(Some)
    }

    pub fn new(bucket: &S3Bucket, credentials: S3Credentials) -> Result<Self> {
        let mut builder = AmazonS3Builder::new()
            .with_bucket_name(&bucket.name)
            .with_region(&bucket.region)
            .with_credentials(Arc::new(credentials))
            // Deletes one object at a time with DELETE, which S3-compatible stores without bulk deletion also serve.
            .with_disable_bulk_delete(true);
        if let Some(endpoint) = &bucket.endpoint {
            builder = builder.with_allow_http(endpoint.starts_with("http://")).with_endpoint(endpoint);
        }
        let store = builder.build().map_err(io::Error::other)?;
        let store: Arc<dyn ObjectStore> = match &bucket.prefix {
            Some(prefix) => Arc::new(PrefixStore::new(store, prefix.as_str())),
            None => Arc::new(store),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("chunk-replication-io")
            .enable_all()
            .build()?;
        Ok(Self { store, runtime: Some(runtime) })
    }

    /// Waits on a channel instead of `block_on`, so callers may be inside another runtime. Errors name `operation` and
    /// `key` and are [`sanitized`].
    fn run<T: Send + 'static>(
        &self,
        operation: &str,
        key: &str,
        request: impl Future<Output = object_store::Result<T>> + Send + 'static,
    ) -> io::Result<T> {
        let runtime = self.runtime.as_ref().ok_or_else(|| io::Error::other("replication runtime stopped"))?;
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        runtime.spawn(async move {
            let _ = sender.send(request.await);
        });
        receiver.recv().map_err(io::Error::other)?.map_err(|error| sanitized(operation, key, &error))
    }

    fn collect(
        &self,
        prefix: &str,
        objects: BoxStream<'static, object_store::Result<ObjectMeta>>,
    ) -> io::Result<Vec<Listed>> {
        let listed = objects.map_ok(|object| Listed {
            key: object.location.to_string(),
            size: object.size,
            modified: object.last_modified.into(),
        });
        self.run("list", prefix, listed.try_collect())
    }
}

/// Describes a failed request by its operation, key, HTTP status, S3 error code and, when no response came, local I/O
/// error alone. S3 error bodies can echo the signed request, session token included, and `object_store`'s errors carry
/// the whole body after "Server returned".
fn sanitized(operation: &str, key: &str, error: &object_store::Error) -> io::Error {
    let text = error.to_string();
    let status = text
        .split_once("status code: ")
        .and_then(|(_, rest)| rest.get(..3))
        .filter(|status| status.bytes().all(|byte| byte.is_ascii_digit()));
    let code = text
        .split_once("<Code>")
        .and_then(|(_, rest)| rest.split_once("</Code>"))
        .map(|(code, _)| code)
        .filter(|code| (1..=64).contains(&code.len()) && code.bytes().all(|byte| byte.is_ascii_alphanumeric()));
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    let local = std::iter::from_fn(|| {
        let current = source?;
        source = current.source();
        Some(current)
    })
    .find_map(|error| error.downcast_ref::<io::Error>());
    let reason = match (status, code, local) {
        (Some(status), Some(code), _) => format!("HTTP {status} {code}"),
        (Some(status), None, _) => format!("HTTP {status}"),
        (None, Some(code), _) => code.to_owned(),
        (None, None, Some(local)) if !text.contains("Server returned") => local.to_string(),
        (None, None, _) => "no usable response".to_owned(),
    };
    io::Error::other(format!("S3 {operation} {key:?} failed: {reason}"))
}

impl ObjectStorage for S3 {
    fn put(&self, key: &str, bytes: Vec<u8>) -> io::Result<()> {
        let (store, path) = (self.store.clone(), Path::from(key));
        self.run("put", key, async move { store.put(&path, PutPayload::from(bytes)).await.map(|_| ()) })
    }

    /// Uploads more than one part as a multipart upload, aborting it on failure.
    fn put_parts(&self, key: &str, parts: &mut dyn Iterator<Item = io::Result<Vec<u8>>>) -> io::Result<()> {
        let first = parts.next().transpose()?.unwrap_or_default();
        let Some(second) = parts.next().transpose()? else {
            return self.put(key, first);
        };
        let (store, path) = (self.store.clone(), Path::from(key));
        let mut upload = self.run("put", key, async move { store.put_multipart(&path).await })?;
        let uploaded = [Ok(first), Ok(second)].into_iter().chain(parts).try_for_each(|part| {
            let part = upload.put_part(PutPayload::from(part?));
            self.run("put", key, part)
        });
        match uploaded {
            Ok(()) => self.run("put", key, async move { upload.complete().await.map(|_| ()) }),
            Err(error) => {
                let _ = self.run("abort", key, async move { upload.abort().await });
                Err(error)
            }
        }
    }

    fn create(&self, key: &str, bytes: Vec<u8>) -> io::Result<bool> {
        let (store, path) = (self.store.clone(), Path::from(key));
        self.run("create", key, async move {
            let options = PutOptions { mode: PutMode::Create, ..PutOptions::default() };
            match store.put_opts(&path, PutPayload::from(bytes), options).await {
                Ok(_) => Ok(true),
                Err(object_store::Error::AlreadyExists { .. } | object_store::Error::Precondition { .. }) => Ok(false),
                Err(error) => Err(error),
            }
        })
    }

    fn get(&self, key: &str) -> io::Result<Vec<u8>> {
        let (store, path) = (self.store.clone(), Path::from(key));
        self.run("get", key, async move { store.get(&path).await?.bytes().await }).map(Vec::from)
    }

    /// Downloads the object in ranges, [`RANGES`] at a time, each with its own timeout and retries. A download as one
    /// request would fail for good once it outlasts them.
    fn get_into(&self, key: &str, writer: &mut dyn io::Write) -> io::Result<()> {
        let (store, path) = (self.store.clone(), Path::from(key));
        let first = GetOptions { range: Some((0..RANGE_BYTES).into()), ..GetOptions::default() };
        let (meta, bytes) = self.run("get", key, async move {
            let result = store.get_opts(&path, first).await?;
            Ok((result.meta.clone(), result.bytes().await?))
        })?;
        writer.write_all(&bytes)?;
        let (store, path, size) = (self.store.clone(), Path::from(key), meta.size);
        // Ranges of an object replaced meanwhile must not mix with the first one's.
        let options = GetOptions { if_match: meta.e_tag, ..GetOptions::default() };
        let mut ranges = futures_util::stream::iter(1..size.div_ceil(RANGE_BYTES))
            .map(move |index| {
                let range = index * RANGE_BYTES..size.min((index + 1) * RANGE_BYTES);
                let (store, path) = (store.clone(), path.clone());
                let options = GetOptions { range: Some(range.into()), ..options.clone() };
                async move { store.get_opts(&path, options).await?.bytes().await }
            })
            .buffered(RANGES)
            .boxed();
        loop {
            let (rest, bytes) = self.run("get", key, async move {
                let bytes = ranges.try_next().await?;
                Ok((ranges, bytes))
            })?;
            let Some(bytes) = bytes else { return Ok(()) };
            writer.write_all(&bytes)?;
            ranges = rest;
        }
    }

    fn list(&self, prefix: &str) -> io::Result<Vec<Listed>> {
        self.collect(prefix, self.store.list(Some(&Path::from(prefix))))
    }

    fn list_after(&self, prefix: &str, after: &str) -> io::Result<Vec<Listed>> {
        self.collect(prefix, self.store.list_with_offset(Some(&Path::from(prefix)), &Path::from(after)))
    }

    fn directories(&self, prefix: &str) -> io::Result<BTreeSet<String>> {
        let (store, path) = (self.store.clone(), Path::from(prefix));
        let listed = self.run("list", prefix, async move { store.list_with_delimiter(Some(&path)).await })?;
        Ok(listed.common_prefixes.iter().filter_map(|path| Some(path.filename()?.to_owned())).collect())
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        let (store, path) = (self.store.clone(), Path::from(key));
        self.run("delete", key, async move {
            match store.delete(&path).await {
                Err(object_store::Error::NotFound { .. }) => Ok(()),
                result => result,
            }
        })
    }
}

impl Drop for S3 {
    fn drop(&mut self) {
        // Dropping a runtime blocks, which panics inside async contexts.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests;
