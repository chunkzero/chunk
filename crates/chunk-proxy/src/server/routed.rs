//! A connection through the route its handshake hostname takes: status from its environment's hooks, or a login its
//! environment's core places, within the environment's limits.

use std::{io, sync::Arc};

use tokio::{net::TcpStream, time::Instant};

use super::{
    Shared, connection,
    connection::Opened,
    limits::Metered,
    managed::{self, Joined},
    tenants::{Refusal, Tenant, Tenants},
    transport::{WRITE_TIMEOUT, within},
};

type Stream = Metered<TcpStream>;

pub(super) async fn serve(stream: Stream, shared: &Shared, tenants: &Arc<Tenants>) -> io::Result<()> {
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
    tokio::select! {
        served = serve_tenant(opened, host, tenant, shared, tenants, deadline) => served,
        () = tenant.closed() => Err(io::Error::new(io::ErrorKind::ConnectionAborted, "the environment's link closed")),
    }
}

async fn serve_tenant(
    opened: Opened<Stream>,
    host: String,
    tenant: &Arc<Tenant>,
    shared: &Shared,
    tenants: &Arc<Tenants>,
    deadline: Instant,
) -> io::Result<()> {
    if opened.status() {
        let status = async {
            match tenant.status(tenants, &host).await {
                Ok(Some(status)) => Ok(status),
                Ok(None) => Ok(shared.responses.status.clone()),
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
    let login =
        connection::login(opened, &shared.responses, &shared.authentication, config.compression_threshold, deadline);
    let Some(authenticated) = connection::within(deadline, login).await? else { return Ok(()) };
    drop(authenticating);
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
