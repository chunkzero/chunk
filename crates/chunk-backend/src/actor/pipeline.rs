use crate::engine::{Execution, Mode};
use chunk_store::{DocumentKey, Operation, Revision, Snapshot, Write};
use sha2::{Digest, Sha256};

use super::{Actor, Mutation, Pending, State};
use crate::{
    Error, Result,
    commit::Job,
    limits::Limit,
    reads::View,
    service::{Call, Request, Update},
    timing::{Phase, Timer},
};

impl Actor {
    pub(super) fn mutate(&mut self, id: String, call: Call, reply: Request<Update>) {
        if reply.cancellation.is_cancelled() {
            reply.finish(Err(Error::Cancelled));
            return;
        }
        let result = self.operation(id, &call);
        let operation = match result {
            Ok(operation) => operation,
            Err(error) => {
                reply.finish(Err(error));
                return;
            }
        };
        if let Some(active) = self.mutations.get_mut(&operation.id) {
            if active.operation.fingerprint == operation.fingerprint && active.call.deployment == call.deployment {
                active.waiters.push(reply);
            } else {
                reply.finish(Err(Error::OperationMismatch));
            }
            return;
        }
        if let Err(error) = self.admit_mutation(&call) {
            reply.finish(Err(error));
            return;
        }
        let outcome = self.view.base.outcome(&operation).map_err(Error::from);
        match outcome {
            Ok(Some(outcome)) => {
                reply.finish(
                    serde_json::to_string(&outcome.result)
                        .map(|json| Update { revision: outcome.revision, json: json.into() })
                        .map_err(Error::from),
                );
            }
            Err(error) => reply.finish(Err(error)),
            Ok(None) => {
                if self.recovering || self.deploying.is_some() || self.releasing.is_some() {
                    reply.finish(Err(Error::Busy));
                    return;
                }
                let mutation = Mutation::new(operation, call, reply);
                let context = chunk_store::RetryContext {
                    deployment: mutation.call.deployment.as_str().into(),
                    timestamp: self.view.base.timestamp,
                    seed: u64::from_be_bytes(
                        Sha256::digest(mutation.operation.id.as_bytes())[..8].try_into().expect("digest prefix"),
                    ),
                };
                match self.send_commit(Job::Prepare { operation: mutation.operation.clone(), context }) {
                    Ok(()) => {
                        self.mutations.insert(mutation.operation.id.clone(), mutation);
                    }
                    Err(error) => mutation.fail(&error),
                }
            }
        }
    }

    /// Refuses a mutation while one has waited too long to prepare, execute or become durable, while admitted calls
    /// and staged writes would exceed the mutation budget, or while the log lags behind object storage.
    fn admit_mutation(&self, call: &Call) -> Result<()> {
        if self.mutations.values().any(Mutation::overdue) {
            return Err(Limit::CommitQueue.exceeded());
        }
        if self.replication.as_ref().is_some_and(chunk_store::ReplicationProgress::lagging) {
            return Err(Limit::Durability.exceeded());
        }
        let admitted: usize = self.mutations.values().map(|mutation| mutation.call.bytes()).sum();
        if self.pending_memory() + admitted + call.bytes() > self.mutation_budget {
            return Err(Limit::MutationMemory.exceeded());
        }
        Ok(())
    }

    /// The commit thread's queue is full only when commits fall behind.
    fn send_commit(&mut self, job: Job) -> Result<()> {
        self.send(job).map_err(|error| match error {
            Error::Busy => Limit::CommitQueue.exceeded(),
            error => error,
        })
    }

    pub(super) fn prepared(&mut self, id: &str, result: Result<chunk_store::RetryContext>) {
        if self.failure.is_some() {
            return;
        }
        if self.recovering {
            if result.as_ref().is_err_and(|error| !error.is_rejected_commit()) {
                self.fail(&Error::CommitFailed);
            }
            self.recovering = self.outstanding != 0;
            return;
        }
        let Some(mut mutation) = self.mutations.remove(id) else {
            return;
        };
        match result {
            Ok(context) => {
                mutation.context = Some(context);
                mutation.wait(State::Ready);
                self.mutations.insert(id.into(), mutation);
                self.occ.ready(id.into());
            }
            Err(error) => {
                if !error.is_rejected_commit() {
                    self.fail(&Error::CommitFailed);
                }
                mutation.fail(&error);
            }
        }
    }

    fn operation(&self, id: String, call: &Call) -> Result<Operation> {
        crate::service::validate_operation(&id)?;
        self.resolve(call, Mode::Mutation)?;
        // Identity describes the business request; a durable result survives redeployment.
        let request =
            serde_json::to_vec(&("mutation-v2", &call.function, call.arguments.as_str(), call.caller.as_str()))?;
        Ok(Operation { id, fingerprint: Sha256::digest(request).into() })
    }

    /// What `writes` change once committed: merged with the stored fields their deployment doesn't declare, and
    /// transformed by active migrations, from the latest view, which no execution reads. `value_bytes` is the size of
    /// the result they belong to.
    pub(super) fn effective_writes(
        &mut self,
        deployment: &crate::engine::DeploymentId,
        writes: Vec<crate::engine::Write>,
        value_bytes: usize,
    ) -> Result<Vec<Write>> {
        let view = self.view.clone();
        let mut writes = writes
            .into_iter()
            .map(|write| Ok(Write { key: DocumentKey::new(write.key.table, write.key.id)?, value: write.value }))
            .collect::<Result<Vec<_>>>()?;
        if let Some(Some(contract)) = self.versions.get(deployment).cloned() {
            let mut budget = crate::reads::read_budget();
            let staged: usize = if self.work.migrations.is_empty() {
                0
            } else {
                writes.iter().filter_map(|write| write.value.as_ref()).map(|value| value.to_string().len()).sum()
            };
            let mut sync =
                super::migrations::Budget::new(self.mutation_budget, self.pending_memory() + value_bytes + staged);
            for write in &mut writes {
                let table = contract.tables.get(&write.key.table).ok_or(Error::Contract)?;
                if let Some(value) = &mut write.value {
                    if !table.accepts(value) {
                        return Err(Error::Contract);
                    }
                    // Writes replace this deployment's fields, preserving fields owned by newer declarations.
                    if let Some(previous) = view.get(&write.key, &mut budget)? {
                        let object = value.as_object_mut().ok_or(Error::Contract)?;
                        for (name, value) in previous.value.as_object().ok_or(Error::Contract)? {
                            if !table.fields.contains_key(name) {
                                object.insert(name.clone(), value.clone());
                            }
                        }
                    }
                    self.sync(&contract, (&write.key.table, &write.key.id), value, &mut sync)?;
                }
                if let Some(value) = &write.value {
                    for retained in self.versions.values().flatten() {
                        if let Some(table) = retained.tables.get(&write.key.table) {
                            crate::reads::project(table, value)?;
                        }
                    }
                }
            }
        }
        Ok(writes)
    }

    /// Stages a validated execution's [effective writes](Self::effective_writes) at the head of the view and sends
    /// them to the commit thread.
    pub(super) fn stage(&mut self, mutation: &Mutation, execution: Execution) -> Result<()> {
        if self.deploying.is_some() || self.releasing.is_some() {
            return Err(Error::Busy);
        }
        let view = self.view.clone();
        let context = mutation.context.as_ref().ok_or(Error::Invalid("operation not prepared"))?;
        let intents = self.scheduled_intents(&mutation.call, execution.jobs, context.timestamp)?;
        let writes = self.effective_writes(&mutation.call.deployment, execution.writes, execution.value.len())?;
        let written = view.validate(&writes)?;
        let changes = view.changes(&writes)?;
        let old_bytes = changes
            .iter()
            .filter_map(|c| c.before.as_ref())
            .map(|before| serde_json::to_vec(before).map(|bytes| bytes.len()))
            .sum::<serde_json::Result<usize>>()?;
        let bytes = written + execution.value.len() + old_bytes + intent_bytes(&intents);
        if self.pending_memory() + bytes > self.mutation_budget {
            return Err(Limit::MutationMemory.exceeded());
        }
        if mutation.waiters.iter().all(|reply| reply.cancellation.is_cancelled()) {
            return Err(Error::Cancelled);
        }
        // Staging is serialized on this thread, so no commit can move the view before this one is applied.
        let revision = Revision(view.revision.0.checked_add(1).ok_or(Error::Invalid("revision exhausted"))?);
        self.send_commit(Job::Commit {
            expected: view.revision,
            system: self.system,
            operation: mutation.operation.clone(),
            writes: writes.clone(),
            result: execution.value.into(),
            intents,
        })?;
        drop(view);
        std::sync::Arc::make_mut(&mut self.view).apply(revision, &writes);
        let changes: std::sync::Arc<[_]> = changes.into();
        self.occ.staged(changes.clone(), written + old_bytes);
        self.pending.push_back(Pending {
            operation: mutation.operation.id.clone(),
            revision,
            writes,
            changes,
            bytes,
            staged: Timer::start(),
        });
        self.pending_bytes += bytes;
        Ok(())
    }

    /// System commits took the next revisions, so every staged commit moves past them. The
    /// base snapshot then includes every system commit seen, as each commit's expected revision assumes.
    /// Replaces the view's base with `snapshot`, keeping staged writes it does not include.
    pub(super) fn rebase(&mut self, snapshot: Snapshot) {
        let durable = snapshot.revision;
        let mut view = View::new(snapshot);
        for next in self.pending.iter().filter(|next| next.revision > durable) {
            view.apply(next.revision, &next.writes);
        }
        self.view = std::sync::Arc::new(view);
    }

    pub(super) fn system_committed(&mut self, count: u64, revision: Revision, snapshot: Result<Snapshot>) {
        if self.failure.is_some() {
            return;
        }
        let Ok(snapshot) = snapshot else {
            self.fail(&Error::CommitFailed);
            return;
        };
        self.system += count;
        for pending in &mut self.pending {
            pending.revision.0 += count;
        }
        // Only replies that read staged writes wait for durability.
        for (update, _) in &mut self.deferred {
            update.revision.0 += count;
        }
        self.rebase(snapshot);
        if !self.pending.is_empty() {
            // Queries running against staged writes would report their old revisions.
            self.epoch += 1;
        }
        // Apps cannot read system tables, so no query is affected.
        self.watches.changed(revision, std::sync::Arc::from([]), 0);
    }

    pub(super) fn committed(
        &mut self,
        id: &str,
        result: Result<(Update, Snapshot, Option<std::sync::Arc<chunk_store::Jobs>>)>,
    ) {
        if self.failure.is_some() {
            return;
        }
        if self.recovering {
            if result.as_ref().is_err_and(|error| !error.is_rejected_commit()) {
                self.fail(&Error::CommitFailed);
            }
            self.recovering = self.outstanding != 0;
            return;
        }
        let (update, snapshot, jobs) = match result {
            Ok(value) => value,
            Err(error) if error.is_rejected_commit() => {
                // A full job queue or store refuses this mutation itself; the rest of the suffix retries.
                if error.is_capacity()
                    && let Some(mutation) = self.mutations.remove(id)
                {
                    mutation.fail(&error);
                }
                self.reset_pending(&Error::Retry);
                self.recovering = self.outstanding != 0;
                return;
            }
            Err(_) => {
                self.fail(&Error::CommitFailed);
                return;
            }
        };
        let Some(pending) = self.pending.pop_front() else {
            self.fail(&Error::CommitFailed);
            return;
        };
        // A shared durable write acknowledges each of its commits with the same, later snapshot.
        if pending.operation != id || pending.revision != update.revision || snapshot.revision < update.revision {
            self.fail(&Error::CommitFailed);
            return;
        }
        pending.staged.stop(Phase::Durable);
        self.pending_bytes -= pending.bytes;
        self.rebase(snapshot);
        if let Some(jobs) = jobs {
            self.scheduled.snapshot = jobs;
        }
        if let Some(mutation) = self.mutations.remove(id) {
            for reply in mutation.waiters {
                reply.finish(Ok(update.clone()));
            }
        }
        for (query, reply) in std::mem::take(&mut self.deferred) {
            if query.revision <= update.revision {
                reply.finish(Ok(query));
            } else {
                self.deferred.push_back((query, reply));
            }
        }
        self.watches.changed(update.revision, pending.changes, pending.bytes);
    }
}

/// What a staged commit's job intents retain until the commit thread acknowledges it.
fn intent_bytes(intents: &[chunk_store::JobIntent]) -> usize {
    intents
        .iter()
        .map(|intent| {
            super::occ::ITEM_BYTES
                + match intent {
                    chunk_store::JobIntent::Schedule(job) => {
                        job.id.len()
                            + job.deployment.len()
                            + job.function.len()
                            + job.arguments.to_string().len()
                            + job.caller.to_string().len()
                            + job.result.as_ref().map_or(0, |result| result.to_string().len())
                    }
                    chunk_store::JobIntent::Cancel { id, caller }
                    | chunk_store::JobIntent::Retry { id, caller, .. } => id.len() + caller.to_string().len(),
                }
        })
        .sum()
}
