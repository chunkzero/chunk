//! Seatings: claims control holds itself, for players whose clients connect to their host with a ticket rather than
//! through a gateway.
//!
//! A seating reserves a seat for every player in one session in one commit, or reserves none. Each seat is then an
//! ordinary claim, under `<seating>/<index>`, with its own generation: its host prepares its delivery and reports the
//! player attached, arrived and closed, and control fences those reports by generation as it does a gateway's. A seat
//! has no activation: it ends unless its player arrived by its deadline, and otherwise when its player leaves, its host
//! stops, or it is unseated. A seated player can't move, since no gateway holds them to carry a move out.

mod topic;

pub use topic::Topic;

use std::collections::{BTreeMap, BTreeSet};

use chunk_proto::control::v1::{Assignment, ClaimRequest, Identity, SessionDemand};
use prost::Message;

use crate::{
    Control, Error, Result,
    placement::{assignment, insert_claim, owner, select_room, validate},
    state::{Claim, Phase, State},
};

/// The most players one seating seats, as many as a session admits.
pub const MAX_SEATS: usize = 128;

/// Players control seats together in one session.
#[derive(Clone, Debug, PartialEq)]
pub struct SeatRequest {
    /// Names the seating, in at most 120 bytes. The seat of the player at index `i` of `players` is the claim
    /// `<operation_id>/<i>`.
    pub operation_id: String,
    /// The deployment whose code chose the seating, which control seats it in only while it is the current one; empty
    /// for the current one.
    pub deployment: String,
    pub demand: SessionDemand,
    /// 1 to [`MAX_SEATS`] players, each at most once.
    pub players: Vec<Identity>,
}

/// What a seated player's client presents to its host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    /// The seat's claim, as the host's delivery names it.
    pub operation_id: String,
    pub endpoint: String,
    /// The 32 bytes the host minted to admit the player.
    pub capability: Vec<u8>,
    /// When control releases the seat unless its player arrived, in Unix milliseconds.
    pub expires_at_ms: u64,
}

/// Where a seating's players join.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seating {
    pub session: String,
    /// The ticket of each open seat, by player ID.
    pub tickets: BTreeMap<String, Ticket>,
}

impl Control {
    /// Seats `request`'s players together in one session, waits until their host prepared every seat, and returns the
    /// open seats' tickets. A retry returns the tickets of the seats still open.
    /// # Errors
    /// Rejects an invalid request, and one whose seats were first reserved with other arguments with
    /// [`crate::OPERATION_CHANGED`]. Refuses, reserving nothing, a deployment that is no longer current with
    /// [`crate::ROUTE_AGAIN`], a player who already holds a claim with [`crate::ALREADY_OWNED`], and a destination
    /// without room for every player as over capacity. Withdraws the seats its host had yet to prepare and rejects
    /// with [`crate::DESTINATION_RETIRED`] when their session retired first; a retry of a seating that was prepared
    /// returns its open seats whatever became of the session since. Reports `Busy` until recovery has fenced
    /// surviving JVMs.
    pub async fn seat(&self, request: &SeatRequest) -> Result<Seating> {
        let seats = requests(request)?;
        let operation = self.operation(&request.operation_id)?;
        let _guard = operation.lock().await;
        let draining = || self.draining.load(std::sync::atomic::Ordering::Acquire);
        if draining() {
            return Err(Error::Invalid("control draining"));
        }
        self.admit()?;
        let unavailable = self.unavailable()?;
        self.update(|state| {
            if draining() {
                return Err(Error::Invalid("control draining"));
            }
            reserve(state, &seats, &unavailable)
        })?;
        self.wake_capacity();
        if let Err(error) = self.prepare(&seats).await {
            // A retirement's report reaches the JVM's link within its commit, so taking the writer once waits for that
            // commit to publish.
            drop(self.authority.writer()?);
            let state = self.state()?;
            let lost: Vec<_> = seats
                .iter()
                .filter(|seat| state.claims.get(&seat.operation_id).is_some_and(|claim| lost(&state, claim)))
                .collect();
            if lost.is_empty() {
                return Err(error);
            }
            for seat in lost {
                self.cancel(seat.clone()).await?;
            }
            return Err(Error::Invalid(crate::DESTINATION_RETIRED));
        }
        self.seating(&seats)
    }

    /// Withdraws seat `operation`: its host disconnects the player, if connected, and control releases the seat.
    /// Returns whether control held a seat under `operation`.
    /// # Errors
    /// Reports a host that did not confirm the withdrawal, which reconciliation finishes.
    pub async fn unseat(&self, operation: &str) -> Result<bool> {
        let state = self.state()?;
        let Some(claim) = state.claims.get(operation).filter(|claim| claim.seating.is_some()) else {
            return Ok(false);
        };
        if claim.request.is_empty() {
            return Err(Error::Invalid("claim operation lost in a restore"));
        }
        self.cancel(ClaimRequest::decode(claim.request.as_slice())?).await?;
        Ok(true)
    }

    /// Waits until the host prepared each open seat of `seats` it has yet to, and records their assignments together.
    /// A seat whose delivery closed or whose claim was released first gets none.
    async fn prepare(&self, seats: &[ClaimRequest]) -> Result<()> {
        let state = self.state()?;
        retired(&state, seats)?;
        let waiting: Vec<_> = seats
            .iter()
            .filter_map(|seat| Some((seat, state.claims.get(&seat.operation_id)?)))
            .filter(|(_, claim)| claim.phase == Phase::Reserved && claim.assignment.is_none())
            .collect();
        let Some((_, first)) = waiting.first() else {
            return self.update(|state| settle(state, seats));
        };
        let host = state.sessions.get(&first.session).ok_or(Error::Invalid("missing session"))?.host.clone();
        let deployment = state.host_release(&host)?.deployment.clone();
        let runtime = self.runtime(&host).await?;
        let config = self.jvm_configuration(&deployment, &runtime)?;
        self.session_ready(&host, &runtime, &first.session).await?;
        let mut prepared = Vec::new();
        for (seat, claim) in waiting {
            if let Some(preparation) = self.seat_prepared(&runtime, &seat.operation_id, claim.generation).await? {
                prepared.push((seat, assignment(&deployment, &runtime, &config, claim, seat, preparation)));
            }
        }
        let assigned_at_ms = crate::now_ms();
        self.update(|state| {
            // A host released while preparing never gets a new prepared claim, which only its release would end.
            if state.released(&host) {
                return Err(Error::Stopped);
            }
            settle(state, seats)?;
            for (seat, assignment) in &prepared {
                let claim = state.claims.get_mut(&seat.operation_id).ok_or(Error::Invalid("unknown claim"))?;
                if claim.phase == Phase::Reserved && claim.assignment.is_none() {
                    claim.assignment = Some(assignment.encode_to_vec());
                    claim.assigned_at_ms = Some(assigned_at_ms);
                }
            }
            Ok(())
        })
    }

    /// The session and the open seats' tickets of the seating `seats` make up.
    fn seating(&self, seats: &[ClaimRequest]) -> Result<Seating> {
        let state = self.state()?;
        let mut seating = Seating { session: String::new(), tickets: BTreeMap::new() };
        for seat in seats {
            let Some(claim) = state.claims.get(&seat.operation_id) else { continue };
            seating.session.clone_from(&claim.session);
            let Some(bytes) = claim.assignment.as_ref().filter(|_| claim.phase < Phase::Withdrawing) else { continue };
            let preparation = Assignment::decode(bytes.as_slice())?.preparation.ok_or(Error::Invalid("unprepared"))?;
            let ticket = Ticket {
                operation_id: seat.operation_id.clone(),
                endpoint: preparation.endpoint,
                capability: preparation.capability,
                expires_at_ms: claim.deadline_ms(),
            };
            seating.tickets.insert(claim.player.clone(), ticket);
        }
        Ok(seating)
    }
}

/// The claim request of each seat `request` asks for, in its players' order.
fn requests(request: &SeatRequest) -> Result<Vec<ClaimRequest>> {
    let players: BTreeSet<_> = request.players.iter().map(|player| &player.player_id).collect();
    if request.operation_id.is_empty()
        || request.operation_id.len() > 120
        || request.players.is_empty()
        || request.players.len() > MAX_SEATS
        || players.len() != request.players.len()
    {
        return Err(Error::Invalid("invalid seating"));
    }
    let seats = u32::try_from(request.players.len()).map_err(|_| Error::Invalid("invalid seating"))?;
    let requests = request.players.iter().enumerate().map(|(index, player)| {
        let seat = ClaimRequest {
            operation_id: format!("{}/{index}", request.operation_id),
            identity: Some(player.clone()),
            demand: Some(request.demand.clone()),
            deployment: request.deployment.clone(),
            seating: request.operation_id.clone(),
            seats,
            ..ClaimRequest::default()
        };
        validate(&seat)?;
        Ok(seat)
    });
    requests.collect()
}

/// Reserves every seat of `seats` in one session of the current release, unless they were reserved before: then they
/// must match, and those retention has since forgotten stay ended.
fn reserve(state: &mut State, seats: &[ClaimRequest], unavailable: &BTreeSet<String>) -> Result<()> {
    let mut reserved = false;
    for seat in seats {
        if let Some(claim) = state.claims.get(&seat.operation_id) {
            claim.matches(seat)?;
            reserved = true;
        } else if state.moves.contains_key(&seat.operation_id) {
            return Err(Error::Invalid(crate::OPERATION_CHANGED));
        }
    }
    if reserved {
        return Ok(());
    }
    let first = seats.first().ok_or(Error::Invalid("invalid seating"))?;
    let (name, release) = state.placing(first, "")?;
    let owners = seats.iter().map(|seat| owner(state, seat)).collect::<Result<Vec<_>>>()?;
    let demand = first.demand.as_ref().ok_or(Error::Invalid("missing demand"))?;
    let session = select_room(state, &name, &release, demand, unavailable, seats.len())?;
    for (seat, owner) in seats.iter().zip(owners) {
        insert_claim(state, seat, owner, session.clone(), None)?;
    }
    Ok(())
}

/// Rejects with [`crate::DESTINATION_RETIRED`] when a seat of `seats` was never prepared and its session retired, and
/// otherwise marks the seats settled.
fn settle(state: &mut State, seats: &[ClaimRequest]) -> Result<()> {
    retired(state, seats)?;
    for seat in seats {
        if let Some(claim) = state.claims.get_mut(&seat.operation_id) {
            claim.settled = true;
        }
    }
    Ok(())
}

/// Rejects with [`crate::DESTINATION_RETIRED`] when a seat of `seats` was never prepared and its session retired.
fn retired(state: &State, seats: &[ClaimRequest]) -> Result<()> {
    let retired = seats.iter().any(|seat| state.claims.get(&seat.operation_id).is_some_and(|claim| lost(state, claim)));
    if retired { Err(Error::Invalid(crate::DESTINATION_RETIRED)) } else { Ok(()) }
}

/// Whether seat `claim` was never prepared because its session retired first, so that it can only end, however it
/// ended. A seat of a settled seating ended for its own reason.
fn lost(state: &State, claim: &Claim) -> bool {
    claim.assignment.is_none()
        && !claim.canceled
        && !claim.settled
        && state.sessions.get(&claim.session).is_none_or(|session| session.retired)
}
