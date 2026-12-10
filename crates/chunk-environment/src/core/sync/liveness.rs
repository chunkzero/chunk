//! What each gateway last said about its connections through `chunk:active`, by gateway ID, so core never counts a
//! gateway it can't hear from as idle, and the lease that releases a gateway core no longer hears from.
//!
//! A gateway whose stream ended may still hold players: its follower reconnects without closing their sockets. So it
//! counts as active until a new stream of the same gateway reports, or until its lease runs out: once it has had no live
//! stream for the lease, core releases it, withdrawing its claims and no longer counting it. A gateway holding claims
//! that core hasn't seen a stream of since it started has its lease start then. A gateway that reports it's leaving is
//! released at once. A released gateway that follows its topic again counts anew.

use chunk_control::Control;
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// A live stream whose latest report is older than this counts as active. Gateways report every second.
const STALE: Duration = Duration::from_secs(3);

/// How long core keeps a gateway without a live stream before releasing it.
const LEASE: Duration = Duration::from_secs(30);

type Gateways = Arc<Mutex<HashMap<String, Gateway>>>;

#[derive(Default)]
struct Gateway {
    /// Its live `gateway/<id>` streams.
    streams: usize,
    /// The latest report's connections and time, since the gateway's latest stream opened.
    heard: Option<(u32, Instant)>,
    /// Since when it has had no live stream, if core has seen it.
    unheard_since: Option<Instant>,
    /// Core released the gateway, until it opens a new stream.
    released: bool,
}

pub(crate) struct Liveness {
    gateways: Gateways,
    lease: Duration,
}

impl Default for Liveness {
    fn default() -> Self {
        Self::new(LEASE)
    }
}

impl Liveness {
    /// Releases gateways once they have had no live stream for `lease`.
    pub fn new(lease: Duration) -> Self {
        Self { gateways: Gateways::default(), lease }
    }

    /// Counts a new stream of gateway `id` as live until the returned guard drops. The gateway counts as active until
    /// that stream reports.
    pub(super) fn open(&self, id: &str) -> Live {
        let mut gateways = lock(&self.gateways);
        let gateway = gateways.entry(id.to_owned()).or_default();
        gateway.streams += 1;
        (gateway.heard, gateway.unheard_since, gateway.released) = (None, None, false);
        Live { gateways: self.gateways.clone(), id: id.to_owned() }
    }

    /// Records that gateway `id`, reporting on its current stream, holds `connections`.
    pub(super) fn heard(&self, id: &str, connections: u32) {
        if let Some(gateway) = lock(&self.gateways).get_mut(id).filter(|gateway| gateway.streams > 0) {
            gateway.heard = Some((connections, Instant::now()));
        }
    }

    /// Stops counting gateway `id`, which is leaving, until it opens another stream.
    pub(super) fn leave(&self, id: &str) {
        lock(&self.gateways).entry(id.to_owned()).or_default().released = true;
    }

    /// Releases the gateways whose lease ran out, and returns those of `holding`, the gateways holding open claims,
    /// that are released and have no live stream: control withdraws their claims. A gateway of `holding` core hasn't
    /// seen starts its lease now.
    fn lapsed(&self, holding: &BTreeSet<String>) -> Vec<String> {
        let mut gateways = lock(&self.gateways);
        let now = Instant::now();
        for id in holding {
            gateways.entry(id.clone()).or_insert_with(|| Gateway { unheard_since: Some(now), ..Gateway::default() });
        }
        let mut lapsed = Vec::new();
        gateways.retain(|id, gateway| {
            if gateway.streams > 0 {
                return true;
            }
            gateway.released |= gateway.unheard_since.is_some_and(|since| now.duration_since(since) >= self.lease);
            if gateway.released && holding.contains(id) {
                lapsed.push(id.clone());
            }
            !gateway.released || holding.contains(id)
        });
        lapsed
    }

    /// The connections unreleased gateways last reported on their live streams.
    pub(crate) fn connections(&self) -> u64 {
        let gateways = lock(&self.gateways);
        let heard = gateways.values().filter(|gateway| !gateway.released).filter_map(|gateway| gateway.heard);
        heard.map(|(connections, _)| u64::from(connections)).sum()
    }

    /// Whether a gateway may hold connections: its latest report counts some or is stale, or none came since its latest
    /// stream opened, including when no stream is live.
    pub(crate) fn active(&self) -> bool {
        let gateways = lock(&self.gateways);
        let mut unreleased = gateways.values().filter(|gateway| !gateway.released);
        unreleased.any(|gateway| gateway.heard.is_none_or(|(connections, at)| connections > 0 || at.elapsed() > STALE))
    }
}

/// Releases the gateways of `liveness` whose lease ran out, withdrawing their claims through `control`, until `stop`.
pub(super) async fn lease(liveness: Arc<Liveness>, control: Weak<Control>, stop: CancellationToken) {
    let every = (liveness.lease / 10).min(Duration::from_secs(1));
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(every) => {}
        }
        let Some(control) = control.upgrade() else { return };
        let holding = match control.held_gateways() {
            Ok(holding) => holding,
            Err(error) => {
                tracing::debug!(%error, "gateway leases unchecked");
                continue;
            }
        };
        for gateway in liveness.lapsed(&holding) {
            match control.release_gateway(&gateway) {
                Ok(claims) => tracing::info!(gateway, claims, "released a gateway core no longer hears from"),
                Err(error) => tracing::warn!(%error, gateway, "gateway release failed; retrying"),
            }
        }
    }
}

/// A live stream, which stops counting once this drops. With no other live stream, its gateway is then unheard and its
/// lease starts.
pub(super) struct Live {
    gateways: Gateways,
    id: String,
}

impl Drop for Live {
    fn drop(&mut self) {
        let mut gateways = lock(&self.gateways);
        let Some(gateway) = gateways.get_mut(&self.id) else { return };
        gateway.streams = gateway.streams.saturating_sub(1);
        if gateway.streams == 0 {
            (gateway.heard, gateway.unheard_since) = (None, Some(Instant::now()));
        }
    }
}

fn lock(gateways: &Gateways) -> MutexGuard<'_, HashMap<String, Gateway>> {
    gateways.lock().unwrap_or_else(PoisonError::into_inner)
}
