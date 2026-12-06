//! The `seating/<op>` sync topic: the open seats of one seating, keyed by claim operation ID. Values are
//! `chunk.sync.v1.Seat` messages.

use chunk_proto::sync::v1 as sync;
use prost::Message;

use crate::{
    Control, Generation, Result,
    gateway::phase,
    held::{self, Holding, position},
    state::{Claim, Holder, Phase, State},
};

/// One stream of a seating's topic.
pub struct Topic {
    view: held::View<Seats>,
}

impl Topic {
    /// Opens `seating`'s topic and returns its first update: the changes after `after` when that position is within
    /// retained history, or else a snapshot. Either way it reflects the current position.
    /// # Errors
    /// Reports unreadable control state.
    pub fn open(control: &Control, seating: &str, after: Option<Generation>) -> Result<(Self, sync::Update)> {
        let (view, delta) = held::View::open(control, seating, after)?;
        Ok((Self { view }, delta.update(|seat: sync::Seat| seat.encode_to_vec())))
    }

    /// The update since the previous one, or `None` when control has not committed since.
    /// # Errors
    /// Reports unreadable control state.
    pub fn next(&mut self, control: &Control) -> Result<Option<sync::Update>> {
        Ok(self.view.next(control)?.map(|delta| delta.update(|seat| seat.encode_to_vec())))
    }
}

/// The seats a seating holds.
pub(crate) struct Seats;

impl Holding for Seats {
    type Value = sync::Seat;
    type Context = ();

    fn holder(id: &str) -> Holder {
        Holder::Seating(id.to_owned())
    }

    fn context(_: &State) -> Result<()> {
        Ok(())
    }

    fn value((): &(), _: &str, claim: &Claim) -> Result<sync::Seat> {
        Ok(sync::Seat {
            player_id: claim.player.clone(),
            generation: position(claim.generation),
            phase: phase(claim.phase).into(),
            expires_at_ms: claim.expires_at_ms().unwrap_or_default(),
            prepared: claim.assignment.is_some() && claim.phase == Phase::Reserved,
        })
    }
}
