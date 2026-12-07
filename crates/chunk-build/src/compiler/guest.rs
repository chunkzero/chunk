//! Runs a compiled backend's exports on chunk-wasm against a scripted host, for tests.

use std::{
    future::Future,
    path::Path,
    time::{Duration, Instant},
};

use chunk_wasm::{CallError, Clock, Config, Host, HostError, LogStream, Runtime};
use serde_json::{Value, json};

type Serve = Box<dyn FnMut(&str, Value) -> Option<Value> + Send>;

struct Scripted(Serve);

impl Host for Scripted {
    fn call(&mut self, op: &str, request: &[u8], _: usize) -> impl Future<Output = Result<Vec<u8>, HostError>> + Send {
        let request = serde_json::from_slice(request).unwrap_or(Value::Null);
        let reply = (self.0)(op, request).or_else(|| match op {
            "invocation" | "caller" | "log" => Some(Value::Null),
            "env" => Some(json!({})),
            "secrets" => Some(json!([])),
            _ => None,
        });
        std::future::ready(match reply {
            Some(reply) => Ok(reply.to_string().into_bytes()),
            None => Err(HostError::Reject(
                json!({"name": "Error", "message": format!("unexpected {op}")}).to_string().into_bytes(),
            )),
        })
    }

    fn log(&mut self, _: LogStream, _: &[u8]) {}

    fn time(&mut self, _: Clock) -> u64 {
        0
    }

    fn random(&mut self, bytes: &mut [u8]) -> Result<(), String> {
        bytes.fill(0);
        Ok(())
    }
}

/// Calls `export` of the module in `output/backend.wasm` with `args`. `serve` answers the guest's ops, returning
/// `None` for an op it doesn't serve; `invocation` and `caller` default to `null`, `env` to `{}` and `secrets` to `[]`,
/// and anything else is refused. Returns the JSON result, or the guest's error body.
pub(crate) fn invoke(
    output: &Path,
    export: &str,
    args: &Value,
    serve: impl FnMut(&str, Value) -> Option<Value> + Send + 'static,
) -> Result<Value, String> {
    let wasm = std::fs::read(output.join("backend.wasm")).unwrap();
    let runtime = Runtime::new(&Config::default()).unwrap();
    let module = runtime.load(&wasm).unwrap();
    let executor = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    match executor.block_on(module.call(Scripted(Box::new(serve)), export, args.to_string().as_bytes(), deadline)) {
        Ok(result) => Ok(serde_json::from_slice(&result).unwrap()),
        Err(CallError::Failed(body)) => Err(String::from_utf8_lossy(&body).into_owned()),
        Err(error) => panic!("{error}"),
    }
}
