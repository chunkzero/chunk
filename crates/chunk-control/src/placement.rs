mod select;

use chunk_proto::control::v1::{
    Assignment, ClaimPhase, ClaimRequest, ConfigurationResponse, DeploymentRef, PlayerDelivery, PlayerPreparation,
    PlayerRef, SessionDemand, SessionRef,
};
use prost::Message;
use std::time::Duration;

use crate::{
    Control, Error, Result, RuntimeConnection,
    state::{Capacity, Claim, Generation, HostState, Phase, State, UNADMITTED_MS},
};
use select::select_session;
pub(crate) use select::{admit_move, select_room};

impl Control {
    /// Reserves capacity durably, coalesces demand, and prepares a non-active delivery. A login whose player another
    /// gateway claim owns withdraws that claim and reserves nothing until it's released.
    /// # Errors
    /// Rejects such a login with [`crate::DISPLACING`], one whose player holds a seat with [`crate::ALREADY_OWNED`],
    /// changed operations, unknown session types and unresolved hosts, and with [`crate::DESTINATION_RETIRED`] a
    /// reservation whose session retired. Reports `Busy` until recovery has fenced
    /// surviving JVMs, even for a restored claim: the log may have lost its cancellation.
    pub async fn claim(&self, request: ClaimRequest) -> Result<Assignment> {
        self.claim_approved(request, "").await
    }

    /// Reserves `request` as [`Self::claim`] does, in `approved`, the deployment whose hooks admitted it, only while that
    /// is the current release. Otherwise it is rejected as unavailable, so its proxy admits it again. A move names its
    /// approval here; a login, in its request. Empty places it with the current release.
    /// # Errors
    /// As [`Self::claim`], and a release that is no longer current.
    pub async fn claim_approved(&self, request: ClaimRequest, approved: &str) -> Result<Assignment> {
        if !request.seating.is_empty() {
            return Err(Error::Invalid("a seat is reserved through its seating"));
        }
        validate(&request)?;
        let operation = self.operation(&request.operation_id)?;
        // Checked before recovery's JVM calls, and again where the reservation commits.
        if self.draining.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Error::Invalid("control draining"));
        }
        self.admit()?;
        let unavailable = self.unavailable()?;
        let reserved = self.update(|state| {
            if self.draining.load(std::sync::atomic::Ordering::Acquire) {
                return Err(Error::Invalid("control draining"));
            }
            reserve(state, &request, approved, &unavailable)
        })?;
        match reserved {
            Reserved::Inserted if request.source.is_none() => {
                self.logins.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Reserved::Displacing => return Err(Error::Invalid(crate::DISPLACING)),
            Reserved::Inserted | Reserved::Existing => {}
        }
        self.wake_capacity();
        let _guard = operation.lock().await;
        let state = self.state()?;
        let claim = state.claims.get(&request.operation_id).ok_or(Error::Invalid("unknown claim"))?;
        claim.matches(&request)?;
        if crate::delivery::retired(&state, claim) {
            return Err(Error::Invalid(crate::DESTINATION_RETIRED));
        }
        if matches!(claim.phase, Phase::Withdrawing | Phase::Released) {
            return Err(Error::Invalid("claim closed"));
        }
        let session = state.sessions.get(&claim.session).ok_or(Error::Invalid("missing session"))?;
        let deployment = &state.host_release(&session.host)?.deployment;
        let runtime = self.runtime(&session.host).await?;
        let config = self.jvm_configuration(deployment, &runtime)?;
        let destination = destination(&state, &claim.session, &session.host);
        if let Some(bytes) = &claim.assignment {
            let mut assignment = Assignment::decode(bytes.as_slice())?;
            assignment.configuration = Some(config);
            assignment.destination = Some(destination);
            assignment.expires_at_ms = claim.deadline_ms();
            return Ok(assignment);
        }
        // Control's desired state already asks the JVM for this session, and its topic for this delivery.
        let prepared = async {
            self.session_ready(&session.host, &runtime, &claim.session).await?;
            self.prepared(&runtime, &request.operation_id, claim.generation).await
        };
        let preparation = match prepared.await {
            Ok(preparation) => preparation,
            // The session's retirement is what stopped or closed the delivery. Its report reaches the JVM's link
            // within its commit, so taking the writer once waits for that commit to publish.
            Err(error) => {
                drop(self.authority.writer()?);
                let state = self.state()?;
                let retired = state
                    .claims
                    .get(&request.operation_id)
                    .is_some_and(|claim| crate::delivery::retired(&state, claim));
                return Err(if retired { Error::Invalid(crate::DESTINATION_RETIRED) } else { error });
            }
        };
        let assigned_at_ms = crate::now_ms();
        let assignment = Assignment {
            configuration: Some(config.clone()),
            destination: Some(destination),
            expires_at_ms: assigned_at_ms + UNADMITTED_MS,
            ..assignment(deployment, &runtime, &config, claim, &request, preparation)
        };
        self.update(|state| {
            // A host released while preparing never gets a new prepared claim, which only its release would end.
            if state.released(&session.host) {
                return Err(Error::Stopped);
            }
            let claim = state.claims.get(&request.operation_id).ok_or(Error::Invalid("unknown claim"))?;
            if crate::delivery::retired(state, claim) {
                return Err(Error::Invalid(crate::DESTINATION_RETIRED));
            }
            let claim = state.claims.get_mut(&request.operation_id).ok_or(Error::Invalid("unknown claim"))?;
            if claim.phase != Phase::Reserved {
                return Err(Error::Invalid("claim no longer reserved"));
            }
            let mut persisted = assignment.clone();
            persisted.configuration = None;
            persisted.destination = None;
            persisted.expires_at_ms = 0;
            claim.assignment = Some(persisted.encode_to_vec());
            claim.assigned_at_ms = Some(assigned_at_ms);
            Ok(())
        })?;
        Ok(assignment)
    }

    /// Waits until `id`'s capacity is ready and its runtime has registered. Starts nothing: the capacity executor
    /// makes every host call.
    /// # Errors
    /// Reports `Stopped` once the host's capacity is released, and `Unresolved` after 35 seconds.
    pub(crate) async fn runtime(&self, id: &str) -> Result<RuntimeConnection> {
        let mut positions = self.subscribe();
        let ready = async {
            loop {
                let state = self.state()?;
                let host = state.hosts.get(id).ok_or(Error::Invalid("unknown host"))?;
                if host.capacity == Capacity::Released {
                    return Err(Error::Stopped);
                }
                if host.capacity == Capacity::Ready
                    && let Some(runtime) = self.host.connection(id)
                {
                    if !runs_host(&state, &runtime, host) {
                        return Err(Error::Invalid("host returned incompatible runtime"));
                    }
                    return Ok(runtime);
                }
                positions.changed().await.map_err(|_| Error::Unresolved("control stopped"))?;
            }
        };
        tokio::time::timeout(Duration::from_secs(35), ready)
            .await
            .unwrap_or(Err(Error::Unresolved("app did not become ready within 35 seconds")))
    }
}

/// Whether `runtime` runs `host`'s app and profile under its release, and that release's artifact. A host whose release
/// a restore lost is its JVM's by the launch record its host adopted it with alone; no placement uses such a host, so
/// it only reports and stops.
pub(crate) fn runs_host(state: &State, runtime: &RuntimeConnection, host: &HostState) -> bool {
    let identity = &runtime.identity;
    if identity.deployment != host.release || identity.app != host.app || identity.profile != host.profile {
        return false;
    }
    let Some(release) = state.releases.get(&host.release) else {
        return true;
    };
    release.release.apps.get(&host.app).is_some_and(|app| app.sha256 == identity.artifact_digest)
}

/// The assignment control records once `runtime` prepared `claim`'s delivery as `preparation`, which leaves out what it
/// fills in when it answers.
pub(crate) fn assignment(
    deployment: &DeploymentRef,
    runtime: &RuntimeConnection,
    config: &ConfigurationResponse,
    claim: &Claim,
    request: &ClaimRequest,
    preparation: PlayerPreparation,
) -> Assignment {
    let mut delivery = delivery(deployment, runtime, config, claim, request);
    delivery.identity = None;
    Assignment {
        claim: Some(claim.identity(&request.operation_id)),
        phase: ClaimPhase::Reserved as i32,
        delivery: Some(delivery),
        configuration: None,
        preparation: Some(preparation),
        destination: None,
        expires_at_ms: 0,
    }
}

/// The delivery `runtime` prepares for `claim`.
fn delivery(
    deployment: &DeploymentRef,
    runtime: &RuntimeConnection,
    config: &ConfigurationResponse,
    claim: &Claim,
    request: &ClaimRequest,
) -> PlayerDelivery {
    PlayerDelivery {
        deployment: Some(deployment.clone()),
        process_generation: runtime.identity.generation,
        operation_id: request.operation_id.clone(),
        session: Some(SessionRef { id: claim.session.clone() }),
        session_generation: 1,
        membership_generation: claim.membership.wire(),
        proxy_id: claim.proxy.clone(),
        connection_id: request.connection_id.clone(),
        player: Some(PlayerRef { id: claim.player.clone() }),
        owner_generation: claim.generation.wire(),
        identity: request.identity.clone(),
        protocol: config.protocol,
        runtime_id: runtime.identity.host.clone(),
    }
}

/// The destination `session` on `host` serves.
pub(crate) fn destination(state: &State, session: &str, host: &str) -> SessionDemand {
    let session = &state.sessions[session];
    let profile = state.hosts.get(host).map(|host| host.profile.clone()).unwrap_or_default();
    SessionDemand {
        key: session.demand_key.clone(),
        session_type: session.session_type.clone(),
        machine_profile: profile,
    }
}

/// Checks a claim's operation, identity and demand, and that one holder holds it: a gateway, through one of its
/// connections, or a seating.
pub(crate) fn validate(request: &ClaimRequest) -> Result<()> {
    let identity = request.identity.as_ref().ok_or(Error::Invalid("missing authenticated identity"))?;
    let demand = request.demand.as_ref().ok_or(Error::Invalid("missing demand"))?;
    let name = |name: &str| !name.is_empty() && name.len() <= 128;
    let held = if request.seating.is_empty() {
        name(&request.proxy_id) && name(&request.connection_id) && request.seats == 0
    } else {
        request.proxy_id.is_empty()
            && request.connection_id.is_empty()
            && request.source.is_none()
            && request.reconnect_session.is_empty()
            && request.seats > 0
    };
    if request.encoded_len() > 65_536
        || !name(&request.operation_id)
        || !held
        || !name(&identity.player_id)
        || identity.display_name.len() > 64
        || !name(&demand.key)
    {
        return Err(Error::Invalid("invalid claim identity or demand"));
    }
    Ok(())
}

/// What reserving a claim did.
enum Reserved {
    Inserted,
    /// The claim already existed.
    Existing,
    /// The login's player is still owned by older claims, which are withdrawing.
    Displacing,
}

/// Reserves `request`'s claim unless it already has one. A login first displaces its player's older claims. A login
/// that names a reconnect session takes it only while it still takes the player back, and otherwise is rejected as
/// unavailable.
fn reserve(
    state: &mut State,
    request: &ClaimRequest,
    approved: &str,
    unavailable: &std::collections::BTreeSet<String>,
) -> Result<Reserved> {
    if reserved(state, request)? {
        return Ok(Reserved::Existing);
    }
    let player = &request.identity.as_ref().ok_or(Error::Invalid("identity"))?.player_id;
    if request.source.is_none() && crate::displacement::displace(state, player)? {
        return Ok(Reserved::Displacing);
    }
    let owner = owner(state, request)?;
    let session = if request.source.is_none() && !request.reconnect_session.is_empty() {
        let rejoined = crate::draining::rejoin(state, &owner.player, unavailable);
        rejoined.filter(|session| *session == request.reconnect_session).ok_or(Error::Unresolved(crate::ROUTE_AGAIN))?
    } else {
        let (name, release) = state.placing(request, approved)?;
        let demand = request.demand.as_ref().ok_or(Error::Invalid("demand"))?;
        select_session(state, &name, &release, demand, unavailable)?
    };
    insert_claim(state, request, owner, session, None)?;
    Ok(Reserved::Inserted)
}

/// Whether `request` already has its claim. Rejects changed claims and canceled or changed moves.
pub(crate) fn reserved(state: &State, request: &ClaimRequest) -> Result<bool> {
    if let Some(intent) = state.moves.get(&request.operation_id)
        && (intent.canceled || intent.failure.is_some() || intent.request != request.encode_to_vec())
    {
        return Err(Error::Invalid("move canceled or changed"));
    }
    let Some(claim) = state.claims.get(&request.operation_id) else {
        return Ok(false);
    };
    claim.matches(request)?;
    Ok(true)
}

/// The player a new claim may own, and the membership a move continues.
pub(crate) struct Owner {
    player: String,
    membership: Option<Generation>,
}

/// Checks that `request` may take ownership of its player: a login needs an unowned player, a move needs its exact
/// arrived source with no other move pending.
pub(crate) fn owner(state: &State, request: &ClaimRequest) -> Result<Owner> {
    let player = &request.identity.as_ref().ok_or(Error::Invalid("identity"))?.player_id;
    let Some(source) = &request.source else {
        if state.players.get(player).is_some_and(|p| p.current.is_some() || p.pending.is_some()) {
            return Err(Error::Invalid(crate::ALREADY_OWNED));
        }
        return Ok(Owner { player: player.clone(), membership: None });
    };
    let owner = state.players.get(player).ok_or(Error::Invalid("missing move owner"))?;
    let previous = state.claims.get(&source.operation_id).ok_or(Error::Invalid("missing move source"))?;
    let original = ClaimRequest::decode(previous.request.as_slice())?;
    if owner.current.as_ref() != Some(&source.operation_id)
        || owner.pending.is_some()
        || previous.identity(&source.operation_id) != *source
        || previous.phase != Phase::Arrived
        || request.identity != original.identity
        || request.proxy_id != original.proxy_id
        || request.connection_id != original.connection_id
    {
        return Err(Error::Invalid("stale or competing move"));
    }
    Ok(Owner { player: player.clone(), membership: Some(previous.membership) })
}

/// Reserves a slot in `session` for `request`, whose generation is the commit applying this update.
pub(crate) fn insert_claim(
    state: &mut State,
    request: &ClaimRequest,
    owner: Owner,
    session: String,
    roster: Option<String>,
) -> Result<()> {
    let generation = Generation::PENDING;
    state.sessions.get_mut(&session).ok_or(Error::Invalid("missing selected session"))?.empty_since_ms = None;
    let player = state.players.entry(owner.player.clone()).or_default();
    if request.source.is_none() {
        player.current = Some(request.operation_id.clone());
    } else {
        player.pending = Some(request.operation_id.clone());
    }
    state.claims.insert(
        request.operation_id.clone(),
        Claim {
            request: request.encode_to_vec(),
            player: owner.player,
            proxy: request.proxy_id.clone(),
            seating: (!request.seating.is_empty()).then(|| request.seating.clone()),
            membership: owner.membership.unwrap_or(generation),
            generation,
            session,
            phase: Phase::Reserved,
            assignment: None,
            activated: false,
            created_at_ms: crate::now_ms(),
            assigned_at_ms: None,
            released_at_ms: None,
            roster,
            canceled: false,
            settled: false,
            withdrawal: None,
        },
    );
    Ok(())
}
