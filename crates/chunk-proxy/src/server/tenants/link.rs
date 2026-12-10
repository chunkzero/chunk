//! A tenant's link to its core: the `gateway/<id>` topic with the withdrawal of claims other processes left open, the
//! `deployment` topic, and `chunk:active` reports, in a task of their own.

use std::{io, sync::Arc};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{Tenant, Tenants, deployment};
use crate::{
    Route,
    server::{
        Retarget, managed,
        platform::{Platform, PlatformTarget},
    },
};

pub(super) struct Link {
    /// The platform at the deployment core names.
    pub current: Retarget,
    readiness: watch::Sender<Readiness>,
    stopped: CancellationToken,
}

#[derive(Clone, Copy, Default)]
struct Readiness {
    /// The claims other processes under this gateway's ID left open, in the first live view, are withdrawing or gone.
    withdrawn: bool,
    /// Core named a deployment.
    deployed: bool,
}

impl Link {
    /// Links `tenant` to `core`, which `route` lists. A link that ends before its tenant closes removes the tenant.
    pub fn start(tenants: &Arc<Tenants>, tenant: &Arc<Tenant>, route: &Route, core: &str) -> io::Result<Arc<Self>> {
        let target = PlatformTarget {
            core: core.to_owned(),
            gateway: route.gateway.clone(),
            deployment: String::new(),
            machines: route.machines.clone(),
        };
        let platform = Platform::new(target)?.reporting(tenants.reports.clone());
        let link = Arc::new(Self {
            current: Retarget::new(platform.clone()),
            readiness: watch::Sender::default(),
            stopped: CancellationToken::new(),
        });
        tracing::info!(environment = %tenant.environment, gateway = %route.gateway.id, core, "linking to core");
        let running = tokio::spawn(run(tenant.clone(), platform, link.clone()));
        let (tenants, tenant, stopped) = (tenants.clone(), tenant.clone(), link.stopped.clone());
        tokio::spawn(async move {
            let ended = running.await;
            stopped.cancel();
            if tenant.is_closed() {
                return;
            }
            let environment = &tenant.environment;
            match ended {
                Ok(Ok(())) => tracing::warn!(%environment, "core ended this gateway's link"),
                Ok(Err(error)) => tracing::warn!(%environment, %error, "link to core failed"),
                Err(error) => tracing::error!(%environment, %error, "link to core panicked"),
            }
            tenants.failed(&tenant);
            tenant.close(false).await;
        });
        Ok(link)
    }

    /// Waits until the link is ready for logins.
    pub async fn ready(&self) -> io::Result<()> {
        let mut readiness = self.readiness.subscribe();
        readiness
            .wait_for(|readiness| readiness.withdrawn && readiness.deployed)
            .await
            .map(drop)
            .map_err(io::Error::other)
    }

    /// Resolves once the link's task ended.
    pub async fn stopped(&self) {
        self.stopped.cancelled().await;
    }
}

async fn run(tenant: Arc<Tenant>, platform: Platform, link: Arc<Link>) -> io::Result<()> {
    let withdrawn = || link.readiness.send_modify(|readiness| readiness.withdrawn = true);
    let deployed = |deployment: String| {
        link.current.deploy(deployment);
        link.readiness.send_modify(|readiness| readiness.deployed = true);
    };
    tokio::select! {
        () = tenant.closed() => Ok(()),
        error = managed::withdraw_inherited(&platform, withdrawn) => Err(error),
        never = tenant.report(&platform) => match never {},
        followed = deployment::follow(&platform, deployed) => followed,
    }
}
