use std::collections::BTreeSet;

use chunk_contract::MoveRefusal;
use chunk_proto::control::v1::SessionDemand;

use crate::{
    Error, Release, Result,
    state::{HostState, Phase, SessionState, State},
};

/// Refuses a move to `demand` that release `name` doesn't declare, or whose destination admits one session, which is full.
pub(crate) fn admit_move(state: &State, name: &str, release: &Release, demand: &SessionDemand) -> Result<()> {
    let unknown = || Error::Refused(MoveRefusal::UnknownDestination);
    if demand.key.is_empty() || demand.key.len() > 128 {
        return Err(unknown());
    }
    let spec = release.session_types.get(&demand.session_type).ok_or_else(unknown)?;
    let policy = policy(release, demand);
    let creation = resolve_creation(release, demand, spec, policy).map_err(|_| unknown())?;
    if reuse_session(state, name, demand, &creation, &BTreeSet::new(), 1).is_none()
        && single(state, name, demand, policy)
    {
        return Err(Error::Refused(MoveRefusal::Full));
    }
    Ok(())
}

/// Reuses a compatible session of release `name` with room, or creates one: for a shared session type on a host with
/// a free session slot, then on a warm host of the session type's pool, then on a new host.
pub(super) fn select_session(
    state: &mut State,
    name: &str,
    release: &Release,
    demand: &SessionDemand,
    unavailable: &BTreeSet<String>,
) -> Result<String> {
    select_room(state, name, release, demand, unavailable, 1)
}

/// Like [`select_session`], but the session must have room for `slots` more claims.
pub(crate) fn select_room(
    state: &mut State,
    name: &str,
    release: &Release,
    demand: &SessionDemand,
    unavailable: &BTreeSet<String>,
    slots: usize,
) -> Result<String> {
    let spec = release.session_types.get(&demand.session_type).ok_or(Error::Invalid("unknown session type"))?;
    let policy = policy(release, demand);
    let creation = resolve_creation(release, demand, spec, policy)?;
    if let Some(id) = reuse_session(state, name, demand, &creation, unavailable, slots) {
        return Ok(id);
    }
    if single(state, name, demand, policy) {
        return Err(Error::Capacity);
    }
    if state.sessions.len() >= 256 || (creation.capacity as usize) < slots {
        return Err(Error::Capacity);
    }
    let host = place_host(state, name, release, &demand.session_type, &creation, unavailable)?;
    if state.releases.get(name).is_some_and(|release| release.idle_since_ms.is_some())
        && let Some(release) = state.releases.get_mut(name)
    {
        release.idle_since_ms = None;
    }
    let id = uuid::Uuid::new_v4().to_string();
    state.sessions.insert(
        id.clone(),
        SessionState {
            empty_since_ms: None,
            finish_requested: false,
            finished: false,
            host,
            session_type: demand.session_type.clone(),
            demand_key: demand.key.clone(),
            capacity: creation.capacity,
            configuration: creation.configuration,
            retired: false,
        },
    );
    Ok(id)
}

fn policy<'a>(release: &'a Release, demand: &SessionDemand) -> Option<&'a chunk_contract::DestinationPolicy> {
    release.contracts.destinations.as_ref().and_then(|policies| policies.policy(&demand.session_type, &demand.key))
}

/// Whether `demand`'s destination admits one session, and release `name` already runs it.
fn single(
    state: &State,
    name: &str,
    demand: &SessionDemand,
    policy: Option<&chunk_contract::DestinationPolicy>,
) -> bool {
    policy.is_some_and(|policy| policy.overflow == chunk_contract::DestinationOverflow::Reject)
        && state.sessions.values().any(|session| {
            !session.finished
                && session.session_type == demand.session_type
                && session.demand_key == demand.key
                && state.hosts.get(&session.host).is_some_and(|host| host.release == name)
        })
}

fn reuse_session(
    state: &State,
    name: &str,
    demand: &SessionDemand,
    creation: &Creation,
    unavailable: &BTreeSet<String>,
    slots: usize,
) -> Option<String> {
    state
        .sessions
        .iter()
        .find(|(id, session)| {
            !session.retired
                && !unavailable.contains(&session.host)
                && session.session_type == demand.session_type
                && session.demand_key == demand.key
                && session.capacity == creation.capacity
                && session.configuration == creation.configuration
                && state
                    .hosts
                    .get(&session.host)
                    .is_some_and(|host| host.release == name && host.profile == creation.profile)
                && state.claims.values().filter(|c| c.session == **id && c.phase != Phase::Released).count() + slots
                    <= session.capacity as usize
        })
        .map(|(id, _)| id.clone())
}

fn place_host(
    state: &mut State,
    name: &str,
    release: &Release,
    session_type: &str,
    creation: &Creation,
    unavailable: &BTreeSet<String>,
) -> Result<String> {
    let app = &release.session_types.get(session_type).ok_or(Error::Invalid("unknown session type"))?.app;
    let one_session = crate::pools::declared(release, session_type).1;
    let limit = release.profiles.get(creation.profile).ok_or(Error::Invalid("missing profile"))?.max_sessions;
    let existing = state.hosts.iter().find(|(id, host)| {
        let sessions: Vec<_> = state.sessions.values().filter(|s| s.host == **id && !s.finished).collect();
        !one_session
            && !host.retired
            && host.warm.is_none()
            && !host.one_session
            && host.release == name
            && !unavailable.contains(*id)
            && host.app == *app
            && host.profile == creation.profile
            && sessions.len() < usize::from(limit)
            && sessions.iter().map(|s| s.capacity).sum::<u32>() + creation.capacity <= 128
    });
    if let Some(id) = existing.map(|(id, _)| id.clone()) {
        state.hosts.get_mut(&id).ok_or(Error::Invalid("missing host"))?.idle_since_ms = None;
        return Ok(id);
    }
    if let Some(id) = crate::pools::take(state, name, session_type, creation.profile, unavailable) {
        return Ok(id);
    }
    let max = usize::from(release.max_processes);
    // A warm host gives way whenever the release's processes are all held, even by hosts still stopping.
    if crate::admission::held(state, name) >= max {
        crate::pools::evict(state, name);
    }
    if state.hosts.values().filter(|h| !h.retired && h.release == name).count() >= max {
        return Err(Error::Capacity);
    }
    let id = uuid::Uuid::new_v4().to_string();
    let host = HostState { one_session, ..HostState::requested(name, app, creation.profile) };
    state.hosts.insert(id.clone(), host);
    Ok(id)
}

struct Creation<'a> {
    profile: &'a str,
    capacity: u32,
    configuration: serde_json::Value,
}

fn resolve_creation<'a>(
    release: &Release,
    demand: &SessionDemand,
    spec: &'a crate::SessionType,
    policy: Option<&'a chunk_contract::DestinationPolicy>,
) -> Result<Creation<'a>> {
    if policy.is_none() && release.contracts.destinations.is_some() {
        return Err(Error::Invalid("undeclared destination"));
    }
    let profile = policy.map_or(spec.machine_profile.as_str(), |policy| policy.destination.machine_profile.as_str());
    if (policy.is_some() || !demand.machine_profile.is_empty()) && demand.machine_profile != profile {
        return Err(Error::Invalid("destination profile mismatch"));
    }
    let declared = policy.and_then(|policy| policy.creation.as_ref());
    let capacity = declared.map_or(spec.capacity, |creation| creation.capacity);
    let mut configuration = declared.map_or_else(|| serde_json::json!({}), |creation| creation.configuration.clone());
    chunk_contract::validate_session_configuration(
        release.contracts.session_configurations.as_ref(),
        &demand.session_type,
        &configuration,
    )
    .map_err(Error::Invalid)?;
    configuration.sort_all_objects();
    Ok(Creation { profile, capacity, configuration })
}

#[cfg(test)]
mod tests;
