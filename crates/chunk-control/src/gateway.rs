//! The `gateway/<id>` sync topic: the open claims one gateway holds, keyed by operation ID, with the moves pending
//! from them. Values are `chunk.sync.v1.GatewayClaim` messages.

mod deployment;

pub use deployment::Deployment;

use std::collections::BTreeMap;

use chunk_proto::{control::v1::ClaimRequest, sync::v1 as sync};
use prost::Message;

pub(crate) use crate::held::position;
use crate::{
    Control, Generation, Result,
    held::{self, Holding},
    state::{Claim, Holder, Phase, State, Withdrawal},
};

/// One stream of a gateway's topic.
pub struct Topic {
    view: View,
}

impl Topic {
    /// Opens `gateway`'s topic and returns its first update: the changes after `after` when that position is within
    /// retained history, or else a snapshot. Either way it reflects the current position.
    /// # Errors
    /// Reports unreadable control state.
    pub fn open(control: &Control, gateway: &str, after: Option<Generation>) -> Result<(Self, sync::Update)> {
        let (view, delta) = View::open(control, gateway, after)?;
        Ok((Self { view }, delta.update(encode)))
    }

    /// The update since the previous one, or `None` when control has not committed since. A commit that touched none
    /// of the gateway's claims only advances the position, and one outside retained history sends a new snapshot.
    /// # Errors
    /// Reports unreadable control state.
    pub fn next(&mut self, control: &Control) -> Result<Option<sync::Update>> {
        Ok(self.view.next(control)?.map(|delta| delta.update(encode)))
    }
}

/// A gateway's claims as one stream last sent them.
pub(crate) type View = held::View<Gateway>;

/// The claims a gateway holds.
pub(crate) struct Gateway;

/// An open claim as its gateway sees it.
#[derive(Clone, PartialEq)]
pub(crate) struct Watched {
    pub generation: Generation,
    pub phase: Phase,
    /// The connection its login named, which its moves keep.
    pub connection_id: String,
    /// The destination of the move pending from this arrived claim.
    pub pending_move: Option<ClaimRequest>,
    /// A newer login of its player is taking them over.
    pub displaced: bool,
}

impl Holding for Gateway {
    type Value = Watched;
    /// The destination of each arrived claim's pending move, by source operation.
    type Context = BTreeMap<String, ClaimRequest>;

    fn holder(id: &str) -> Holder {
        Holder::Gateway(id.to_owned())
    }

    fn context(state: &State) -> Result<Self::Context> {
        pending_moves(state)
    }

    fn value(moves: &Self::Context, operation: &str, claim: &Claim) -> Result<Watched> {
        Ok(Watched {
            generation: claim.generation,
            phase: claim.phase,
            connection_id: ClaimRequest::decode(claim.request.as_slice())?.connection_id,
            pending_move: moves.get(operation).cloned(),
            displaced: claim.withdrawal == Some(Withdrawal::Displaced),
        })
    }
}

/// `claim` as the topic's entry carries it.
fn encode(claim: Watched) -> Vec<u8> {
    let value = sync::GatewayClaim {
        generation: position(claim.generation),
        phase: phase(claim.phase).into(),
        connection_id: claim.connection_id,
        displaced: claim.displaced,
        pending_move: claim.pending_move.map(|destination| sync::GatewayMove {
            operation_id: destination.operation_id,
            destination: destination.demand.map(|demand| sync::SessionDemand {
                key: demand.key,
                session_type: demand.session_type,
                machine_profile: demand.machine_profile,
            }),
        }),
    };
    value.encode_to_vec()
}

pub(crate) fn phase(phase: Phase) -> sync::ClaimPhase {
    match phase {
        Phase::Reserved => sync::ClaimPhase::Reserved,
        Phase::Activating => sync::ClaimPhase::Activating,
        Phase::Attached => sync::ClaimPhase::Attached,
        Phase::Arrived => sync::ClaimPhase::Arrived,
        Phase::Withdrawing => sync::ClaimPhase::Withdrawing,
        // Released claims leave the topic.
        Phase::Released => sync::ClaimPhase::Unspecified,
    }
}

/// The destination of each arrived claim's pending move, by source operation.
fn pending_moves(state: &State) -> Result<BTreeMap<String, ClaimRequest>> {
    let mut pending = BTreeMap::new();
    for intent in state.moves.values().filter(|intent| !intent.canceled && intent.failure.is_none()) {
        let destination = ClaimRequest::decode(intent.request.as_slice())?;
        let Some(source) = &destination.source else {
            continue;
        };
        let current = state
            .claims
            .get(&source.operation_id)
            .is_some_and(|claim| claim.phase == Phase::Arrived && claim.identity(&source.operation_id) == *source);
        let open = state
            .claims
            .get(&destination.operation_id)
            .is_none_or(|claim| !matches!(claim.phase, Phase::Withdrawing | Phase::Released));
        if current && open {
            pending.entry(source.operation_id.clone()).or_insert(destination);
        }
    }
    Ok(pending)
}
