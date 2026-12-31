use chunk_proto::{
    control::v1::{Assignment, ClaimIdentity, ClaimPhase, ClaimRequest},
    sync::v1::{JvmDeliveryPhase, JvmDeliveryStatus},
};
use prost::Message;
use std::collections::BTreeSet;

use crate::{
    Control, Error, Result,
    state::{Claim, Phase, State, Withdrawal},
};

impl Control {
    /// Records admission intent for the claim `identity` names; native Minecraft login attaches the prepared delivery.
    /// # Errors
    /// Rejects stale identity, and a claim past its admission deadline, which reconciliation withdraws, and retains
    /// authority after ambiguous runtime replies. Rejects with [`crate::DESTINATION_RETIRED`] a claim whose session
    /// retired before admitting it, unless control canceled it first or a newer claim owns its player. Reports `Busy`
    /// until recovery has fenced surviving JVMs.
    pub async fn activate(&self, identity: ClaimIdentity) -> Result<Assignment> {
        self.admit()?;
        let operation = self.operation(&identity.operation_id)?;
        let _guard = operation.lock().await;
        let now = crate::now_ms();
        let admitted = self.update(|state| {
            // Checked before the move's source: once that is fenced and this claim released, nothing owns the player.
            if lost_to_retirement(state, &identity) {
                return Err(Error::Invalid(crate::DESTINATION_RETIRED));
            }
            crate::moves::authorize_destination(state, &identity)?;
            let claim = state.claims.get(&identity.operation_id).ok_or(Error::Invalid("unknown claim"))?;
            if claim.seating.is_some() {
                return Err(Error::Invalid("a seat is admitted by its player's arrival"));
            }
            if claim.identity(&identity.operation_id) != identity
                || claim.assignment.is_none()
                || state.players.get(&claim.player).and_then(|p| p.current.as_ref()) != Some(&identity.operation_id)
                || matches!(claim.phase, Phase::Withdrawing | Phase::Released)
                || claim.expired(now)
            {
                return Err(Error::Invalid("stale activation"));
            }
            let members = match claim.roster.clone() {
                Some(roster) => crate::roster::ready(state, &roster, &identity.operation_id, now)?,
                None => vec![identity.operation_id.clone()],
            };
            admit(state, &members)?;
            Ok(!members.is_empty())
        })?;
        if !admitted {
            return Err(Error::Unresolved(crate::ROSTER_WAITING));
        }
        self.apply_reported(&identity.operation_id)?;
        self.reconcile(&identity.operation_id)
    }

    /// Withdraws only this exact operation and releases capacity once its JVM reports the delivery closed.
    /// # Errors
    /// A JVM that does not confirm the withdrawal retains the reservation and membership.
    pub async fn cancel(&self, request: ClaimRequest) -> Result<ClaimIdentity> {
        self.cancel_with_failure(request, None, None).await
    }

    /// Withdraws this exact operation as [`Self::cancel`] does, for its gateway handing the player off to another
    /// gateway: within the reconnect grace, the player's next login returns to the claim's session if its session type
    /// takes reconnects. When `destination` names a claim moving the player from this one, both are withdrawn, and their
    /// next login goes to the destination's session, which keeps their place for [`crate::DESTINATION_HOLD`] once this
    /// returns. A destination that can't take them anymore is ignored.
    /// # Errors
    /// As [`Self::cancel`], and rejects a destination that isn't moving the player from this claim.
    pub async fn hand_off(&self, request: ClaimRequest, destination: Option<&str>) -> Result<ClaimIdentity> {
        if let Some(destination) = destination
            && let Some(held) = self.update(|state| hand_off_move(state, &request, destination))?
        {
            self.cancel(held).await?;
        }
        self.cancel_with_failure(request, None, Some(Withdrawal::Handoff)).await
    }

    pub(crate) async fn cancel_with_failure(
        &self,
        request: ClaimRequest,
        failure: Option<String>,
        withdrawal: Option<Withdrawal>,
    ) -> Result<ClaimIdentity> {
        let operation = self.operation(&request.operation_id)?;
        let _guard = operation.lock().await;
        let abandoned = failure.is_some();
        if self.cancel_intent(&request, failure)? {
            return Ok(ClaimIdentity {
                operation_id: request.operation_id,
                proxy_id: request.proxy_id,
                ..Default::default()
            });
        }
        let state = self.state()?;
        let claim = state.claims.get(&request.operation_id).ok_or(Error::Invalid("unknown claim"))?;
        claim.matches(&request)?;
        let identity = claim.identity(&request.operation_id);
        if claim.phase == Phase::Released {
            return Ok(identity);
        }
        let host = state.sessions.get(&claim.session).ok_or(Error::Invalid("missing session"))?.host.clone();
        // The claim may have been released since it was read, such as with its host's capacity.
        let released = self.update(|s| {
            if s.claims.get(&request.operation_id).ok_or(Error::Invalid("unknown claim"))?.phase == Phase::Released {
                return Ok(true);
            }
            withdraw(s, &request.operation_id, withdrawal).map(|()| false)
        })?;
        if released {
            return Ok(identity);
        }
        // The recorded failure fences activation; reconciliation owns the remaining withdrawal.
        if abandoned {
            return Ok(identity);
        }
        // The JVM sees the withdrawal on its topic and reports the delivery closed.
        if !state.released(&host) {
            self.host.connection(&host).ok_or(Error::Unresolved("runtime unavailable"))?;
            self.withdrawn(&host, &request.operation_id, claim.generation).await?;
        }
        self.release_withdrawn(&request.operation_id, identity)
    }

    /// Releases withdrawn claim `operation`, unless something else already has.
    fn release_withdrawn(&self, operation: &str, identity: ClaimIdentity) -> Result<ClaimIdentity> {
        self.update(|state| {
            if state.claims.get(operation).is_some_and(|claim| claim.phase == Phase::Released) {
                return Ok(());
            }
            release(state, operation)
        })?;
        Ok(identity)
    }

    /// Withdraws the captured connection, returning whether its player's logical membership ended with it.
    /// # Errors
    /// An unresolved withdrawal never authorizes a disconnect notification.
    pub async fn reconcile_departure(&self, request: ClaimRequest) -> Result<bool> {
        let player = request.identity.as_ref().ok_or(Error::Invalid("missing player identity"))?.player_id.clone();
        let identity = self.cancel(request).await?;
        // A player row exists only while it owns a claim, whether in this membership or a newer one.
        Ok(identity.membership_generation != 0 && !self.state()?.players.contains_key(&player))
    }

    /// The claim's current assignment. Releasing its host's capacity released it.
    fn reconcile(&self, operation: &str) -> Result<Assignment> {
        let state = self.state()?;
        let bytes = state
            .claims
            .get(operation)
            .ok_or(Error::Invalid("unknown claim"))?
            .assignment
            .as_ref()
            .ok_or(Error::Unresolved("claim preparation incomplete"))?;
        Ok(Assignment::decode(bytes.as_slice())?)
    }

    /// Stops committing and releases the deployment's scope, so another authority can open it while tasks of this one
    /// still finish.
    pub(crate) fn close(&self) -> Result<()> {
        self.authority.close()
    }

    /// Refuses new claims and rosters. Operations already admitted continue, and JVMs still register, report and
    /// follow their desired state.
    pub(crate) fn stop_admitting(&self) {
        self.draining.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Leaves every runtime process running, for the control that opens this one's state next to adopt: from now on,
    /// [`Self::shutdown`] and stopping the server stop none.
    pub fn hand_over(&self) {
        self.handing_over.store(true, std::sync::atomic::Ordering::Release);
        self.stop_admitting();
    }

    pub(crate) fn handing_over(&self) -> bool {
        self.handing_over.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Stops the owned runtime processes directly, without recording it, since the environment store may have
    /// stopped; each JVM is asked on its topic first. Dropping control alone preserves them for recovery.
    /// # Errors
    /// Reports unresolved hosts, including launches without a host row whose JVM may still run; a failed stop must not
    /// be treated as a fencing acknowledgment.
    pub async fn shutdown(&self) -> Result<()> {
        self.stop_admitting();
        // Placements check draining inside an update, and taking the writer publishes every update accepted before it.
        // Taking it once therefore publishes every placement that saw control still admitting, so the hosts it
        // reserved are read below.
        // If the barrier fails, such as after a failed disk write, JVMs are still fenced and stopped from the last
        // published state and the launch records, and the error is reported.
        let mut result = self.authority.writer().map(drop);
        if self.handing_over() {
            return result;
        }
        let mut stopped = BTreeSet::new();
        // Repeats until a pass finds no host it hasn't stopped, so hosts that a placement or recovery transition
        // recorded during a pass are stopped too.
        loop {
            // Read in the order a surviving JVM moves through them, unowned launch to pending recovery to host row, so
            // one moving during the reads is still seen.
            let mut hosts = BTreeSet::new();
            match self.host.unowned() {
                Ok(unowned) => hosts.extend(unowned),
                Err(error) => result = Err(error),
            }
            match self.recovery.pending() {
                Ok(pending) => hosts.extend(pending),
                Err(error) => result = Err(error),
            }
            let state = self.state()?;
            hosts.extend(state.hosts.keys().filter(|id| !state.released(id)).cloned());
            let pass: Vec<_> = hosts.into_iter().filter(|id| !stopped.contains(id)).collect();
            if pass.is_empty() {
                return result;
            }
            for id in pass {
                match self.release_host(&id).await {
                    Ok(true) => {}
                    Ok(false) => result = Err(Error::Unresolved("JVM shutdown not confirmed")),
                    Err(error) => result = Err(error),
                }
                stopped.insert(id);
            }
        }
    }
}

/// Records the phase `host`'s JVM reported for one delivery. A report that does not match the claim's generation and
/// host is ignored, as is one for a claim control has not prepared yet unless it closed the delivery, which releases
/// the reservation.
pub(crate) fn apply(state: &mut State, host: &str, status: &JvmDeliveryStatus) -> Result<()> {
    let operation = &status.operation_id;
    let Some(claim) = state.claims.get(operation) else {
        return Ok(());
    };
    if claim.phase == Phase::Released || (claim.assignment.is_none() && status.phase() != JvmDeliveryPhase::Closed) {
        return Ok(());
    }
    if !crate::jvm::owned(state, host, status) {
        tracing::debug!(operation, "ignoring a stale delivery report");
        return Ok(());
    }
    let phase = match status.phase() {
        JvmDeliveryPhase::Arrived => Phase::Arrived,
        JvmDeliveryPhase::Attached => Phase::Attached,
        JvmDeliveryPhase::Closed => Phase::Released,
        JvmDeliveryPhase::Withdrawing => Phase::Withdrawing,
        JvmDeliveryPhase::Prepared | JvmDeliveryPhase::Unspecified => return Ok(()),
    };
    // A delivery only moves forward; an older report of the same generation cannot undo a newer phase.
    if phase <= claim.phase {
        return Ok(());
    }
    // A seat is admitted by its player's arrival, so one arriving past its deadline stays unadmitted for reconciliation
    // to withdraw.
    if phase == Phase::Arrived && claim.seating.is_some() && claim.expired(crate::now_ms()) {
        return Ok(());
    }
    if phase == Phase::Released {
        release(state, operation)
    } else {
        set_phase(state.claims.get_mut(operation).ok_or(Error::Invalid("unknown claim"))?, phase)
    }
}

/// Whether the claim `identity` names is lost to its session's retirement and still its player's newest.
fn lost_to_retirement(state: &State, identity: &ClaimIdentity) -> bool {
    let operation = &identity.operation_id;
    let Some(claim) = state.claims.get(operation) else { return false };
    let superseded = state.players.get(&claim.player).is_some_and(|owner| {
        [&owner.current, &owner.pending].into_iter().flatten().any(|other| {
            other != operation && state.claims.get(other).is_some_and(|other| other.generation > claim.generation)
        })
    });
    claim.identity(operation) == *identity && retired(state, claim) && !superseded
}

/// Whether `claim` never admitted its player and its session retired, without control canceling it while that session
/// still ran. Read from the session, so it holds however the claim itself ended; a session no longer kept has finished.
pub(crate) fn retired(state: &State, claim: &Claim) -> bool {
    !claim.activated && !claim.canceled && state.sessions.get(&claim.session).is_none_or(|session| session.retired)
}

/// Withdraws `source` and the claim `destination` that moves its player from it, both for a handoff, and returns the
/// destination's request. Returns `None`, changing nothing, when the destination can't take the player anymore.
fn hand_off_move(state: &mut State, source: &ClaimRequest, destination: &str) -> Result<Option<ClaimRequest>> {
    let from = &source.operation_id;
    state.claims.get(from).ok_or(Error::Invalid("unknown claim"))?.matches(source)?;
    let Some(claim) = state.claims.get(destination) else { return Ok(None) };
    let request = ClaimRequest::decode(claim.request.as_slice())?;
    if request.source.as_ref().map(|source| &source.operation_id) != Some(from) {
        return Err(Error::Invalid("the destination moves another claim"));
    }
    if claim.handed_destination() {
        return Ok(Some(request));
    }
    let now = crate::now_ms();
    let abandoned = state.moves.get(destination).is_none_or(|intent| intent.canceled || intent.failure.is_some());
    if abandoned || claim.phase >= Phase::Withdrawing || claim.expired(now) || retired(state, claim) {
        return Ok(None);
    }
    if let Some(roster) = claim.roster.clone() {
        let members = crate::roster::ready(state, &roster, destination, now)?;
        admit(state, &members.into_iter().filter(|member| member != destination).collect::<Vec<_>>())?;
    }
    withdraw(state, destination, Some(Withdrawal::Handoff))?;
    // The source's session may have ended it already.
    if state.claims[from].phase < Phase::Withdrawing {
        withdraw(state, from, Some(Withdrawal::Handoff))?;
    }
    Ok(Some(request))
}

/// Records that the gateways of `members` may bring their players in, except those handed off to another gateway, who
/// log in again instead.
fn admit(state: &mut State, members: &[String]) -> Result<()> {
    for member in members {
        let claim = state.claims.get_mut(member).ok_or(Error::Invalid("unknown claim"))?;
        if claim.handed_destination() {
            continue;
        }
        claim.activated = true;
        if claim.phase == Phase::Reserved {
            set_phase(claim, Phase::Activating)?;
        }
    }
    Ok(())
}

/// Begins withdrawing open claim `operation`, for `withdrawal` unless it was withdrawing already. A claim its JVM already
/// withdraws, or whose session retired, ends for that reason instead of being canceled.
pub(crate) fn withdraw(state: &mut State, operation: &str, withdrawal: Option<Withdrawal>) -> Result<()> {
    let claim = state.claims.get(operation).ok_or(Error::Invalid("unknown claim"))?;
    let withdrawing = claim.phase == Phase::Withdrawing;
    let ending = withdrawing || state.sessions.get(&claim.session).is_some_and(|session| session.retired);
    let claim = state.claims.get_mut(operation).ok_or(Error::Invalid("unknown claim"))?;
    claim.canceled |= !ending;
    if !withdrawing {
        claim.withdrawal = withdrawal;
    }
    set_phase(claim, Phase::Withdrawing)
}

pub(crate) fn release(state: &mut State, operation: &str) -> Result<()> {
    let claim = state.claims.get_mut(operation).ok_or(Error::Invalid("unknown claim"))?;
    set_phase(claim, Phase::Released)?;
    claim.released_at_ms.get_or_insert(crate::now_ms());
    let session_id = claim.session.clone();
    // A member handed off while moving still goes there, by logging in again.
    let roster = claim.roster.clone().filter(|_| !claim.handed_destination());
    let player = claim.player.clone();
    state.disown(&player, operation);
    if let Some(roster) = roster {
        crate::roster::fail(state, &roster, "roster member left");
    }
    if !state.claims.values().any(|claim| claim.session == session_id && claim.phase != Phase::Released)
        && let Some(session) = state.sessions.get_mut(&session_id)
    {
        session.empty_since_ms.get_or_insert(crate::now_ms());
    }
    Ok(())
}

fn set_phase(claim: &mut Claim, phase: Phase) -> Result<()> {
    claim.phase = phase;
    if let Some(bytes) = &mut claim.assignment {
        let mut assignment = Assignment::decode(bytes.as_slice())?;
        assignment.phase = ClaimPhase::from(phase).into();
        *bytes = assignment.encode_to_vec();
    }
    Ok(())
}
