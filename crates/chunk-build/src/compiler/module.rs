//! Compiles a bundle into a deployment's WebAssembly module with scriptc, and reads the contract the module declares.

use std::{fs, future::Future, io, path::Path, time::Instant};

use chunk_contract::Logs;
use chunk_wasm::{Clock, Config, Host, HostError, LogStream, Runtime};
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

/// Serves `chunk_describe` in the environment an invocation gives a module until it starts: the clock at zero, no
/// randomness, and no op but `log`, within an invocation's log budget.
#[derive(Default)]
struct Describe(Logs);

impl Host for Describe {
    fn call(&mut self, op: &str, request: &[u8], _: usize) -> impl Future<Output = Result<Vec<u8>, HostError>> + Send {
        std::future::ready(if std::str::from_utf8(request).is_err() {
            Err(HostError::Reject(br#"{"name":"TypeError","message":"Host requests must be UTF-8"}"#.to_vec()))
        } else if op == "log" {
            self.0.serve(request).map(|()| b"null".to_vec()).map_err(|refusal| {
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
        self.0.output(stream == LogStream::Stderr, bytes);
    }

    fn time(&mut self, _: Clock) -> u64 {
        0
    }

    fn random(&mut self, _: &mut [u8]) -> Result<(), String> {
        Err("Top-level code can't use randomness; use it inside a handler".into())
    }
}

/// The rules a description was checked under. Bump it when [`Describe`] or the limits it applies change, so cached
/// descriptions are checked again.
const DESCRIBE_RULES: u32 = 1;

/// What `wasm` describes, reusing the description of the module `name` last compiled to when it and the rules it was
/// checked under are unchanged.
pub(super) fn described(project: &Path, name: &str, wasm: &[u8]) -> io::Result<Vec<u8>> {
    let cache = project.join(".chunk/scriptc").join(name).join("describe.json");
    let digest = format!("{DESCRIBE_RULES}:{:x}\n", Sha256::digest(wasm));
    if let Ok(cached) = fs::read(&cache)
        && let Some(description) = cached.strip_prefix(digest.as_bytes())
    {
        return Ok(description.to_vec());
    }
    let description = describe(wasm)?;
    let mut file =
        tempfile::NamedTempFile::new_in(cache.parent().ok_or_else(|| error("describe cache has no parent"))?)?;
    io::Write::write_all(&mut file, &[digest.as_bytes(), &description].concat())?;
    file.persist(&cache).map_err(error)?;
    Ok(description)
}

/// Runs `wasm`'s `chunk_describe` without host capabilities, within a query's limits and time.
fn describe(wasm: &[u8]) -> io::Result<Vec<u8>> {
    let config = Config {
        max_memory: chunk_contract::MODULE_MEMORY_BYTES,
        max_message_bytes: chunk_contract::MODULE_MESSAGE_BYTES,
        ..Config::default()
    };
    let runtime = Runtime::new(&config).map_err(error)?;
    let module = runtime.load(wasm).map_err(error)?;
    let executor = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
    executor.block_on(module.describe(Describe::default(), Instant::now() + chunk_contract::MODULE_EXECUTION)).map_err(
        |failure| match failure {
            chunk_wasm::CallError::Failed(body) => io::Error::other(String::from_utf8_lossy(&body).into_owned()),
            chunk_wasm::CallError::Host(message) => io::Error::other(message),
            failure => error(failure),
        },
    )
}

/// Compiles a test script with the SDK's runtime, caching the module by its inputs.
pub(super) fn script(script: &str) -> io::Result<Vec<u8>> {
    let toolchain = Toolchain::install()?;
    let mut hasher = Sha256::new();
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
    let wasm = compile(root.path(), &staging, "script")?;
    let parent = cached.parent().ok_or_else(|| error("script cache has no parent"))?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    io::Write::write_all(&mut file, &wasm)?;
    file.persist(&cached).map_err(error)?;
    Ok(wasm)
}
