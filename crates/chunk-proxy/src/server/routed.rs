//! A connection through the route its handshake hostname takes: status from its environment's hooks, or what it
//! showed before it slept, or a login its environment's core places, within the environment's limits.

use std::{io, sync::Arc, time::Duration};

use tokio::{net::TcpStream, time::Instant};

use super::{
    Permit, Shared, connection,
    connection::Opened,
    limits::Metered,
    managed::{self, Joined},
    sleeping,
    tenants::{Refusal, Tenant},
    transport::{WRITE_TIMEOUT, within},
};
use crate::Route;

type Stream = Metered<TcpStream>;

/// What a status answer keeps of its connection's deadline for itself once it stops waiting for core.
const STATUS_MARGIN: Duration = Duration::from_secs(1);

pub(super) async fn serve(stream: Stream, shared: &Shared, permit: Permit) -> io::Result<()> {
    let tenants = &shared.tenants;
    let deadline = Instant::now() + shared.config.connection_timeout;
    let mut opened = connection::within(deadline, connection::open(stream)).await?;
    let host = opened.host().to_owned();
    let Some(route) = tenants.resolve(&host) else {
        return refuse(opened, "Unknown server address.").await;
    };
    let entered = match tenants.enter(&route) {
        Ok(entered) => entered,
        Err(refusal) => return refuse(opened, refusal.reason()).await,
    };
    let tenant = &entered.tenant;
    // Core hears of each connection the tenant counts, so its link starts with the first.
    if let Err(error) = tenant.start(tenants) {
        tracing::debug!(%error, environment = %tenant.environment, "environment unavailable");
        return refuse(opened, Refusal::Unavailable.reason()).await;
    }
    tenant.meter(opened.transport.stream_mut());
    let connection = Connection { host, route, deadline, permit };
    tokio::select! {
        served = serve_tenant(opened, connection, tenant, shared) => served,
        () = tenant.closed() => Err(io::Error::new(io::ErrorKind::ConnectionAborted, "the environment's link closed")),
    }
}

/// What a connection's handshake resolved to.
struct Connection {
    host: String,
    route: Route,
    deadline: Instant,
    permit: Permit,
}

async fn serve_tenant(
    opened: Opened<Stream>,
    connection: Connection,
    tenant: &Arc<Tenant>,
    shared: &Shared,
) -> io::Result<()> {
    let tenants = &shared.tenants;
    let Connection { host, route, deadline, permit } = connection;
    if opened.status() {
        let status = async {
            let waiting = deadline.checked_sub(STATUS_MARGIN).unwrap_or(deadline);
            match tenant.status(tenants, &host, route.sleeping.wake_on_ping, waiting).await {
                Ok(Some(status)) => Ok(status),
                Ok(None) => sleeping::status(&route.sleeping),
                Err(error) => {
                    tracing::debug!(%error, environment = %tenant.environment, "environment unavailable for status");
                    super::status_packet("Server temporarily unavailable", 0, 0)
                }
            }
        };
        return Box::pin(connection::within(deadline, connection::status(opened.transport, status))).await;
    }
    if !shared.drain.ready() {
        return refuse(opened, "This server is restarting. Reconnect in a moment.").await;
    }
    let Some(authenticating) = tenant.admit_login() else {
        return refuse(opened, "Too many players are joining. Try again shortly.").await;
    };
    let port = opened.handshake.server_port;
    let config = &shared.config;
    let login = connection::login(
        opened,
        &shared.unsupported_version,
        &shared.authentication,
        config.compression_threshold,
        deadline,
    );
    let Some(authenticated) = connection::within(deadline, login).await? else { return Ok(()) };
    drop((authenticating, permit));
    let joined = Joined { host, port, handoff: shared.drain.register() };
    let current = managed::current(tenant, tenants);
    Box::pin(managed::serve(authenticated, current, joined, config.configuration_timeout)).await
}

/// Refuses a login with `reason`, and closes a status request unanswered.
async fn refuse(mut opened: Opened<Stream>, reason: &str) -> io::Result<()> {
    if opened.status() {
        return Ok(());
    }
    within(WRITE_TIMEOUT, connection::refuse(&mut opened.transport, reason)).await
}
