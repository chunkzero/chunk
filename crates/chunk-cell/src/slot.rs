//! What the agent knows of one environment's core: its process, its failures and its usage.

use crate::{Timing, cgroup::Cgroups, desired::Desired, process::Process};
use chunk_management::v1::{CellCore, CoreExit, CoreExitReason, CoreReport, CoreState};
use rustix::process::Signal;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct Slot {
    pub(crate) process: Option<Running>,
    /// Exits in a row the agent didn't ask for.
    pub(crate) failures: u32,
    /// When the core may start again after a failure.
    pub(crate) retry_at: Option<Instant>,
    /// A desired core the agent won't start until it changes.
    pub(crate) held: Option<Arc<CellCore>>,
    /// Why the core last failed to start or was held.
    pub(crate) message: String,
    pub(crate) last_exit: Option<CoreExit>,
    pub(crate) resident_bytes: u64,
    pub(crate) cpu_micros: u64,
    pub(crate) upload_lag_bytes: u64,
    pub(crate) disk_bytes: u64,
    /// When the directory was last measured; unset to measure it once more.
    pub(crate) measured: Option<Instant>,
    pub(crate) measuring: bool,
    pub(crate) deleting: bool,
}

pub(crate) struct Running {
    pub(crate) process: Process,
    pub(crate) generation: u64,
    pub(crate) core: Arc<CellCore>,
    pub(crate) started: Instant,
    /// The kernel's memory kills in the core's cgroup before it started.
    pub(crate) oom_kills: u64,
    pub(crate) stop: Option<Stop>,
}

pub(crate) struct Stop {
    since: Instant,
    reason: CoreExitReason,
    killed: bool,
}

impl Running {
    /// Asks the core to stop its JVMs and exit, unless it was already asked to exit.
    pub(crate) fn stop(&mut self, reason: CoreExitReason, now: Instant) {
        self.ask(Signal::TERM, reason, now);
    }

    /// Asks the core to exit but leave its JVMs to the next process on its state directory, unless it was already asked
    /// to exit.
    pub(crate) fn hand_over(&mut self, now: Instant) {
        self.ask(Signal::USR1, CoreExitReason::Stopped, now);
    }

    fn ask(&mut self, signal: Signal, reason: CoreExitReason, now: Instant) {
        if self.stop.is_none() {
            self.process.signal(signal);
            self.stop = Some(Stop { since: now, reason, killed: false });
        }
    }

    pub(crate) fn kill(&mut self, reason: CoreExitReason, now: Instant, cgroups: Option<(&Cgroups, &str)>) {
        self.process.signal(Signal::KILL);
        if let Some((cgroups, environment)) = cgroups {
            cgroups.kill(environment);
        }
        let since = self.stop.as_ref().map_or(now, |stop| stop.since);
        self.stop = Some(Stop { since, reason, killed: true });
    }

    /// Kills a core that hasn't exited `grace` after it was asked to.
    pub(crate) fn escalate(&mut self, now: Instant, grace: Duration, cgroups: Option<(&Cgroups, &str)>) {
        if let Some(stop) = &self.stop
            && !stop.killed
            && now.duration_since(stop.since) >= grace
        {
            tracing::warn!(core = %self.core.environment_id, "killing a core that didn't stop in time");
            self.kill(stop.reason, now, cgroups);
        }
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stop.is_some()
    }

    /// Why the process ended, given whether the kernel killed it for its memory.
    pub(crate) fn exit_reason(&self, oom_killed: bool) -> CoreExitReason {
        match &self.stop {
            Some(Stop { reason: CoreExitReason::Stopped, killed: true, .. }) => CoreExitReason::Killed,
            Some(stop) => stop.reason,
            None if oom_killed => CoreExitReason::Memory,
            None => CoreExitReason::Crashed,
        }
    }
}

impl Slot {
    /// Records a failure, after which the core waits before starting again. Failures stop counting once it ran for
    /// `timing.stable`.
    pub(crate) fn fail(&mut self, now: Instant, timing: &Timing, ran: Duration) {
        if ran >= timing.stable {
            self.failures = 0;
        }
        self.failures = self.failures.saturating_add(1);
        let doublings = (self.failures - 1).min(16);
        self.retry_at = Some(now + timing.backoff.saturating_mul(1 << doublings).min(timing.max_backoff));
    }

    /// Its report, once the agent has a desired set, against `target`.
    pub(crate) fn report(&self, environment: &str, target: Option<&Desired>, now: Instant) -> CoreReport {
        let desired = target.map(|target| target.cores.get(environment).map(|core| &**core));
        let state = match (desired, &self.process) {
            (Some(None), _) => CoreState::Removing,
            (_, Some(running)) if running.stopping() => CoreState::Stopping,
            (_, Some(_)) => CoreState::Running,
            _ if self.held.is_some() => CoreState::Failed,
            (Some(Some(core)), None) if core.running && self.retry_at.is_some_and(|at| now < at) => CoreState::Backoff,
            _ => CoreState::Stopped,
        };
        let running = self.process.is_some();
        CoreReport {
            environment_id: environment.to_owned(),
            state: state.into(),
            last_exit: self.last_exit,
            failures: self.failures,
            resident_bytes: if running { self.resident_bytes } else { 0 },
            cpu_micros: if running { self.cpu_micros } else { 0 },
            disk_bytes: self.disk_bytes,
            upload_lag_bytes: self.upload_lag_bytes,
            message: self.message.clone(),
            slot_port: self.process.as_ref().map_or(0, |running| running.core.slot.unwrap_or_default().port),
        }
    }
}
