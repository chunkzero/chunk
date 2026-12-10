//! A gateway machine: the gateway alone, joined to core on another machine over the environment's private network.

use super::{Gateway, GatewayConfig};
use chunk_proxy::{GatewayCredential, MachineAddresses, Route};
use std::{io, net::SocketAddr, time::Duration};
use tokio_util::sync::CancellationToken;

/// The core a gateway machine joins.
pub struct RemoteCore {
    /// Core's network endpoint, `http://<address>:<port>`, at a loopback or private address.
    pub endpoint: String,
    /// This gateway's machine credential, derived with the environment's key.
    pub credential: String,
    /// This machine's environment, which the credential must name.
    pub environment: String,
}

impl RemoteCore {
    /// The gateway ID the credential names, once it names this environment. Core authorizes the credential by its MAC.
    pub(crate) fn gateway(&self) -> io::Result<GatewayCredential> {
        let invalid = || io::Error::other("CHUNK_GATEWAY_CREDENTIAL is not a gateway machine credential");
        let (scope, _) = self.credential.rsplit_once('/').ok_or_else(invalid)?;
        let (scope, id) =
            scope.strip_prefix("machine/v1/").and_then(|scope| scope.rsplit_once('/')).ok_or_else(invalid)?;
        let environment = scope.strip_suffix("/gateway").filter(|_| !id.is_empty()).ok_or_else(invalid)?;
        if environment != self.environment {
            return Err(io::Error::other(format!(
                "the gateway credential belongs to environment {environment:?}, not {:?}",
                self.environment
            )));
        }
        Ok(GatewayCredential { id: id.to_owned(), credential: self.credential.clone() })
    }

    /// The route every player takes: to this environment's core, as this gateway.
    fn route(&self) -> io::Result<Route> {
        let address = self.endpoint.strip_prefix("http://").and_then(|address| address.parse::<SocketAddr>().ok());
        if !address.is_some_and(|address| chunk_service::net::private(address.ip())) {
            return Err(io::Error::other("CHUNK_CORE_ENDPOINT must be http://<address>:<port> at a private address"));
        }
        Ok(Route {
            environment: self.environment.clone(),
            core: Some(self.endpoint.clone()),
            gateway: self.gateway()?,
            machines: MachineAddresses::Private,
            limits: None,
        })
    }
}

/// Runs the gateway for `core` until `stop`, then drains it, or until the gateway stops on its own. `on_listening`
/// receives the listener's address once it starts. The gateway follows core's current deployment, and takes logins
/// once core names one.
/// # Errors
/// Reports a credential of another environment, an endpoint that isn't private, a gateway that stopped on its own, and
/// gateway startup and drain errors.
pub(crate) async fn run(
    core: RemoteCore,
    config: GatewayConfig,
    stop: CancellationToken,
    on_listening: impl Fn(SocketAddr),
) -> io::Result<()> {
    let route = core.route()?;
    tracing::info!(gateway = %route.gateway.id, core = %core.endpoint, "joining core");
    let gateway = Gateway::start(config, route).await?;
    on_listening(gateway.address());
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            _ = tick.tick() => if gateway.failed() {
                return gateway.stop().await.and(Err(io::Error::other("gateway stopped")));
            },
        }
    }
    tracing::info!("draining the gateway");
    gateway.drain().await.inspect_err(|error| tracing::error!(%error, "gateway drain failed"))
}
