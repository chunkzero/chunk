//! Compiles a bundle into a deployment's WebAssembly module with scriptc, initializes it, and reads the contract the
//! module declares.

use std::{
    fs,
    future::Future,
    io,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Instant,
};

use chunk_contract::Logs;
use chunk_wasm::{CallError, Clock, Config, Host, HostError, LogStream, Runtime, SnapshotError};
use oxc_sourcemap::SourceMap;
use sha2::{Digest, Sha256};

use super::{bundle, error};
use crate::scriptc::{self, Toolchain};

/// scriptc's entry: a typed facade over the bundle, whose exports become `chunk_invoke` and `chunk_describe`.
const ENTRY: &str = r#"import { invoke as serve, describe as declare } from "./bundle.js";

export function invoke(): number {
  return serve() as number;
}

export function describe(): number {
  return declare() as number;
}
"#;

/// Keeps scriptc from reading the project's own `tsconfig.json`.
const TSCONFIG: &str = r#"{
  "compilerOptions": {
    "target": "ES2023",
    "module": "ESNext",
    "moduleResolution": "Bundler",
    "strict": true,
    "noEmit": true,
    "allowImportingTsExtensions": true,
    "types": [],
    "lib": ["ES2023"]
  },
  "files": ["entry.ts"]
}
"#;

/// Compiles `staging/bundle.js`, which [`bundle`] wrote, reporting scriptc's errors where their code came from.
///
/// scriptc caches by the directory it compiles in, so the bundle compiles in `project/.chunk/scriptc/<name>`, which
/// one build at a time holds.
pub(super) fn compile(project: &Path, staging: &Path, name: &str) -> io::Result<Vec<u8>> {
    let directory = project.join(".chunk/scriptc").join(name);
    fs::create_dir_all(&directory)?;
    let lock = fs::File::create(directory.join(".lock"))?;
    lock.lock()?;
    for file in ["bundle.js", "bundle.js.map"] {
        fs::copy(staging.join(file), directory.join(file))?;
    }
    fs::write(directory.join(bundle::BRIDGE), crate::sdk::source("bridge.ts"))?;
    fs::write(directory.join("entry.ts"), ENTRY)?;
    fs::write(directory.join("tsconfig.json"), TSCONFIG)?;
    let map = fs::read_to_string(directory.join("bundle.js.map"))?;
    let map = SourceMap::from_json_string(&map).map_err(error)?;
    let lines = map.generate_lookup_table();
    let bundled = directory.canonicalize()?.join("bundle.js");
    let locate = |file: &Path, line: u32, column: u32| {
        let original = (file == bundled)
            .then(|| map.lookup_token(&lines, line.saturating_sub(1), column.saturating_sub(1)))
            .flatten()
            .and_then(|token| Some((map.get_source(token.get_source_id()?)?, token)));
        match original {
            Some((source, token)) => format!("{source}({},{})", token.get_src_line() + 1, token.get_src_col() + 1),
            None => format!("{}({line},{column})", file.strip_prefix(project).unwrap_or(file).display()),
        }
    };
    scriptc::compile(&Toolchain::install()?, &directory, &locate)
}

/// The environment top-level code and `chunk_describe` run in: the clock at zero, no randomness, and no op but `log`,
/// within an invocation's log budget.
#[derive(Clone, Default)]
struct Describe(Arc<Mutex<Logs>>);

impl Describe {
    fn logs(&self) -> MutexGuard<'_, Logs> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Prints what top-level code logged: it runs only here, so no call logs it.
    fn report(&self) {
        for log in std::mem::take(&mut *self.logs()).into_entries() {
            eprintln!("Top-level console.{}: {}", log.level, log.message);
        }
    }
}

impl Host for Describe {
    fn call(&mut self, op: &str, request: &[u8], _: usize) -> impl Future<Output = Result<Vec<u8>, HostError>> + Send {
        std::future::ready(if std::str::from_utf8(request).is_err() {
            Err(HostError::Reject(br#"{"name":"TypeError","message":"Host requests must be UTF-8"}"#.to_vec()))
        } else if op == "log" {
            self.logs().serve(request).map(|()| b"null".to_vec()).map_err(|refusal| {
                HostError::Reject(
                    serde_json::json!({"name": refusal.name(), "message": refusal.to_string()})
                        .to_string()
                        .into_bytes(),
                )
            })
        } else {
            Err(HostError::Reject(br#"{"name":"Error","message":"Declarations can't reach the backend"}"#.to_vec()))
        })
    }

    fn log(&mut self, stream: LogStream, bytes: &[u8]) {
        self.logs().output(stream == LogStream::Stderr, bytes);
    }

    fn time(&mut self, _: Clock) -> u64 {
        0
    }

    fn random(&mut self, _: &mut [u8]) -> Result<(), String> {
        Err(chunk_contract::TOP_LEVEL_RANDOMNESS.into())
    }
}

/// The rules a module was initialized and described under. Bump it when [`Describe`], the limits it applies or how a
/// module is initialized change, so cached modules are initialized again.
const RULES: u32 = 2;

/// A module whose top-level code has run, and what it describes.
pub(super) struct Initialized {
    pub wasm: Vec<u8>,
    pub description: Vec<u8>,
}

/// Runs `wasm`'s top-level code, reusing the result for the module `name` last compiled to when it and the rules it was
/// checked under are unchanged.
pub(super) fn initialized(project: &Path, name: &str, wasm: &[u8]) -> io::Result<Initialized> {
    let cache = project.join(".chunk/scriptc").join(name).join("initialized");
    let key = format!("{RULES}:{:x}:", Sha256::digest(wasm));
    if let Some(cached) = fs::read(&cache).ok().and_then(|cached| decode(&cached, &key)) {
        return Ok(cached);
    }
    let module = initialize(wasm)?;
    let mut file = tempfile::NamedTempFile::new_in(cache.parent().ok_or_else(|| error("module cache has no parent"))?)?;
    let header = format!("{key}{}\n", module.description.len());
    io::Write::write_all(&mut file, &[header.as_bytes(), &module.description, &module.wasm].concat())?;
    file.persist(&cache).map_err(error)?;
    Ok(module)
}

/// Reads a cache entry: `key` and the description's length on one line, the description, then the module.
fn decode(cached: &[u8], key: &str) -> Option<Initialized> {
    let entry = cached.strip_prefix(key.as_bytes())?;
    let line = entry.iter().position(|byte| *byte == b'\n')?;
    let length = std::str::from_utf8(&entry[..line]).ok()?.parse().ok()?;
    let (description, wasm) = entry[line + 1..].split_at_checked(length)?;
    Some(Initialized { wasm: wasm.to_vec(), description: description.to_vec() })
}

/// Snapshots `wasm` once its top-level code has run, without host capabilities and within a query's limits and time,
/// so calls start from there. Then runs the snapshot's `chunk_describe` the same way.
fn initialize(wasm: &[u8]) -> io::Result<Initialized> {
    let config = Config {
        max_memory: chunk_contract::MODULE_MEMORY_BYTES,
        max_message_bytes: chunk_contract::MODULE_MESSAGE_BYTES,
        ..Config::default()
    };
    let runtime = Runtime::new(&config).map_err(error)?;
    let executor = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
    let host = Describe::default();
    let snapshot = executor.block_on(runtime.snapshot(wasm, host.clone(), chunk_contract::MODULE_EXECUTION));
    host.report();
    let wasm = snapshot.map_err(|failure| match failure {
        SnapshotError::Initialize(failure) => failed(failure),
        SnapshotError::Module(failure) => error(failure),
    })?;
    let module = runtime.load(&wasm).map_err(error)?;
    let deadline = Instant::now() + chunk_contract::MODULE_EXECUTION;
    let description = executor.block_on(module.describe(Describe::default(), deadline)).map_err(failed)?;
    Ok(Initialized { wasm, description })
}

/// The build error for top-level code or a `chunk_describe` that failed.
fn failed(failure: CallError) -> io::Error {
    match failure {
        CallError::Failed(body) => io::Error::other(String::from_utf8_lossy(&body).into_owned()),
        CallError::Host(message) => io::Error::other(message),
        failure => error(failure),
    }
}

/// Compiles a test script with the SDK's runtime, caching the module by its inputs.
pub(super) fn script(script: &str) -> io::Result<Vec<u8>> {
    let toolchain = Toolchain::install()?;
    let mut hasher = Sha256::new();
    hasher.update(RULES.to_le_bytes());
    for (name, source) in crate::sdk::SOURCES {
        hasher.update(name);
        hasher.update(source);
    }
    hasher.update(script);
    let cached = toolchain.path("cache/scripts").join(format!("{:x}.wasm", hasher.finalize()));
    if let Ok(wasm) = fs::read(&cached) {
        return Ok(wasm);
    }
    let root = tempfile::tempdir()?;
    let sdk = root.path().join("sdk");
    fs::create_dir(&sdk)?;
    for (name, source) in crate::sdk::SOURCES {
        fs::write(sdk.join(name), source)?;
    }
    fs::write(root.path().join("script.js"), script)?;
    let staging = root.path().join("build");
    fs::create_dir(&staging)?;
    let executor = tokio::runtime::Builder::new_current_thread().build()?;
    executor.block_on(bundle::script(root.path(), &staging, &sdk))?;
    let wasm = initialize(&compile(root.path(), &staging, "script")?)?.wasm;
    let parent = cached.parent().ok_or_else(|| error("script cache has no parent"))?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    io::Write::write_all(&mut file, &wasm)?;
    file.persist(&cached).map_err(error)?;
    Ok(wasm)
}
