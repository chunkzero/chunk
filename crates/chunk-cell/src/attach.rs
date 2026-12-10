//! The agent's calls to management: following the desired cores, and reporting them.

use chunk_management::{Client, v1};
use std::{convert::Infallible, io, net::IpAddr, time::Duration};
use tokio::sync::watch;

const MAX_RETRY: Duration = Duration::from_secs(30);

/// Attaches until the process ends, publishing every desired set to `desired` and attaching again after any error.
pub(crate) async fn follow(
    client: &Client,
    request: &v1::CellServiceAttachRequest,
    desired: &watch::Sender<Option<v1::CellServiceAttachResponse>>,
) -> Infallible {
    let mut retry = Duration::from_secs(1);
    loop {
        match client.attach_cell(request).await {
            Ok(mut stream) => loop {
                match stream.message().await {
                    Ok(Some(message)) => {
                        retry = Duration::from_secs(1);
                        desired.send_if_modified(|current| {
                            let changed = current.as_ref() != Some(&message);
                            *current = Some(message);
                            changed
                        });
                    }
                    Ok(None) => break,
                    Err(error) => {
                        tracing::warn!(%error, "management ended the cell's attach");
                        break;
                    }
                }
            },
            Err(error) => tracing::warn!(%error, "cell attach failed"),
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(MAX_RETRY);
    }
}

/// Reports the latest of `reports` whenever it changes, and every `interval` regardless. Best effort.
pub(crate) async fn report(
    client: &Client,
    instance_id: String,
    mut reports: watch::Receiver<v1::ReportCoresRequest>,
    interval: Duration,
) -> Infallible {
    loop {
        let request =
            v1::ReportCoresRequest { instance_id: instance_id.clone(), ..reports.borrow_and_update().clone() };
        if let Err(error) = client.report_cores(&request).await {
            tracing::debug!(%error, "cores not reported");
        }
        if let Ok(Err(_)) = tokio::time::timeout(interval, reports.changed()).await {
            // The supervisor stopped, and the process with it.
            tokio::time::sleep(interval).await;
        }
    }
}

/// The local address this machine reaches management from.
pub(crate) fn private_address(management_url: &str) -> io::Result<IpAddr> {
    let url = url::Url::parse(management_url).map_err(|_| io::Error::other("invalid CHUNK_MANAGEMENT_URL"))?;
    let target = url.socket_addrs(|| None)?;
    let target = target.first().ok_or_else(|| io::Error::other("CHUNK_MANAGEMENT_URL resolves to no address"))?;
    let socket = std::net::UdpSocket::bind((if target.is_ipv4() { "0.0.0.0" } else { "::" }, 0))?;
    socket.connect(target)?;
    Ok(socket.local_addr()?.ip())
}
