//! Keeps the cell's core processes matching the desired set: starts, stops, replaces and restarts them, enforces their
//! limits, and deletes the state of environments the cell no longer holds.

use crate::{
    Config, Timing,
    cgroup::Cgroups,
    desired::{Desired, valid_id},
    process::{self, Programs},
    slot::{Running, Slot},
    usage,
};
use chunk_management::v1::{
    CellCore, CellEnforcement, CellServiceAttachRequest, CellServiceAttachResponse, CoreExit, CoreExitReason,
    CoreReport, CoreState, ReportCoresRequest,
};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::{fs::MetadataExt, fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

const MIB: u64 = 1024 * 1024;

pub(crate) struct Supervisor {
    programs: Programs,
    timing: Timing,
    /// Holds each core's state directory.
    cores: PathBuf,
    /// Holds each running core's process ID and start time, so a restarted agent can kill what an earlier one left.
    pids: PathBuf,
    cgroups: Option<Arc<Cgroups>>,
    /// Why cores aren't in cgroups, when they aren't.
    polling: Option<String>,
    root: bool,
    slots: BTreeMap<String, Slot>,
    events: (mpsc::UnboundedSender<Event>, mpsc::UnboundedReceiver<Event>),
    generation: u64,
    reports: watch::Sender<ReportCoresRequest>,
}

enum Event {
    Exited { environment: String, generation: u64, status: io::Result<ExitStatus> },
    Measured { environment: String, bytes: u64 },
    Deleted { environment: String, result: io::Result<()> },
}

enum Wake {
    Desired,
    Event(Event),
    Tick,
    Stop,
}

impl Supervisor {
    /// Prepares the state directory, kills cores an earlier agent left running, and finds the cores whose state the
    /// cell holds. `limits` holds the cgroups, or why cores aren't limited by them.
    pub(crate) fn new(config: Config, limits: Result<Cgroups, String>) -> io::Result<Self> {
        let (cores, pids) = (config.state.join("cores"), config.state.join("pids"));
        for (directory, mode) in [(&config.state, 0o711), (&cores, 0o711), (&pids, 0o700)] {
            fs::create_dir_all(directory)?;
            fs::set_permissions(directory, fs::Permissions::from_mode(mode))?;
        }
        kill_leftovers(&pids)?;
        let mut slots = BTreeMap::new();
        for entry in fs::read_dir(&cores)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if valid_id(&name) && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                slots.insert(name, Slot::default());
            }
        }
        let (cgroups, polling) = match limits {
            Ok(cgroups) => (Some(Arc::new(cgroups)), None),
            Err(reason) => (None, Some(reason)),
        };
        let programs = Programs {
            core: config.core_program,
            exec: config.exec_program,
            management_url: config.management_url,
            private_address: config.private_address,
            workers: config.core_workers,
        };
        Ok(Self {
            programs,
            timing: config.timing,
            cores,
            pids,
            cgroups,
            polling,
            root: rustix::process::geteuid().is_root(),
            slots,
            events: mpsc::unbounded_channel(),
            generation: 0,
            reports: watch::Sender::new(ReportCoresRequest::default()),
        })
    }

    pub(crate) fn timing(&self) -> Timing {
        self.timing
    }

    pub(crate) fn reports(&self) -> watch::Receiver<ReportCoresRequest> {
        self.reports.subscribe()
    }

    fn enforcement(&self) -> (CellEnforcement, String) {
        match &self.polling {
            Some(reason) => (CellEnforcement::Polling, reason.clone()),
            None => (CellEnforcement::Cgroup, String::new()),
        }
    }

    pub(crate) fn attach_request(&self, instance_id: String) -> CellServiceAttachRequest {
        CellServiceAttachRequest {
            instance_id,
            version: env!("CARGO_PKG_VERSION").into(),
            private_address: self.programs.private_address.to_string(),
            enforcement: self.enforcement().0.into(),
        }
    }

    /// Follows `desired` until `stop`, then has every core hand over its JVMs and waits for each to exit. Nothing starts, stops or is
    /// deleted before the first desired set arrives.
    pub(crate) async fn run(
        mut self,
        mut desired: watch::Receiver<Option<CellServiceAttachResponse>>,
        stop: CancellationToken,
    ) -> io::Result<()> {
        let mut tick = tokio::time::interval(self.timing.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut target: Option<Desired> = None;
        loop {
            let wake = tokio::select! {
                () = stop.cancelled() => Wake::Stop,
                Ok(()) = desired.changed() => Wake::Desired,
                Some(event) = self.events.1.recv() => Wake::Event(event),
                _ = tick.tick() => Wake::Tick,
            };
            match wake {
                Wake::Stop => break,
                Wake::Desired => {
                    target = desired.borrow_and_update().as_ref().map(|message| Desired::new(message, self.root));
                }
                Wake::Event(event) => self.handle(event),
                Wake::Tick => self.observe(),
            }
            if let Some(target) = &target {
                self.reconcile(target);
            }
            self.publish(target.as_ref());
        }
        self.shutdown().await;
        Ok(())
    }

    fn reconcile(&mut self, target: &Desired) {
        let now = Instant::now();
        for environment in target.cores.keys() {
            self.slots.entry(environment.clone()).or_default();
        }
        let environments: Vec<_> = self.slots.keys().cloned().collect();
        for environment in environments {
            let desired = target.cores.get(&environment);
            let slot = self.slots.get_mut(&environment).expect("listed above");
            if slot.held.as_ref().is_some_and(|held| desired.is_none_or(|core| !crate::desired::same_core(core, held)))
            {
                slot.held = None;
                slot.message.clear();
            }
            let cgroups = self.cgroups.as_deref().map(|cgroups| (cgroups, environment.as_str()));
            if let Some(running) = &slot.process {
                let keep = desired.is_some_and(|core| core.running && **core == *running.core);
                let problem = if keep { over_limit(slot, running, self.polling.is_some()) } else { None };
                // Under another start, management counts the core as stopped since, and its JVMs with it.
                let replaced = desired.is_some_and(|core| core.running && core.start == running.core.start);
                let running = slot.process.as_mut().expect("running");
                if !keep {
                    if replaced {
                        running.hand_over(now);
                    } else {
                        running.stop(CoreExitReason::Stopped, now);
                    }
                }
                match problem {
                    Some(Limit::Memory) => running.kill(CoreExitReason::Memory, now, cgroups),
                    Some(Limit::Disk) => {
                        running.stop(CoreExitReason::Disk, now);
                        slot.held = Some(running.core.clone());
                        slot.message = "its state directory passed its disk limit".into();
                    }
                    None => {}
                }
                if let Some(problem) = problem {
                    tracing::warn!(core = environment, ?problem, "stopping a core past its limit");
                }
                slot.process.as_mut().expect("running").escalate(now, self.timing.grace, cgroups);
                continue;
            }
            match desired {
                Some(core) if core.running => {
                    let ready = slot.held.is_none() && !slot.deleting && slot.retry_at.is_none_or(|at| now >= at);
                    if ready {
                        self.start(&environment, core, now);
                    }
                }
                Some(_) => {}
                None if slot.deleting => {}
                None => self.delete(&environment),
            }
        }
    }

    fn start(&mut self, environment: &str, core: &Arc<CellCore>, now: Instant) {
        let started = self.spawn(environment, core);
        let slot = self.slots.get_mut(environment).expect("listed");
        match started {
            Ok(running) => {
                tracing::info!(core = environment, pid = running.process.pid, "core started");
                slot.process = Some(running);
                slot.message.clear();
                slot.measured = None;
                // A predecessor's readings must not count against the new process.
                slot.resident_bytes = 0;
                slot.cpu_micros = 0;
            }
            Err(error) => {
                tracing::warn!(core = environment, %error, "core didn't start");
                slot.message = format!("the core didn't start: {error}");
                slot.fail(now, &self.timing, Duration::ZERO);
            }
        }
    }

    fn spawn(&mut self, environment: &str, core: &Arc<CellCore>) -> io::Result<Running> {
        let directory = self.cores.join(environment);
        let uid = self.root.then(|| core.slot.unwrap_or_default().uid);
        prepare(&directory, uid)?;
        let limits = core.limits.unwrap_or_default();
        let cgroup = self.cgroups.as_ref().map(|cgroups| cgroups.prepare(environment, &limits)).transpose()?;
        let oom_kills = self.cgroups.as_ref().map_or(0, |cgroups| cgroups.oom_kills(environment));
        let (process, mut child) = process::spawn(&self.programs, core, &directory, cgroup.as_deref(), uid)?;
        let started = usage::start_time(process.pid).unwrap_or_default();
        fs::write(self.pids.join(environment), format!("{} {started}", process.pid))?;
        self.generation += 1;
        let (events, generation, environment) = (self.events.0.clone(), self.generation, environment.to_owned());
        tokio::spawn(async move {
            let status = child.wait().await;
            _ = events.send(Event::Exited { environment, generation, status });
        });
        Ok(Running { process, generation, core: core.clone(), started: Instant::now(), oom_kills, stop: None })
    }

    fn delete(&mut self, environment: &str) {
        let slot = self.slots.get_mut(environment).expect("listed");
        slot.deleting = true;
        tracing::info!(core = environment, "deleting the state of a core the cell no longer holds");
        let (directory, cgroups) = (self.cores.join(environment), self.cgroups.clone());
        let (events, environment) = (self.events.0.clone(), environment.to_owned());
        tokio::task::spawn_blocking(move || {
            let result = match fs::remove_dir_all(&directory) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                result => result,
            };
            let result = result.and_then(|()| cgroups.map_or(Ok(()), |cgroups| cgroups.remove(&environment)));
            _ = events.send(Event::Deleted { environment, result });
        });
    }

    fn handle(&mut self, event: Event) {
        let now = Instant::now();
        match event {
            Event::Exited { environment, generation, status } => {
                let Some(slot) = self.slots.get_mut(&environment) else { return };
                let Some(running) = slot.process.take_if(|running| running.generation == generation) else { return };
                _ = fs::remove_file(self.pids.join(&environment));
                let oom =
                    self.cgroups.as_ref().is_some_and(|cgroups| cgroups.oom_kills(&environment) > running.oom_kills);
                let reason = running.exit_reason(oom);
                let status = status.ok();
                slot.last_exit = Some(CoreExit {
                    time: Some(SystemTime::now().into()),
                    code: status.and_then(|status| status.code()),
                    signal: status.and_then(|status| status.signal()),
                    reason: reason.into(),
                });
                slot.measured = None;
                if matches!(reason, CoreExitReason::Crashed | CoreExitReason::Memory) {
                    tracing::warn!(core = environment, ?status, ?reason, "core exited unasked");
                    slot.fail(now, &self.timing, running.started.elapsed());
                } else {
                    tracing::info!(core = environment, ?reason, "core stopped");
                    slot.failures = 0;
                    slot.retry_at = None;
                }
            }
            Event::Measured { environment, bytes } => {
                if let Some(slot) = self.slots.get_mut(&environment) {
                    slot.measuring = false;
                    slot.disk_bytes = bytes;
                }
            }
            Event::Deleted { environment, result: Ok(()) } => {
                self.slots.remove(&environment);
            }
            Event::Deleted { environment, result: Err(error) } => {
                tracing::warn!(core = environment, %error, "core state not deleted; trying again");
                if let Some(slot) = self.slots.get_mut(&environment) {
                    slot.deleting = false;
                }
            }
        }
    }

    /// Reads each running core's usage, and starts measuring directories that are due.
    fn observe(&mut self) {
        let now = Instant::now();
        for (environment, slot) in &mut self.slots {
            let directory = self.cores.join(environment);
            if let Some(running) = &slot.process {
                let pid = running.process.pid;
                slot.resident_bytes = usage::resident_bytes(pid).unwrap_or(slot.resident_bytes);
                slot.cpu_micros = usage::cpu_micros(pid).unwrap_or(slot.cpu_micros);
                slot.upload_lag_bytes = usage::upload_lag(&directory).unwrap_or(slot.upload_lag_bytes);
            }
            let due = match slot.measured {
                None => true,
                Some(at) => slot.process.is_some() && now.duration_since(at) >= self.timing.disk,
            };
            if due && !slot.measuring && !slot.deleting {
                slot.measured = Some(now);
                slot.measuring = true;
                let (events, environment) = (self.events.0.clone(), environment.clone());
                tokio::task::spawn_blocking(move || {
                    let bytes = usage::disk_bytes(&directory);
                    _ = events.send(Event::Measured { environment, bytes });
                });
            }
        }
    }

    /// Publishes the report, waking the reporter when more than usage changed.
    fn publish(&self, target: Option<&Desired>) {
        let now = Instant::now();
        let mut cores: Vec<CoreReport> = self
            .slots
            .iter()
            .map(|(environment, slot)| {
                let mut report = slot.report(environment, target, now);
                if let Some(problem) = target.and_then(|target| target.problems.get(environment)) {
                    report.state = CoreState::Failed.into();
                    report.message.clone_from(problem);
                }
                report
            })
            .collect();
        for environment in target.map(|target| target.invalid.as_slice()).unwrap_or_default() {
            cores.push(CoreReport {
                environment_id: environment.clone(),
                state: CoreState::Failed.into(),
                message: "invalid environment ID".into(),
                ..CoreReport::default()
            });
        }
        let (enforcement, enforcement_message) = self.enforcement();
        let report = ReportCoresRequest {
            instance_id: String::new(),
            desired_revision: target.map_or(0, |target| target.revision),
            cores,
            enforcement: enforcement.into(),
            enforcement_message,
            machine: usage::machine(&self.cores),
        };
        self.reports.send_if_modified(|current| {
            let changed = without_usage(current) != without_usage(&report);
            *current = report;
            changed
        });
    }

    /// Asks every core to hand over to the one the cell's next agent starts and waits for each to exit, killing those that don't in time.
    async fn shutdown(&mut self) {
        let mut tick = tokio::time::interval(self.timing.tick);
        loop {
            let now = Instant::now();
            let mut running = false;
            for (environment, slot) in &mut self.slots {
                if let Some(process) = &mut slot.process {
                    running = true;
                    process.hand_over(now);
                    let cgroups = self.cgroups.as_deref().map(|cgroups| (cgroups, environment.as_str()));
                    process.escalate(now, self.timing.grace, cgroups);
                }
            }
            if !running {
                return;
            }
            let event = tokio::select! {
                Some(event) = self.events.1.recv() => Some(event),
                _ = tick.tick() => None,
            };
            if let Some(event) = event {
                self.handle(event);
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Limit {
    Memory,
    Disk,
}

/// The limit a running core passed, of those the agent enforces itself: memory when `polling`, and disk.
fn over_limit(slot: &Slot, running: &Running, polling: bool) -> Option<Limit> {
    let limits = running.core.limits.unwrap_or_default();
    let over = |used: u64, mib: u64| mib > 0 && used > mib.saturating_mul(MIB);
    if polling && over(slot.resident_bytes, limits.memory_mib) {
        Some(Limit::Memory)
    } else if over(slot.disk_bytes, limits.disk_mib) {
        Some(Limit::Disk)
    } else {
        None
    }
}

fn without_usage(report: &ReportCoresRequest) -> ReportCoresRequest {
    let mut report = ReportCoresRequest { machine: None, ..report.clone() };
    for core in &mut report.cores {
        core.resident_bytes = 0;
        core.cpu_micros = 0;
        core.disk_bytes = 0;
        core.upload_lag_bytes = 0;
    }
    report
}

/// Creates `directory`, private to the core, and hands it to `uid` when given.
fn prepare(directory: &Path, uid: Option<u32>) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    match uid {
        Some(uid) if fs::metadata(directory)?.uid() != uid => chown_tree(directory, uid),
        _ => Ok(()),
    }
}

fn chown_tree(directory: &Path, uid: u32) -> io::Result<()> {
    std::os::unix::fs::lchown(directory, Some(uid), Some(uid))?;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            chown_tree(&entry.path(), uid)?;
        } else {
            std::os::unix::fs::lchown(entry.path(), Some(uid), Some(uid))?;
        }
    }
    Ok(())
}

/// Kills each core an earlier agent recorded in `pids` that still runs.
fn kill_leftovers(pids: &Path) -> io::Result<()> {
    for entry in fs::read_dir(pids)? {
        let path = entry?.path();
        let record = fs::read_to_string(&path).unwrap_or_default();
        let mut fields = record.split_whitespace();
        let pid = fields.next().and_then(|pid| pid.parse::<u32>().ok());
        let started = fields.next().and_then(|started| started.parse::<u64>().ok());
        if let (Some(pid), Some(started)) = (pid, started) {
            let running = || usage::start_time(pid) == Some(started);
            let fd = i32::try_from(pid)
                .ok()
                .and_then(Pid::from_raw)
                .and_then(|pid| pidfd_open(pid, PidfdFlags::empty()).ok());
            if let Some(fd) = fd
                && running()
            {
                tracing::warn!(pid, "killing a core an earlier agent left");
                _ = pidfd_send_signal(&fd, Signal::KILL);
                let deadline = Instant::now() + Duration::from_secs(10);
                while running() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
        fs::remove_file(path)?;
    }
    Ok(())
}
