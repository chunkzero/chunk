//! A few gauges and counters for operating the environment, reported to management best effort.

use super::Managed;
use chunk_control::NodeStatus;
use chunk_management::v1;
use chunk_proto::sync::v1::NodePhase;
use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    time::{Duration, SystemTime},
};
use tokio::time::MissedTickBehavior;

/// How often metrics are reported.
const INTERVAL: Duration = Duration::from_secs(10);
/// How long one report may take; a lost one isn't sent again.
const TIMEOUT: Duration = Duration::from_secs(5);
/// The most samples management takes in one report.
const MAX_BATCH: usize = 1000;
/// How often [`Managed::publish_stats`] rewrites its file.
const STATS_INTERVAL: Duration = Duration::from_secs(5);

impl Managed<'_> {
    /// Reports [`Self::samples`] every [`INTERVAL`].
    pub(super) async fn report_metrics(&self) -> Infallible {
        let mut tick = tokio::time::interval(INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut ticks = Ticks::default();
        loop {
            tick.tick().await;
            let mut samples = self.samples(&mut ticks);
            while !samples.is_empty() {
                let rest = samples.split_off(samples.len().min(MAX_BATCH));
                let request = v1::ReportMetricsRequest { samples: std::mem::replace(&mut samples, rest) };
                match tokio::time::timeout(TIMEOUT, self.client.report_metrics(&request)).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => tracing::debug!(%error, "metrics not reported"),
                    Err(_) => tracing::debug!("metrics not reported in time"),
                }
            }
        }
    }

    /// Publishes the log bytes waiting for upload to `stats.json` in the state directory every [`STATS_INTERVAL`], for
    /// the cell agent that runs this core. Best effort.
    pub(super) async fn publish_stats(&self) -> Infallible {
        let mut tick = tokio::time::interval(STATS_INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let stats = serde_json::json!({ "upload_lag_bytes": self.core.upload_lag().unwrap_or(0) });
            let temporary = self.stats.with_extension("json.tmp");
            let written = async {
                tokio::fs::write(&temporary, stats.to_string()).await?;
                tokio::fs::rename(&temporary, &self.stats).await
            };
            if let Err(error) = written.await {
                tracing::debug!(%error, "stats not published");
            }
        }
    }

    /// Players, sessions and JVMs from control and their JVMs' health reports, connections gateways report, backend
    /// work in flight, and this process's CPU time, memory and dropped log lines. What can't be read is left out.
    fn samples(&self, ticks: &mut Ticks) -> Vec<v1::MetricSample> {
        let mut samples = Samples { time: SystemTime::now(), instance_id: &self.instance_id, list: Vec::new() };
        if let Ok(control) = self.core.control() {
            if let Ok(online) = control.online_players() {
                samples.add("online_players", gauge(online as u64));
            }
            samples.add("logins_total", gauge(control.logins()));
            if let Ok(nodes) = control.nodes() {
                let live: Vec<_> = nodes.into_iter().filter(|node| node.phase != NodePhase::Stopped).collect();
                host_samples(&live, &ticks.rates(&live), &mut samples);
            }
        }
        samples.add("gateway_connections", gauge(self.core.gateway_connections()));
        if let Some(backend) = self.core.backend() {
            samples.add("backend_work_in_flight", gauge(backend.activity().observe().in_flight as u64));
        }
        #[cfg(unix)]
        samples.add("process_cpu_seconds_total", {
            let cpu = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
            Duration::new(cpu.tv_sec.unsigned_abs(), u32::try_from(cpu.tv_nsec).unwrap_or(0)).as_secs_f64()
        });
        if let Some(resident) = resident_bytes() {
            samples.add("process_resident_memory_bytes", gauge(resident));
        }
        samples.add("log_lines_dropped_total", gauge(self.telemetry.lines().dropped()));
        samples.list
    }
}

/// The samples of one report.
struct Samples<'a> {
    time: SystemTime,
    instance_id: &'a str,
    list: Vec<v1::MetricSample>,
}

impl Samples<'_> {
    fn add(&mut self, name: &str, value: f64) {
        self.labelled(name, &[], value);
    }

    fn labelled(&mut self, name: &str, labels: &[(&str, &str)], value: f64) {
        self.list.push(v1::MetricSample {
            name: name.into(),
            labels: labels.iter().map(|&(key, value)| (key.into(), value.into())).collect(),
            time: Some(self.time.into()),
            value,
            instance_id: self.instance_id.into(),
        });
    }
}

/// Totals over the `live` hosts, players and sessions of each app, and each host's own health under its ID.
fn host_samples(live: &[NodeStatus], tick_rates: &HashMap<String, f64>, samples: &mut Samples) {
    let health = || live.iter().filter_map(|node| node.health.as_ref());
    samples.add("jvm_hosts", gauge(live.len() as u64));
    samples.add("sessions", gauge(health().map(|health| u64::from(health.sessions)).sum()));
    samples.add("jvm_heap_used_bytes", gauge(health().map(|health| health.heap_used_bytes).sum()));
    samples.add("jvm_heap_max_bytes", gauge(health().map(|health| health.heap_max_bytes).sum()));
    samples
        .add("jvm_tick_age_max_millis", gauge(health().map(|health| health.last_tick_age_millis).max().unwrap_or(0)));
    if let Some(slowest) = tick_rates.values().copied().reduce(f64::min) {
        samples.add("jvm_tick_rate_min", slowest);
    }
    let mut apps = BTreeMap::<&str, (u64, u64)>::new();
    for node in live {
        let (players, sessions) = apps.entry(&node.app).or_default();
        if let Some(health) = &node.health {
            *players += u64::from(health.players);
            *sessions += u64::from(health.sessions);
        }
        let labels = [("host", node.host.as_str()), ("app", &node.app), ("deployment", &node.deployment)];
        let phase = node.phase.as_str_name().trim_start_matches("NODE_PHASE_").to_ascii_lowercase();
        let [host, app, deployment] = labels;
        samples.labelled("host_phase", &[host, app, deployment, ("phase", &phase)], 1.0);
        let Some(health) = &node.health else { continue };
        for (name, value) in [
            ("host_players", gauge(health.players.into())),
            ("host_sessions", gauge(health.sessions.into())),
            ("host_heap_used_bytes", gauge(health.heap_used_bytes)),
            ("host_heap_max_bytes", gauge(health.heap_max_bytes)),
            ("host_cpu_load", health.process_cpu_load),
            ("host_gc_millis_total", gauge(health.gc_time_millis)),
        ] {
            // A JVM that can't measure its CPU load reports a negative one.
            if value >= 0.0 {
                samples.labelled(name, &labels, value);
            }
        }
        if let Some(&rate) = tick_rates.get(&node.host) {
            samples.labelled("host_tick_rate", &labels, rate);
        }
    }
    for (app, (players, sessions)) in apps {
        samples.labelled("app_players", &[("app", app)], gauge(players));
        samples.labelled("app_sessions", &[("app", app)], gauge(sessions));
    }
}

/// Each host's ticks as of the last report, to tell its rate from.
#[derive(Default)]
struct Ticks(HashMap<String, (u64, u64)>);

impl Ticks {
    /// The ticks per second each host ran since the last call, for those observed again since.
    fn rates(&mut self, live: &[NodeStatus]) -> HashMap<String, f64> {
        let mut rates = HashMap::new();
        let mut seen = HashMap::new();
        for node in live {
            let Some(health) = &node.health else { continue };
            let now = (health.tick_count, node.observed_at_ms);
            if let Some(&(count, at)) = self.0.get(&node.host)
                && now.1 > at
            {
                rates.insert(node.host.clone(), gauge(now.0.saturating_sub(count)) * 1000.0 / gauge(now.1 - at));
            }
            seen.insert(node.host.clone(), now);
        }
        self.0 = seen;
        rates
    }
}

#[allow(clippy::cast_precision_loss)]
fn gauge(value: u64) -> f64 {
    value as f64
}

/// This process's resident memory, from `/proc/self/status`.
fn resident_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chunk_proto::sync::v1::JvmHealth;

    fn node(host: &str, app: &str, tick_count: u64, observed_at_ms: u64) -> NodeStatus {
        NodeStatus {
            host: host.into(),
            deployment: "dep".into(),
            app: app.into(),
            profile: String::new(),
            phase: NodePhase::Online,
            health: Some(JvmHealth {
                tick_count,
                players: 3,
                sessions: 1,
                process_cpu_load: -1.0,
                ..JvmHealth::default()
            }),
            observed_at_ms,
            consecutive_failures: 0,
            warm_pool: None,
            one_session: false,
        }
    }

    fn value(samples: &Samples, name: &str, label: Option<(&str, &str)>) -> Option<f64> {
        let matches = |sample: &&v1::MetricSample| {
            sample.name == name && label.is_none_or(|(key, value)| sample.labels.get(key).is_some_and(|l| l == value))
        };
        samples.list.iter().find(matches).map(|sample| sample.value)
    }

    #[test]
    fn hosts_report_their_own_health_their_apps_totals_and_their_tick_rate() {
        let mut ticks = Ticks::default();
        assert!(ticks.rates(&[node("a", "lobby", 100, 1_000)]).is_empty());
        let live = [node("a", "lobby", 300, 11_000), node("b", "lobby", 50, 11_000), node("c", "arena", 9, 11_000)];
        let rates = ticks.rates(&live);
        let mut samples = Samples { time: SystemTime::UNIX_EPOCH, instance_id: "core", list: Vec::new() };
        host_samples(&live, &rates, &mut samples);
        assert_eq!(value(&samples, "host_tick_rate", Some(("host", "a"))), Some(20.0));
        assert_eq!(value(&samples, "host_tick_rate", Some(("host", "b"))), None);
        assert_eq!(value(&samples, "jvm_tick_rate_min", None), Some(20.0));
        assert_eq!(value(&samples, "app_players", Some(("app", "lobby"))), Some(6.0));
        assert_eq!(value(&samples, "app_players", Some(("app", "arena"))), Some(3.0));
        assert_eq!(value(&samples, "host_phase", Some(("phase", "online"))), Some(1.0));
        assert_eq!(value(&samples, "host_cpu_load", None), None);
        // Observed at the same time as before, so nothing is known about its rate.
        assert!(ticks.rates(&live).is_empty());
    }
}
