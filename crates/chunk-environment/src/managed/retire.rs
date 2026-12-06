//! Retiring what the environment no longer serves, derived each time from the backend's and control's durable state so
//! that a restart at any point converges. Control starts a replaced deployment's drain at its activation.

use super::{Managed, lock};
use chunk_control::{Control, DrainPolicy};
use chunk_management::v1;
use std::{
    collections::BTreeSet,
    convert::Infallible,
    sync::{Arc, Mutex, PoisonError, atomic::Ordering},
    time::Duration,
};
use tokio::task::JoinSet;

/// The backend retirements in flight, each its own task so that waiting for a deployment's running work never delays
/// the tick, and so at most one runs per deployment. Dropping it aborts them.
#[derive(Default)]
pub(super) struct Retirements {
    tasks: Mutex<JoinSet<()>>,
    running: Arc<Mutex<BTreeSet<String>>>,
}

/// Removes its deployment from the running set once its task ends, however it ends.
struct Running {
    running: Arc<Mutex<BTreeSet<String>>>,
    deployment: String,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.running.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.deployment);
    }
}

impl Retirements {
    /// Retires `id` in `backend` in the background, unless that is already under way.
    fn start(&self, backend: chunk_backend::Backend, id: chunk_backend::DeploymentId) {
        let deployment = id.as_str().to_owned();
        if !self.running.lock().unwrap_or_else(PoisonError::into_inner).insert(deployment.clone()) {
            return;
        }
        let running = Running { running: self.running.clone(), deployment };
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            let _running = running;
            if let Err(error) = backend.retire(id.clone()).await {
                tracing::warn!(%error, deployment = id.as_str(), "backend version not retired");
            }
        });
    }
}

/// How replaced deployments drain, from `desired`'s settings; unset, they stop at once.
pub(super) fn drain_policy(desired: &v1::AttachResponse) -> DrainPolicy {
    let settings = desired.drain.unwrap_or_default();
    let seconds = |seconds: u32| Some(Duration::from_secs(seconds.into()));
    DrainPolicy { max_age: seconds(settings.max_age_seconds), deadline: seconds(settings.deadline_seconds) }
}

impl Managed<'_> {
    /// Applies `desired`'s drain settings to every draining deployment, so shortened limits take effect at once.
    pub(super) fn apply_drain_policy(&self, desired: &v1::AttachResponse) {
        let Ok(control) = self.core.control() else { return };
        if let Err(error) = control.set_drain_policy(drain_policy(desired)) {
            tracing::warn!(%error, "drain settings not applied");
        }
    }
}

impl Managed<'_> {
    /// Retires deployments and removes release directories nothing uses any more, every second.
    pub(super) async fn reclaim(&self) -> Infallible {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            self.retire().await;
            self.remove_unused_releases().await;
            self.remove_unused_assets().await;
        }
    }

    /// Retires every deployment the backend holds that is neither control's current one nor kept for management and
    /// that is due or was asked to stop, then releases the backend version of each whose JVMs have all exited, fencing
    /// those asked to stop wherever their jobs and subscriptions stand. A deployment loading while the backend holds as many as it can retires the oldest one to make room.
    pub(super) async fn retire(&self) {
        let (Ok(control), Some(backend)) = (self.core.control(), self.core.backend()) else { return };
        let resident = match backend.deployments().await {
            Ok(resident) => resident,
            Err(error) => return tracing::warn!(%error, "resident deployments unknown"),
        };
        let stopped = self.retire_resident(&control, &resident);
        for (id, asked) in &stopped {
            if *asked {
                self.retirements.start(backend.clone(), id.clone());
                continue;
            }
            match backend.release(id.clone()).await {
                Ok(_) | Err(chunk_backend::Error::Busy) => {}
                Err(error) => tracing::warn!(%error, deployment = id.as_str(), "backend version not released"),
            }
        }
        self.make_room(&control, &backend).await;
    }

    /// Retires the resident deployments that are due or asked to stop, and returns those whose JVMs have all exited,
    /// each with whether it was asked to stop. Checked and retired without an await in between, so management cannot
    /// ask for one meanwhile.
    fn retire_resident(
        &self,
        control: &Control,
        resident: &[chunk_backend::DeploymentId],
    ) -> Vec<(chunk_backend::DeploymentId, bool)> {
        let deployments = lock(&self.deployments);
        let names: BTreeSet<_> = resident.iter().map(|id| id.as_str().to_owned()).collect();
        let current = match control.current_release() {
            // Until a deployment is first made current, the resident ones keep their contracts: in a fork, the restored
            // ones hold the schema the release it deploys first may need, after a restart too.
            Ok(None) => return Vec::new(),
            Ok(Some(current)) => current,
            Err(error) => {
                tracing::warn!(%error, "current release unknown");
                return Vec::new();
            }
        };
        let stopping = control.stopping().unwrap_or_default();
        if stopping.iter().any(|name| !names.contains(name))
            && let Err(error) = control.forget_stopping(&names)
        {
            tracing::warn!(%error, "stopped deployments not forgotten");
        }
        let due = control.due_releases().unwrap_or_default();
        let mut stopped = Vec::new();
        for id in resident {
            let name = id.as_str();
            if deployments.kept(name) || current == name {
                continue;
            }
            let asked = stopping.contains(name);
            let outcome = if asked || due.iter().any(|due| due == name) {
                control.retire_release(name)
            } else {
                control.release_stopped(name)
            };
            match outcome {
                Ok(true) => stopped.push((id.clone(), asked)),
                Ok(false) => {}
                Err(error) => tracing::warn!(%error, deployment = name, "release not yet retired"),
            }
        }
        stopped
    }

    /// While a deployment loads and the backend, read again after this tick's releases, still holds as many as it can,
    /// retires the oldest resident deployment that management no longer asks for, durably asking it to stop, and fences it
    /// in the backend once its JVMs have exited, wherever its jobs and subscriptions stand.
    async fn make_room(&self, control: &Control, backend: &chunk_backend::Backend) {
        let resident = match backend.deployments().await {
            Ok(resident) => resident,
            Err(error) => return tracing::warn!(%error, "resident deployments unknown"),
        };
        if resident.len() < chunk_backend::MAX_DEPLOYMENTS {
            return;
        }
        let oldest = {
            let deployments = lock(&self.deployments);
            let Some(loading) = deployments.loading.as_deref() else { return };
            if resident.iter().any(|id| id.as_str() == loading) {
                return;
            }
            let current = control.current_release().ok().flatten();
            let candidate =
                resident.iter().find(|id| !deployments.kept(id.as_str()) && current.as_deref() != Some(id.as_str()));
            let Some(candidate) = candidate else { return };
            match control.stop_release(candidate.as_str()) {
                Ok(true) => candidate.clone(),
                Ok(false) => return,
                Err(error) => return tracing::warn!(%error, "no deployment retired to make room"),
            }
        };
        tracing::debug!(deployment = oldest.as_str(), "oldest deployment retiring to make room");
        self.retirements.start(backend.clone(), oldest);
    }

    /// Removes the unpacked releases and their archives that neither control, whose JVMs run from them, nor a load
    /// claims.
    async fn remove_unused_releases(&self) {
        let Ok(control) = self.core.control() else { return };
        let used = match control.release_ids() {
            Ok(used) => used,
            Err(error) => return tracing::warn!(%error, "releases in use unknown"),
        };
        // Set aside without an await in between, so no loaded release activates and drops its claim meanwhile.
        let unused = super::release::set_aside(&self.releases, used);
        if let Err(error) = super::release::remove(unused).await {
            tracing::warn!(%error, "unused releases not removed");
        }
    }

    /// Removes the asset revisions and blobs that neither a deployment resident in the backend, whose JVMs read them,
    /// nor the one loading pins, unless the last removal that fully succeeded kept the same set and no load has
    /// finished since. Skipped while a load fills the store, and loads wait meanwhile, so none reuses a blob being
    /// removed.
    pub(super) async fn remove_unused_assets(&self) {
        let (Ok(control), Some(backend)) = (self.core.control(), self.core.backend()) else { return };
        let Ok(mut last_kept) = self.asset_loads.try_write() else { return };
        // Read before control, so a load that finishes meanwhile has made its deployment control's by then.
        let mut kept: BTreeSet<String> = lock(&self.deployments).loading_assets.iter().cloned().collect();
        let resident = match backend.deployments().await {
            Ok(resident) => resident,
            Err(error) => return tracing::warn!(%error, "resident deployments unknown"),
        };
        for id in &resident {
            match control.release(id.as_str()) {
                Ok(release) => kept.extend(release.map(|release| release.assets.revision_id.clone())),
                Err(error) => return tracing::warn!(%error, "asset revisions in use unknown"),
            }
        }
        kept.remove("");
        // No load runs while the write lock is held, so the count stays the same until the removal ends.
        let finished = self.asset_loads_finished.load(Ordering::Relaxed);
        if matches!(&*last_kept, Some((count, last)) if *count == finished && *last == kept) {
            return;
        }
        match super::assets::prune(&self.assets, kept.clone()).await {
            Ok(None) => {}
            Ok(Some(0)) => *last_kept = Some((finished, kept)),
            Ok(Some(removed)) => {
                tracing::info!(removed, kept = kept.len(), "unused asset revisions removed");
                *last_kept = Some((finished, kept));
            }
            Err(error) => tracing::warn!(%error, "unused asset revisions not removed"),
        }
    }
}
