//! The sync protocol's `Core` service, served on control's listeners: app function calls, platform methods and topic
//! subscriptions for gateways, JVMs and the CLI.

mod app;
mod auth;
mod caller;
mod errors;
mod liveness;
mod minecraft;
mod moves;
mod platform;
mod streams;
mod topics;
mod transport;

use chunk_backend::{Backend, Call, Update as Outcome};
use chunk_backend::{DeploymentId, Json};
use chunk_control::Control;
use chunk_proto::sync::v1::{
    CallRequest, CallResponse, Caller, Error, Position, SubscribeRequest, Update, call_response,
    core_server::{Core, CoreServer},
};
use chunk_store::Revision;
use prost::Message;
use std::{net::IpAddr, sync::Arc};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};

/// Every message's size limit.
const MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const OPERATION_BYTES: usize = 256;
/// Methods, topics, deployments, keys, stream IDs and caller fields.
const NAME_BYTES: usize = 512;
const ARGUMENT_BYTES: usize = 1024 * 1024;
/// The send budget a call needs left to run. Results are rarely larger, so one admitted near the limit seldom
/// overdraws it, and calls are refused only once the budget is all but full: this is under 1% of its 128 MiB floor.
const CALL_ROOM: usize = 1024 * 1024;

pub(crate) use auth::Issuer;
pub(crate) use liveness::Liveness;

/// Serves `chunk.sync.v1.Core` beside control, running app functions on `backend`. Gateways present the credentials an
/// [`Issuer`] for `environment` and `environment_token` derives, and `liveness` follows them, releasing each whose lease
/// runs out. The CLI presents control's credential from a loopback peer, management the operator credential, and each
/// JVM its process or machine credential. Remote runners download release archives from
/// `archives` and asset blobs from `assets`, use and upload the AOT caches in `aot`, and launch JVMs with
/// `environment_name`. JVMs on this machine may serve players at `private_address`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn services(
    backend: Backend,
    liveness: Arc<Liveness>,
    archives: Arc<super::Archives>,
    aot: Arc<super::AotCaches>,
    assets: chunk_build::assets::Store,
    environment: String,
    environment_name: Option<String>,
    environment_token: Option<String>,
    private_address: Option<IpAddr>,
) -> chunk_control::server::Services {
    Box::new(move |control, token, stop, operations| {
        backend.serve_moves(Arc::new(moves::ActionMoves(Arc::downgrade(control))));
        drop(tokio::spawn(liveness::lease(liveness.clone(), Arc::downgrade(control), stop.clone())));
        let service = SyncService {
            credentials: Arc::new(auth::Credentials {
                cli: token.to_owned(),
                issuer: Issuer::new(&environment, environment_token.as_deref(), token),
                control: control.clone(),
            }),
            control: control.clone(),
            liveness: liveness.clone(),
            epoch: backend.system().epoch().0,
            app: app::App::new(backend),
            streams: streams::StreamKey::new(),
            fences: streams::Fences::default(),
            watches: Arc::default(),
            runs: Arc::default(),
            archives: platform::ArchiveReads::new(archives, assets.clone()),
            aot: aot.clone(),
            environment_name: environment_name.clone().unwrap_or_default(),
            private_address,
            stop,
            operations,
        };
        let server =
            CoreServer::new(service).max_decoding_message_size(MESSAGE_BYTES).max_encoding_message_size(MESSAGE_BYTES);
        tonic::service::Routes::new(transport::ChargeBodies(server))
    })
}

/// Served only through [`services`]: its [`transport::ChargeBodies`] sends each subscription's updates, which
/// `subscribe` hands over in a response extension.
pub(crate) struct SyncService {
    credentials: Arc<auth::Credentials>,
    control: Arc<Control>,
    /// What each gateway last reported, and their leases.
    liveness: Arc<Liveness>,
    app: app::App,
    streams: streams::StreamKey,
    fences: streams::Fences,
    /// The queries each JVM follows.
    watches: Arc<topics::watches::Streams>,
    runs: Arc<minecraft::Runs>,
    /// The release archives and asset blobs remote runners download.
    archives: platform::ArchiveReads,
    /// The AOT caches remote runners use and upload.
    aot: Arc<super::AotCaches>,
    /// The environment's name remote runners launch JVMs with, or empty.
    environment_name: String,
    /// The store's epoch, fixed while the backend runs.
    epoch: u64,
    /// This machine's address on the environment's private network.
    private_address: Option<IpAddr>,
    /// Ends open streams when control's transport shuts down.
    stop: CancellationToken,
    operations: chunk_control::Operations,
}

impl SyncService {
    /// The deployment and caller an app function runs with, checked against the principal.
    fn scope(
        &self,
        principal: &auth::Principal,
        deployment: &str,
        caller: Option<&Caller>,
    ) -> Result<(DeploymentId, Json), Error> {
        let id = DeploymentId::new(deployment).map_err(|_| errors::invalid("invalid deployment"))?;
        Ok((id, caller::derive(&self.control, &principal.class, deployment, caller)?))
    }

    /// Runs `request`'s app function or platform method, returning its encoded result and the position it committed at
    /// or observed.
    async fn dispatch(
        &self,
        principal: &auth::Principal,
        request: CallRequest,
    ) -> Result<(Option<Position>, Vec<u8>), Error> {
        check_names(&[&request.method, &request.deployment, &request.stream], request.caller.as_ref())?;
        if request.operation_id.len() > OPERATION_BYTES {
            return Err(errors::invalid("the operation ID exceeds 256 bytes"));
        }
        if request.arguments.len() > ARGUMENT_BYTES {
            return Err(errors::invalid("arguments exceed 1 MiB"));
        }
        if matches!(principal.class, auth::Class::Unadopted { .. }) && request.method != "chunk:register" {
            return Err(errors::denied("the JVM must register again first"));
        }
        if let Some(method) = request.method.strip_prefix("chunk:").map(str::to_owned) {
            return platform::call(self, principal, &method, request).await;
        }
        if let Some(method) = request.method.strip_prefix("minecraft:").map(str::to_owned) {
            return minecraft::call(self, principal, &method, request).await;
        }
        let outcome = self.call_app(principal, request).await?;
        Ok((position(self.epoch, outcome.revision), outcome.json.as_bytes().to_vec()))
    }

    async fn call_app(&self, principal: &auth::Principal, request: CallRequest) -> Result<Outcome, Error> {
        if request.method.is_empty() || request.method.contains(':') {
            return Err(errors::invalid("unknown method"));
        }
        if !request.stream.is_empty() {
            self.fences.check(&request.stream, &principal.credential)?;
        }
        let (deployment, caller) = self.scope(principal, &request.deployment, request.caller.as_ref())?;
        let arguments = std::str::from_utf8(&request.arguments).ok().and_then(|text| Json::parse(text).ok());
        let arguments = arguments.ok_or_else(|| errors::invalid("arguments are not JSON"))?;
        let call = Call { deployment, function: request.method, arguments, caller };
        self.app.call(principal, request.operation_id, call).await
    }

    async fn open(&self, principal: auth::Principal, request: &SubscribeRequest) -> Result<topics::Topic, Error> {
        let after = request.after.as_ref().map_or("", |after| after.stream.as_str());
        check_names(&[&request.topic, &request.deployment, after], request.caller.as_ref())?;
        if request.arguments.len() > ARGUMENT_BYTES {
            return Err(errors::invalid("arguments exceed 1 MiB"));
        }
        topics::Topic::open(self, principal, request).await
    }
}

fn check_names(names: &[&str], caller: Option<&Caller>) -> Result<(), Error> {
    let caller = caller.map(|caller| [caller.session.as_str(), caller.player.as_str()]).unwrap_or_default();
    if names.iter().chain(&caller).any(|name| name.len() > NAME_BYTES) {
        return Err(errors::invalid("a name exceeds 512 bytes"));
    }
    Ok(())
}

/// The position of `revision` in `epoch`; revision zero names no commit.
fn position(epoch: u64, revision: Revision) -> Option<Position> {
    (revision.0 != 0).then_some(Position { epoch, revision: revision.0 })
}

#[tonic::async_trait]
impl Core for SyncService {
    /// Runs the call while the send budget has [`CALL_ROOM`] left, or else refuses it with OVERLOADED before anything
    /// ran. Answers with the result, or an error when it exceeds the message limit.
    async fn call(&self, request: Request<CallRequest>) -> Result<Response<CallResponse>, Status> {
        let principal = self.credentials.authenticate(&request)?;
        let budget = self.app.backend().send_budget();
        let outcome = match budget.check(CALL_ROOM) {
            Ok(()) => self.dispatch(&principal, request.into_inner()).await,
            Err(failure) => Err(errors::backend(&failure)),
        };
        let failed = |error| CallResponse { position: None, outcome: Some(call_response::Outcome::Error(error)) };
        let mut response = match outcome {
            Ok((position, result)) => CallResponse { position, outcome: Some(call_response::Outcome::Result(result)) },
            Err(error) => failed(error),
        };
        if response.encoded_len() > MESSAGE_BYTES {
            response = failed(errors::invalid("the result exceeds the 16 MiB message limit"));
        }
        // The call may have committed, so its response is charged until HTTP/2 frees it even beyond the budget, never
        // waiting or failing; an overdrawn budget refuses later calls until it has room again, which bounds these.
        let ledger = transport::Ledger::default();
        ledger.push(budget.overdraw(response.encoded_len() + transport::PREFIX_BYTES));
        let mut response = Response::new(response);
        response.extensions_mut().insert(ledger);
        Ok(response)
    }

    type SubscribeStream = tokio_stream::Empty<Result<Update, Status>>;

    /// Hands the stream to [`transport::ChargeBodies`], which sends its updates before tonic's body ends the response.
    async fn subscribe(&self, request: Request<SubscribeRequest>) -> Result<Response<Self::SubscribeStream>, Status> {
        let principal = self.credentials.authenticate(&request)?;
        let request = request.into_inner();
        let (sender, stream) = streams::channel(self.app.backend().send_budget().streams());
        match self.open(principal, &request).await {
            Ok(topic) => drop(tokio::spawn(topic.run(sender, self.stop.clone()))),
            Err(error) => sender.fail(error),
        }
        let mut response = Response::new(tokio_stream::empty());
        response.extensions_mut().insert(transport::Updates::new(stream));
        Ok(response)
    }
}

#[cfg(test)]
mod tests;
