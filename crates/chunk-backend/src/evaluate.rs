use std::sync::{Arc, Mutex, PoisonError};

use crate::engine::{Cancellation, Execution, Invocation, Log, Mode, transaction::MESSAGE_BYTES};
use chunk_contract::{Deployment, Function, validate_wire_value};
use sha2::{Digest, Sha256};

use crate::{
    Error, Result,
    engine::Engine,
    reads::{Dependencies, Host, View},
    service::Call,
};

/// A resolved query or mutation, ready to run on any engine that has its deployment.
pub(crate) struct Target<'a> {
    pub call: &'a Call,
    pub function: Option<&'a Function>,
    pub contract: Option<Arc<Deployment>>,
    /// Redacts what it logs, since an action may pass it a secret.
    pub secrets: &'a crate::effects::SecretSlot,
}

/// Runs one transaction against `view`, returning what it read even when it fails. A query's logs are written at
/// once; a mutation's stay in its execution until the committer keeps or discards that attempt.
/// `context` fixes the time, seed and operation of a mutation across executions.
pub(crate) fn evaluate(
    engine: &mut Engine,
    target: Target<'_>,
    mode: Mode,
    view: Arc<View>,
    cancellation: &Cancellation,
    context: Option<(i64, u64, String)>,
) -> (Result<Execution>, Dependencies) {
    let Target { call, function, contract, secrets } = target;
    let trace = Arc::new(Mutex::new(Dependencies::default()));
    let operation = context.as_ref().map(|(_, _, operation)| operation.clone());
    let (timestamp, seed) = context.map_or_else(
        || {
            let seed =
                u64::from_be_bytes(Sha256::digest(call.function.as_bytes())[..8].try_into().expect("digest prefix"));
            (view.base.timestamp, seed)
        },
        |(timestamp, seed, _)| (timestamp, seed),
    );
    let host = Host { operation, view, trace: trace.clone(), contract, budget: crate::reads::read_budget() };
    let execution = engine
        .execute(
            &call.deployment,
            Invocation {
                export: function.map_or_else(|| call.function.clone(), |f| f.export.clone()),
                arguments: call.arguments.clone(),
                caller: call.caller.clone(),
                mode,
                timestamp,
                seed,
            },
            Box::new(host),
            cancellation,
            MESSAGE_BYTES,
        )
        .map_err(Error::from)
        .and_then(|mut execution| {
            if mode == Mode::Query {
                log(call, std::mem::take(&mut execution.logs), secrets);
            }
            let mut value = serde_json::from_str(&execution.value)?;
            if let Some(function) = function {
                function.result.normalize_api(&mut value);
            }
            validate_wire_value(&value).map_err(Error::Invalid)?;
            if function.is_some_and(|f| !f.result.accepts(&value)) {
                return Err(Error::Contract);
            }
            execution.value = serde_json::to_string(&value)?;
            Ok(execution)
        });
    let dependencies = std::mem::take(&mut *trace.lock().unwrap_or_else(PoisonError::into_inner));
    (execution, dependencies)
}

/// Writes what one invocation of `call` logged, with `secrets` redacted.
pub(crate) fn log(call: &Call, logs: Vec<Log>, secrets: &crate::effects::SecretSlot) {
    for log in logs {
        console!(
            log.level.as_str(),
            deployment = call.deployment.as_str(),
            function = call.function,
            message = secrets.redact(log.message)
        );
    }
}
