use std::{
    path::Path,
    time::{Duration, Instant},
};

use chunk_wasm::{Clock, Config, Host, HostError, LogStream, Runtime};

use super::{Toolchain, compile, toolchain::VERSION};

struct Greeter;

impl Host for Greeter {
    fn call(
        &mut self,
        op: &str,
        request: &[u8],
        _max_reply: usize,
    ) -> impl Future<Output = Result<Vec<u8>, HostError>> + Send {
        std::future::ready(match op {
            "greet" => Ok([b"hello, ", request].concat()),
            _ => Err(HostError::Fatal(format!("unknown op {op}"))),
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

#[tokio::test(flavor = "multi_thread")]
async fn compiled_backend_runs_in_chunk_wasm() {
    let Ok(Some(toolchain)) = Toolchain::cached() else {
        eprintln!(
            "skipped: scriptc {VERSION} isn't cached for this host; run `cargo test -p chunk-build scriptc -- \
             --ignored` once to download it"
        );
        return;
    };
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/scriptc/fixture");
    let wasm = tokio::task::spawn_blocking(move || {
        compile(&toolchain, &fixture, &|file, line, column| format!("{}({line},{column})", file.display()))
    })
    .await
    .unwrap()
    .unwrap();

    let runtime = Runtime::new(&Config::default()).unwrap();
    let module = runtime.load(&wasm).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let result = module.call(Greeter, "players/greet", br#"{"who":"Steve"}"#, deadline).await.unwrap();
    assert_eq!(result, br#"{"name":"players/greet","reply":"hello, Steve"}"#);
    assert_eq!(module.describe(Greeter, deadline).await.unwrap(), b"{}");
}

#[test]
#[ignore = "downloads the scriptc toolchain, about 220 MB"]
fn installs_the_toolchain_once() {
    Toolchain::install().unwrap();
    assert!(Toolchain::cached().unwrap().is_some());
}
