use super::storage::Local;
use crate::target;
use anyhow::{Context, Result};
use chunk_management::v1::{CellCore, CellServiceAttachResponse, CoreLimits, CoreSlot};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::BufRead,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::watch,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize, Deserialize)]
pub struct Init {
    pub state: PathBuf,
    pub bundle: PathBuf,
    pub cores: u32,
    pub ports: Vec<u16>,
    pub runner: Option<String>,
}

pub fn is_worker() -> bool {
    matches!(std::env::args().nth(1).as_deref(), Some("exec" | "--cell-agent" | "--cell-shared" | "--cell-runner"))
        || std::env::var_os("CHUNK_BENCH_CELL_BUNDLE").is_some()
}

pub fn run() -> Result<()> {
    let mode = std::env::args().nth(1).unwrap_or_default();
    if mode == "exec" {
        return Err(chunk_cell::exec(&std::env::args_os().skip(2).collect::<Vec<_>>()).into());
    }
    let threads = if mode == "--cell-agent" { 1 } else { 2 };
    let runtime = crate::runtime(threads)?;
    if mode == "--cell-runner" {
        return runtime.block_on(runner());
    }
    if let Some(bundle) = std::env::var_os("CHUNK_BENCH_CELL_BUNDLE") {
        return runtime.block_on(async {
            let state = PathBuf::from(std::env::var("CHUNK_STATE")?);
            let executor = match std::env::var("CHUNK_FUNCTION_RUNNER") {
                Ok(endpoint) => chunk_backend::Executor::Remote {
                    endpoint,
                    credential: std::env::var("CHUNK_FUNCTION_RUNNER_CREDENTIAL")?,
                },
                Err(_) => chunk_backend::Executor::InProcess,
            };
            let core = start_core(
                &state,
                Path::new(&bundle),
                &std::env::var("CHUNK_ENVIRONMENT_ID")?,
                executor,
                Some(std::env::var("CHUNK_CORE_BIND")?.parse()?),
            )
            .await?;
            let connection = target::connection(&core)?;
            std::fs::write(state.join("ready.json"), serde_json::to_vec(&connection)?)?;
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?.recv().await;
            Ok(core.stop(|| {}).await?)
        });
    }
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let init: Init = serde_json::from_str(&line)?;
    runtime.block_on(async {
        if mode == "--cell-shared" {
            let mut cores = Vec::new();
            let mut connections = Vec::new();
            for index in 0..init.cores {
                let environment = format!("bench-{index}");
                let core = start_core(
                    &init.state.join(index.to_string()),
                    &init.bundle,
                    &environment,
                    executor(&init, &environment),
                    None,
                )
                .await?;
                connections.push(target::connection(&core)?);
                cores.push(core);
            }
            println!("{}", serde_json::to_string(&connections)?);
            BufReader::new(tokio::io::stdin()).read_line(&mut String::new()).await?;
            for core in cores {
                core.stop(|| {}).await?;
            }
            return Ok(());
        }
        agent(init).await
    })
}

fn executor(init: &Init, environment: &str) -> chunk_backend::Executor {
    init.runner.as_ref().map_or(chunk_backend::Executor::InProcess, |endpoint| chunk_backend::Executor::Remote {
        endpoint: endpoint.clone(),
        credential: chunk_runner::credential(b"bench", environment),
    })
}

async fn start_core(
    state: &Path,
    bundle: &Path,
    environment: &str,
    executor: chunk_backend::Executor,
    bind: Option<std::net::SocketAddr>,
) -> Result<chunk_environment::Core> {
    let objects = state.join("objects");
    std::fs::create_dir_all(&objects)?;
    let config = chunk_environment::CoreConfig {
        state: state.into(),
        control_record: state.join("control.json"),
        assets: state.join("assets"),
        bundle: Some(bundle.into()),
        environment: environment.into(),
        environment_name: None,
        secrets: chunk_backend::Secrets::default(),
        control_bind: "127.0.0.1:0".parse()?,
        core_bind: bind,
        private_address: None,
        java: "java".into(),
        environment_token: None,
        fresh: false,
        defers_retirement: false,
        replication: Some(chunk_store::Replication::new(Arc::new(Local(objects)))),
        fork: None,
        executor,
        limits: chunk_environment::CoreLimits {
            memory_mib: Some(128),
            disk_mib: Some(4096),
            upload_kib_per_second: Some(4096),
        },
    };
    Ok(chunk_environment::Core::start(config, || {}).await?)
}

async fn agent(init: Init) -> Result<()> {
    let executable = std::env::current_exe()?;
    let config = chunk_cell::Config {
        management_url: "http://127.0.0.1:9".into(),
        token: "bench".into(),
        state: init.state.clone(),
        private_address: [127, 0, 0, 1].into(),
        core_program: executable.clone(),
        exec_program: executable,
        cgroups: false,
        core_workers: 2,
        timing: chunk_cell::Timing::default(),
    };
    let (desired, receiver) = watch::channel(None);
    let stop = CancellationToken::new();
    println!("null");
    let supervisor = chunk_cell::run_local_for_bench(config, receiver, stop.clone());
    let input = async {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        let mut revision = 0;
        while let Some(line) = lines.next_line().await? {
            let running: Vec<bool> = serde_json::from_str(&line)?;
            anyhow::ensure!(running.len() == init.cores as usize, "wrong desired core count");
            revision += 1;
            let cores = running
                .into_iter()
                .enumerate()
                .map(|(index, running)| {
                    let mut env =
                        HashMap::from([("CHUNK_BENCH_CELL_BUNDLE".into(), init.bundle.display().to_string())]);
                    // The benchmark executable needs to find its dynamic libraries on systems that use them.
                    for name in ["LD_LIBRARY_PATH"] {
                        if let Ok(value) = std::env::var(name) {
                            env.insert(name.into(), value);
                        }
                    }
                    CellCore {
                        environment_id: format!("bench-{index}"),
                        environment_token: "bench".into(),
                        running,
                        slot: Some(CoreSlot {
                            port: u32::from(init.ports[index]),
                            uid: 40000 + u32::try_from(index).unwrap_or_default(),
                        }),
                        limits: Some(CoreLimits {
                            memory_mib: 128,
                            disk_mib: 4096,
                            upload_kib_per_second: 4096,
                            ..CoreLimits::default()
                        }),
                        function_runner: init.runner.clone().unwrap_or_default(),
                        function_runner_credential: init
                            .runner
                            .as_ref()
                            .map(|_| chunk_runner::credential(b"bench", &format!("bench-{index}")))
                            .unwrap_or_default(),
                        env,
                        ..CellCore::default()
                    }
                })
                .collect();
            desired.send_replace(Some(CellServiceAttachResponse { revision, cores }));
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::pin!(supervisor);
    let result = tokio::select! {
        result = &mut supervisor => return result.context("cell supervisor"),
        result = input => result,
    };
    stop.cancel();
    supervisor.await?;
    result
}

async fn runner() -> Result<()> {
    let key = b"bench";
    let mut config = chunk_runner::Config::new(key.to_vec());
    config.instances_per_environment = config.instances;
    let runner = chunk_runner::Runner::new(config)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    println!("{}", serde_json::to_string(&format!("http://{}", listener.local_addr()?))?);
    let stop = CancellationToken::new();
    let serving = runner.serve(listener, stop.clone());
    tokio::pin!(serving);
    let mut input = BufReader::new(tokio::io::stdin());
    let mut line = String::new();
    tokio::select! {
        result = &mut serving => return Ok(result?),
        _ = input.read_line(&mut line) => {},
    }
    stop.cancel();
    Ok(serving.await?)
}
