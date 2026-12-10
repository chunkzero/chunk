//! Cell density and wake measurements. All processes and stores belong to this run.
mod storage;
mod worker;

pub use worker::{is_worker, run as worker};

use crate::{
    backend,
    config::{Config, Functions, Scenario},
    load, metrics, resources, sync,
};
use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};
use worker::Init;

const MIB: u64 = 1_048_576;

struct Process {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Process {
    async fn start(mode: &str, init: Option<&Init>) -> Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg(mode)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let input = child.stdin.take().context("worker input")?;
        let output = BufReader::new(child.stdout.take().context("worker output")?);
        let mut process = Self { child, input: Some(input), output };
        if let Some(init) = init {
            process.send(init).await?;
            if mode == "--cell-agent" {
                process.read::<()>().await?;
            }
        }
        Ok(process)
    }

    fn pid(&self) -> Result<u32> {
        self.child.id().context("worker exited")
    }

    async fn send(&mut self, value: &impl Serialize) -> Result<()> {
        let bytes = format!("{}\n", serde_json::to_string(value)?);
        self.input.as_mut().context("worker input closed")?.write_all(bytes.as_bytes()).await?;
        Ok(())
    }

    async fn read<T: DeserializeOwned>(&mut self) -> Result<T> {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(90), self.output.read_line(&mut line)).await??;
        serde_json::from_str(&line).context("worker readiness")
    }

    async fn stop(mut self) -> Result<()> {
        self.input.take();
        let status = tokio::time::timeout(Duration::from_secs(100), self.child.wait())
            .await
            .context("worker shutdown timed out")??;
        ensure!(status.success(), "worker failed: {status}");
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Workers have their own process group; include any cores if graceful shutdown failed or was cancelled.
        if let Some(pid) =
            self.child.id().and_then(|pid| i32::try_from(pid).ok()).and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
}

pub async fn run(config: Arc<Config>, output: &Path) -> Result<()> {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    // Include a 1 GiB allowance for restore scratch space, runner and generator; this is not an allocation promise.
    ensure!(!rustix::process::geteuid().is_root(), "run cell benchmarks as an unprivileged user");
    let allowance = (u64::from(config.cores) * 128 + 1024) * MIB;
    ensure!(allowance < system.available_memory() / 2, "cell run needs more than half the available RAM");
    eprintln!("Compiling the benchmark bundle; cell allowance {} MiB", allowance / MIB);
    let destination = output.to_path_buf();
    let bundle = tokio::task::spawn_blocking(move || backend::compile(&destination)).await??;
    let state = tempfile::tempdir_in(output)?;
    let runner =
        if config.functions == Functions::Runner { Some(Process::start("--cell-runner", None).await?) } else { None };
    let mut runner = runner;
    let runner_connection = match &mut runner {
        Some(process) => Some(process.read().await?),
        None => None,
    };
    let ports: Vec<_> =
        (0..config.cores).map(|_| std::net::TcpListener::bind("127.0.0.1:0")).collect::<std::io::Result<_>>()?;
    let init = Init {
        state: state.path().join("cell"),
        bundle,
        cores: config.cores,
        runner: runner_connection,
        ports: ports
            .iter()
            .map(|listener| listener.local_addr().map(|address| address.port()))
            .collect::<std::io::Result<_>>()?,
    };
    drop(ports);
    let mut agent = Process::start("--cell-agent", Some(&init)).await?;
    let result = tokio::select! {
        result = measure(config, output, &init, &mut agent, runner.as_ref()) => result,
        result = tokio::signal::ctrl_c() => { result?; Err(anyhow::anyhow!("cell benchmark interrupted")) },
    };
    let shutdown = agent.stop().await;
    let runner_shutdown = match runner {
        Some(process) => process.stop().await,
        None => Ok(()),
    };
    result?;
    shutdown?;
    runner_shutdown
}

fn directory(init: &Init, index: u32) -> PathBuf {
    init.state.join("cores").join(format!("bench-{index}"))
}

async fn desired(agent: &mut Process, init: &Init, awake: u32) -> Result<()> {
    agent.send(&(0..init.cores).map(|index| index < awake).collect::<Vec<_>>()).await
}

async fn ready(init: &Init, awake: u32) -> Result<Vec<(u32, sync::Connection)>> {
    let waiting = async {
        let mut cores = Vec::new();
        for index in 0..awake {
            loop {
                let connection = fs::read(directory(init, index).join("ready.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<sync::Connection>(&bytes).ok());
                let pid = fs::read_to_string(init.state.join("pids").join(format!("bench-{index}")))
                    .ok()
                    .and_then(|pid| pid.split_whitespace().next()?.parse::<u32>().ok());
                if let (Some(pid), Some(connection)) = (pid, connection)
                    && let Ok(mut rpc) = sync::connect(&connection.endpoint).await
                    && sync::call(
                        &mut rpc,
                        &connection.cli,
                        chunk_proto::sync::v1::CallRequest {
                            method: "shared/players/load".into(),
                            arguments: br#"{"player":"p0"}"#.to_vec(),
                            deployment: sync::DEPLOYMENT.into(),
                            ..Default::default()
                        },
                    )
                    .await
                    .is_ok()
                {
                    cores.push((pid, connection));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        Ok(cores)
    };
    tokio::time::timeout(Duration::from_secs(90), waiting)
        .await
        .context("cell cores did not become ready (inspect stderr for exits or RSS kills)")?
}

async fn asleep(agent: &mut Process, init: &Init) -> Result<()> {
    desired(agent, init, 0).await?;
    tokio::time::timeout(Duration::from_secs(95), async {
        while fs::read_dir(init.state.join("pids")).is_ok_and(|mut entries| entries.next().is_some()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("cores did not stop")?;
    for index in 0..init.cores {
        let _ = fs::remove_file(directory(init, index).join("ready.json"));
    }
    Ok(())
}

fn memories(pids: &[u32]) -> Result<Value> {
    let samples: Vec<_> = pids.iter().map(|pid| resources::process_memory(*pid)).collect::<Result<_>>()?;
    let sum = |field: &str| samples.iter().filter_map(|sample| sample[field].as_u64()).sum::<u64>();
    Ok(
        json!({"processes": samples, "rss_bytes":sum("rss_bytes"), "pss_bytes":sum("pss_bytes"), "private_bytes":sum("private_bytes")}),
    )
}

async fn sample(pids: &[u32], seconds: u32) -> Result<Value> {
    let mut samples = Vec::new();
    for _ in 0..seconds * 5 {
        samples.push(memories(pids)?);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let peak = |field: &str| samples.iter().filter_map(|sample| sample[field].as_u64()).max().unwrap_or_default();
    let per_core = samples
        .iter()
        .flat_map(|sample| sample["processes"].as_array().into_iter().flatten())
        .filter_map(|process| process["rss_bytes"].as_u64())
        .max()
        .unwrap_or_default();
    Ok(
        json!({"peak_rss_bytes":peak("rss_bytes"), "peak_pss_bytes":peak("pss_bytes"), "peak_private_bytes":peak("private_bytes"),
        "max_core_rss_bytes": per_core, "samples":samples}),
    )
}

fn puts(init: &Init) -> u64 {
    (0..init.cores)
        .map(|index| fs::metadata(directory(init, index).join("objects/puts")).map_or(0, |file| file.len()))
        .sum()
}

async fn measure(
    config: Arc<Config>,
    output: &Path,
    init: &Init,
    agent: &mut Process,
    runner: Option<&Process>,
) -> Result<()> {
    eprintln!("One idle core…");
    desired(agent, init, 1).await?;
    let single = ready(init, 1).await?;
    sync::seed(&single[0].1, config.population).await?;
    tokio::time::sleep(Duration::from_secs(6)).await;
    let one = sample(&[single[0].0], config.seconds).await?;
    desired(agent, init, init.cores).await?;
    let cores = ready(init, init.cores).await?;
    for (_, connection) in cores.iter().skip(1) {
        sync::seed(connection, config.population).await?;
    }
    tokio::time::sleep(Duration::from_secs(6)).await;
    let pids: Vec<_> = cores.iter().map(|core| core.0).collect();
    let before = puts(init);
    let started = Instant::now();
    eprintln!("{} idle cores…", init.cores);
    let idle = sample(&pids, config.seconds).await?;
    let idle_puts = puts(init) - before;
    let idle_seconds = started.elapsed().as_secs_f64();
    let agent_memory = resources::process_memory(agent.pid()?)?;
    let busy = active(&config, init, &cores, &pids, runner).await?;
    let active = busy["memory"].clone();
    let busy_seconds = busy["seconds"].as_f64().context("busy seconds")?;
    let busy_puts = busy["puts"].as_u64().context("busy puts")?;
    asleep(agent, init).await?;
    eprintln!("Same {} idle cores in one process…", init.cores);
    let shared_init = Init { state: init.state.with_file_name("shared"), ..init.clone() };
    let mut shared = Process::start("--cell-shared", Some(&shared_init)).await?;
    let shared_result = async {
        let connections: Vec<sync::Connection> = shared.read().await?;
        for connection in connections {
            sync::seed(&connection, config.population).await?;
        }
        tokio::time::sleep(Duration::from_secs(6)).await;
        sample(&[shared.pid()?], config.seconds).await
    }
    .await;
    shared.stop().await?;
    let shared_memory = shared_result?;
    fs::write(
        output.join("memory.json"),
        serde_json::to_vec_pretty(
            &json!({"one_core":one,"idle":idle,"busy":busy,"shared_process":shared_memory,"agent":agent_memory}),
        )?,
    )?;
    let (warm, cold, store_bytes) = wakes(&config, output, init, agent).await?;
    metrics::save(&warm, &output.join("warm-wake.hdr"))?;
    metrics::save(&cold, &output.join("cold-wake.hdr"))?;
    let overhead = (metrics::count(idle["peak_rss_bytes"].as_u64().context("idle RSS")?)
        - metrics::count(shared_memory["peak_rss_bytes"].as_u64().context("shared RSS")?))
        / f64::from(init.cores - 1)
        / metrics::count(MIB);
    let mib = |bytes: &Value| bytes.as_u64().map(|bytes| metrics::count(bytes) / metrics::count(MIB));
    let packing = u64::from(config.cell_memory_mib) * 80 / 100 / 128;
    let targets = json!([
        {"metric":"idle core RSS MiB", "target":"≤48", "measured":mib(&idle["max_core_rss_bytes"]), "pass":idle["max_core_rss_bytes"].as_u64().is_some_and(|bytes| bytes <= 48*MIB)},
        {"metric":"active core RSS MiB", "target":"≤128", "measured":mib(&active["max_core_rss_bytes"]), "pass":if config.population <= 50 && config.subscribers <= 50 {active["max_core_rss_bytes"].as_u64().map(|bytes| bytes <= 128*MIB)} else {None}},
        {"metric":"extra RSS per additional process MiB", "target":"≤10", "measured":overhead, "pass":overhead <= 10.0},
        {"metric":"awake cores in configured budget (projection)", "target":"≥96 per 16 GiB", "measured":packing, "pass":if config.cell_memory_mib == 16384 {Some(packing >= 96)} else {None}},
        {"metric":"warm p50 ms", "target":"≤1000", "measured":metrics::count(warm.value_at_quantile(0.5))/1000.0, "pass":warm.value_at_quantile(0.5)<=1_000_000},
        {"metric":"warm p99 ms", "target":"≤3000", "measured":metrics::count(warm.value_at_quantile(0.99))/1000.0, "pass":warm.value_at_quantile(0.99)<=3_000_000},
        {"metric":"cold p50 ms (local object storage)", "target":"≤5000 for 100 MiB", "measured":metrics::count(cold.value_at_quantile(0.5))/1000.0, "pass":if store_bytes >= 100*MIB {Some(cold.value_at_quantile(0.5)<=5_000_000)} else {None}}
    ]);
    let difference = |field: &str| -> Result<f64> {
        Ok((metrics::count(idle[field].as_u64().context("idle memory")?)
            - metrics::count(shared_memory[field].as_u64().context("shared memory")?))
            / f64::from(init.cores - 1)
            / metrics::count(MIB))
    };
    let marginal_rss = (metrics::count(idle["peak_rss_bytes"].as_u64().context("idle RSS")?)
        - metrics::count(one["peak_rss_bytes"].as_u64().context("one RSS")?))
        / f64::from(init.cores - 1)
        / metrics::count(MIB);
    let summary = json!({"schema_version":1, "targets":targets, "one_core":one, "idle":idle, "active":active,
        "shared_process":shared_memory, "agent":agent_memory,
        "per_additional_process_mib":{"rss":overhead,"pss":difference("peak_pss_bytes")?,"private":difference("peak_private_bytes")?,"marginal_core_rss":marginal_rss}, "runner":busy["runner"],
        "warm_us":metrics::distribution(&warm), "cold_us":metrics::distribution(&cold), "cold_store_bytes":store_bytes,
        "writes":busy["writes"], "subscriptions":busy["subscriptions"],
        "logical_object_puts":{"idle":idle_puts,"busy":busy_puts,"idle_seconds":idle_seconds,"busy_seconds":busy_seconds,
            "idle_per_core_hour":metrics::count(idle_puts)*3600.0/idle_seconds/f64::from(init.cores),
            "busy_per_core_hour":metrics::count(busy_puts)*3600.0/busy_seconds/f64::from(init.cores)},
        "limitations":["Local filesystem ObjectStorage stand-in; no S3 network, HTTP retries or multipart request pricing.",
            "Production supervisor with RSS polling; core library startup bypasses management attach and artifact download.",
            "RSS sums count shared pages repeatedly; PSS and private bytes are also recorded. Shared cores use one Tokio runtime and separate backend engines.",
            "128 MiB plan, two Tokio workers/core; packing reserves 20% for OS/services and is a projection, not a 96-core stress test.",
            "Synthetic mutation/subscription workload, not Minecraft clients. Short PUT windows exclude startup/shutdown and long-term compaction.",
            "Warm wakes retain disk cache; cold wakes delete local state but retain local object-store/page cache. Small wake samples do not establish tail confidence."]});
    write_summary(output, &summary)
}

fn write_summary(output: &Path, summary: &Value) -> Result<()> {
    let targets = &summary["targets"];
    fs::write(output.join("summary.json"), serde_json::to_vec_pretty(summary)?)?;
    let mut markdown = String::from("| Metric | Target | Measured | Result |\n| --- | --- | --- | --- |\n");
    for row in targets.as_array().context("targets table")? {
        let status = match row["pass"].as_bool() {
            Some(true) => "pass",
            Some(false) => "fail",
            None => "not assessed",
        };
        writeln!(
            markdown,
            "| {} | {} | {} | {status} |",
            row["metric"].as_str().unwrap_or_default(),
            row["target"].as_str().unwrap_or_default(),
            row["measured"]
        )?;
    }
    writeln!(
        markdown,
        "\nLogical PUTs/core-hour: idle {}, busy {}. Runner RSS bytes: {}.",
        summary["logical_object_puts"]["idle_per_core_hour"],
        summary["logical_object_puts"]["busy_per_core_hour"],
        summary["runner"]["rss_bytes"]
    )?;
    markdown.push_str("\nSee summary.json for resource samples, workload accounting, PUT windows and limitations. Cold wake and PUT figures use a local ObjectStorage stand-in, not an S3 service.\n");
    fs::write(output.join("summary.md"), &markdown)?;
    println!("{markdown}");
    Ok(())
}

async fn fill(connection: &sync::Connection, mib: u32) -> Result<()> {
    let mut rpc = sync::connect(&connection.endpoint).await?;
    for index in 0..mib * 4 {
        sync::call(
            &mut rpc,
            &connection.cli,
            chunk_proto::sync::v1::CallRequest {
                operation_id: format!("ballast-{index}"),
                method: "shared/ballast/add".into(),
                arguments: serde_json::to_vec(&json!({"part": index}))?,
                deployment: sync::DEPLOYMENT.into(),
                ..Default::default()
            },
        )
        .await
        .with_context(|| format!("seeding cold-store payload {index}"))?;
    }
    Ok(())
}

async fn active(
    config: &Arc<Config>,
    init: &Init,
    cores: &[(u32, sync::Connection)],
    pids: &[u32],
    runner: Option<&Process>,
) -> Result<Value> {
    let mut workload = (**config).clone();
    workload.rate = Some(config.rate());
    workload.scenario = Scenario::SyncQueries;
    let workload = Arc::new(workload);
    let mut loads = tokio::task::JoinSet::new();
    let mut streams = Vec::new();
    let mut lanes = Vec::new();
    for (_, connection) in cores {
        let subscriptions = sync::subscribe(connection, &workload).await?;
        let mut clients = VecDeque::new();
        for _ in 0..workload.concurrency {
            clients.push_back(load::Client::Sync(
                sync::Writer::connect(connection, &workload, subscriptions.clone()).await?,
            ));
        }
        let warmup = load::run(workload.clone(), &mut clients, config.warmup, 0).await?;
        ensure!(
            warmup.errors.is_empty() && warmup.dropped_busy == 0 && warmup.dropped_late == 0,
            "cell warmup failed or dropped requests"
        );
        subscriptions.reset()?;
        streams.push(subscriptions);
        lanes.push(clients);
    }
    eprintln!("{} active cores, {} writes/s and {} subscriptions each…", init.cores, config.rate(), config.subscribers);
    let before = puts(init);
    let started = Instant::now();
    for mut clients in lanes {
        let workload = workload.clone();
        loads.spawn(async move {
            load::run(
                workload.clone(),
                &mut clients,
                workload.seconds,
                u64::from(workload.warmup) * u64::from(workload.rate()),
            )
            .await
        });
    }
    let active = sample(pids, config.seconds).await?;
    let busy_seconds = started.elapsed().as_secs_f64();
    let busy_puts = puts(init) - before;
    let runner_memory = runner.map(|process| resources::process_memory(process.pid()?)).transpose()?;
    let mut measurements = Vec::new();
    while let Some(stats) = loads.join_next().await {
        let stats = stats??;
        ensure!(
            stats.errors.is_empty() && stats.dropped_busy == 0 && stats.dropped_late == 0,
            "active workload failed or dropped requests: {}",
            stats.summary(config.seconds, 0)
        );
        measurements.push(stats.summary(config.seconds, 0));
    }
    let mut fanout = Vec::new();
    for subscriptions in streams {
        subscriptions.drain().await;
        let (summary, _) = subscriptions.freeze();
        ensure!(
            summary["entry_errors"] == 0 && summary["streams_ended"] == 0 && summary["unobserved_pairs"] == 0,
            "subscription workload failed: {summary}"
        );
        fanout.push(summary);
    }
    Ok(json!({"memory":active, "seconds":busy_seconds, "puts":busy_puts,
        "runner":runner_memory, "writes":measurements, "subscriptions":fanout}))
}

async fn wakes(
    config: &Config,
    output: &Path,
    init: &Init,
    agent: &mut Process,
) -> Result<(hdrhistogram::Histogram<u64>, hdrhistogram::Histogram<u64>, u64)> {
    let mut warm = metrics::histogram()?;
    for iteration in 0..config.wakes {
        eprintln!("Warm wake {}/{}, including desired-set delivery…", iteration + 1, config.wakes);
        let start = Instant::now();
        desired(agent, init, 1).await?;
        ready(init, 1).await?;
        warm.record(metrics::micros(start.elapsed()))?;
        asleep(agent, init).await?;
    }
    metrics::save(&warm, &output.join("warm-wake.hdr"))?;
    fs::write(output.join("warm.json"), serde_json::to_vec_pretty(&metrics::distribution(&warm))?)?;
    desired(agent, init, 1).await?;
    let seeded = ready(init, 1).await?;
    fill(&seeded[0].1, config.cold_store_mib).await?;
    asleep(agent, init).await?;
    let store = directory(init, 0).join("backend/environment.sqlite");
    let store_bytes = fs::metadata(&store).with_context(|| format!("measuring {}", store.display()))?.len();
    let mut cold = metrics::histogram()?;
    for iteration in 0..config.wakes {
        eprintln!("Cold wake {}/{}…", iteration + 1, config.wakes);
        // Preserve only remote objects. Remove the local database, its WAL, compiled cache and connection records.
        for entry in fs::read_dir(directory(init, 0))? {
            let entry = entry?;
            if entry.file_name() == "objects" {
                continue;
            }
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        let start = Instant::now();
        desired(agent, init, 1).await?;
        let restored = ready(init, 1).await?;
        cold.record(metrics::micros(start.elapsed()))?;
        ensure!(fs::metadata(&store)?.len() >= u64::from(config.cold_store_mib) * MIB, "cold restore lost store bytes");
        verify_payload(&restored[0].1, config.cold_store_mib * 4 - 1).await?;
        asleep(agent, init).await?;
    }
    Ok((warm, cold, store_bytes))
}

async fn verify_payload(connection: &sync::Connection, part: u32) -> Result<()> {
    let mut rpc = sync::connect(&connection.endpoint).await?;
    for part in [0, part] {
        let (result, _) = sync::call(
            &mut rpc,
            &connection.cli,
            chunk_proto::sync::v1::CallRequest {
                method: "shared/ballast/check".into(),
                arguments: serde_json::to_vec(&json!({"part":part}))?,
                deployment: sync::DEPLOYMENT.into(),
                ..Default::default()
            },
        )
        .await?;
        ensure!(result == b"262144", "restored payload {part} missing or truncated");
    }
    Ok(())
}
