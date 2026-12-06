//! The `seating/<op>` topic: the open seats of one seating, followed through control's commits. Only the CLI's
//! credential may follow it, and it isn't fenced.

use super::super::{
    SyncService,
    auth::{Class, Principal},
    errors,
    streams::Sender,
};
use chunk_control::{Control, Generation, seats::Topic};
use chunk_proto::sync::v1::{Error, SubscribeRequest, Update, error::Code};
use std::sync::Arc;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// The prefix of a seating's topic, which its operation ID follows.
pub(super) const PREFIX: &str = "seating/";

pub(in super::super) struct Seating {
    topic: Topic,
    first: Update,
    control: Arc<Control>,
    positions: watch::Receiver<Generation>,
}

/// Opens the seating topic `request` names under a new stream ID, resuming after its cursor when that names a stream
/// of the same scope in the current epoch.
pub(super) fn open(service: &SyncService, principal: &Principal, request: &SubscribeRequest) -> Result<Seating, Error> {
    if principal.class != Class::Cli {
        return Err(errors::denied("only the operator follows a seating"));
    }
    if !request.arguments.is_empty() || !request.deployment.is_empty() || request.caller.is_some() {
        return Err(errors::invalid("a seating's topic takes no arguments, deployment or caller"));
    }
    let seating = request.topic.strip_prefix(PREFIX).unwrap_or_default();
    let credential = &principal.credential;
    let stream = service.streams.id(request, credential);
    let after = request.after.as_ref().filter(|after| service.streams.verify(&after.stream, request, credential));
    let after = after
        .and_then(|after| after.position)
        .filter(|position| position.epoch == service.epoch)
        .map(|position| Generation { epoch: position.epoch, revision: position.revision });
    let positions = service.control.subscribe();
    let (topic, first) = Topic::open(&service.control, seating, after).map_err(|failure| errors::control(&failure))?;
    Ok(Seating { topic, first: Update { stream, ..first }, control: service.control.clone(), positions })
}

impl Seating {
    /// Sends the first update, then one for each control commit that changes the seating, until the client leaves or
    /// core stops.
    pub async fn run(self, sender: Sender, stop: CancellationToken) {
        let Self { mut topic, first, control, mut positions } = self;
        sender.send(first);
        loop {
            tokio::select! {
                () = stop.cancelled() => return sender.fail(errors::error(Code::Unavailable, "core is stopping")),
                () = sender.closed() => return,
                () = super::changed(&mut positions) => {}
            }
            match topic.next(&control) {
                Ok(Some(update)) => sender.send(update),
                Ok(None) => {}
                Err(failure) => return sender.fail(errors::control(&failure)),
            }
        }
    }
}
