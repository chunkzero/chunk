//! A gateway's claim lifecycle, run through the same control operations as its local proxy's calls: `chunk:claim`,
//! `chunk:activate`, `chunk:withdraw`, `chunk:abandon_move` and `chunk:depart`. The call's operation ID names the
//! claim, which must be the calling gateway's.

use super::{
    super::{SyncService, app, minecraft},
    decode, errors,
};
use chunk_control::{
    ALREADY_OWNED, DESTINATION_RETIRED, DISPLACING, Error as Failure, Generation, ROSTER_WAITING, ROUTE_AGAIN,
    StoredClaim,
};
use chunk_proto::{
    control::v1 as control,
    sync::v1::{
        AbandonMoveArguments, ActivateResult, CallRequest, ClaimArguments, ClaimAssignment, ClaimRefusal, ClaimResult,
        DepartResult, Error, GatewayLogin, Position, ReconnectArguments, ReservationResult, SessionDemand,
        WithdrawArguments, WithdrawResult, claim_result::Outcome, error::Code,
    },
};
use prost::Message;

#[derive(Clone, Copy)]
pub(super) enum Method {
    Claim,
    Activate,
    Withdraw,
    AbandonMove,
    Depart,
    Reservation,
    Reconnect,
}

impl Method {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "claim" => Self::Claim,
            "activate" => Self::Activate,
            "withdraw" => Self::Withdraw,
            "abandon_move" => Self::AbandonMove,
            "depart" => Self::Depart,
            "reservation" => Self::Reservation,
            "reconnect" => Self::Reconnect,
            _ => return None,
        })
    }
}

/// Runs `method` for `gateway` on the claim `request`'s operation ID names, returning its encoded result.
pub(super) async fn call(
    service: &SyncService,
    gateway: &str,
    method: Method,
    request: &CallRequest,
) -> Result<Vec<u8>, Error> {
    let operation = request.operation_id.as_str();
    let arguments = request.arguments.as_slice();
    if matches!(method, Method::Activate | Method::Depart | Method::Reservation) && !arguments.is_empty() {
        return Err(errors::invalid("the method takes no arguments"));
    }
    let result = match method {
        Method::Claim => claim(service, gateway, operation, decode(arguments)?).await?.encode_to_vec(),
        Method::Activate => activate(service, gateway, operation).await?.encode_to_vec(),
        Method::Withdraw => {
            let WithdrawArguments { handoff, destination } = decode(arguments)?;
            let destination = (!destination.is_empty()).then_some(destination);
            let ending = if handoff { Ending::Handoff(destination) } else { Ending::Withdraw };
            withdraw(service, gateway, operation, ending).await?.encode_to_vec()
        }
        Method::AbandonMove => {
            let AbandonMoveArguments { reason } = decode(arguments)?;
            withdraw(service, gateway, operation, Ending::Abandon(reason)).await?.encode_to_vec()
        }
        Method::Depart => depart(service, gateway, operation).await?.encode_to_vec(),
        Method::Reservation => reservation(service, gateway, operation)?.encode_to_vec(),
        Method::Reconnect => reconnect(service, &decode(arguments)?)?.encode_to_vec(),
    };
    Ok(result)
}

/// Claims a login's session, or the destination of the move control queued under `operation`.
async fn claim(
    service: &SyncService,
    gateway: &str,
    operation: &str,
    arguments: ClaimArguments,
) -> Result<ClaimResult, Error> {
    if arguments.login.is_some() {
        app::reject_operator(operation)?;
    }
    let approved = arguments.deployment;
    let request = match (arguments.login, held(service, gateway, operation)?) {
        (Some(_), Some(stored)) if stored.request.source.is_some() => {
            return Err(errors::error(Code::OperationMismatch, "the operation ID names a move"));
        }
        (Some(login), _) => login_request(gateway, operation, login),
        (None, Some(stored)) if stored.request.source.is_some() => stored.request,
        (None, Some(_)) => return Err(errors::error(Code::OperationMismatch, "the operation ID names a login")),
        (None, None) => return Err(errors::invalid("no move is queued under this operation ID")),
    };
    let login = request.source.is_none();
    let (control, ended) = (service.control.clone(), request.clone());
    let outcome = match service.operations.admit(async move { control.claim_approved(request, &approved).await }).await
    {
        Ok(assignment) => Outcome::Assignment(assigned(service, assignment)?),
        Err(Failure::Unresolved(ROUTE_AGAIN)) => Outcome::Refusal(ClaimRefusal::RouteAgain.into()),
        // A login's claim ends here so the player can claim again; a move is abandoned by its gateway.
        Err(Failure::Invalid(DESTINATION_RETIRED)) if login => {
            let control = service.control.clone();
            service
                .operations
                .admit(async move { control.cancel(ended).await })
                .await
                .map_err(|f| errors::operation(&f))?;
            Outcome::Refusal(ClaimRefusal::DestinationRetired.into())
        }
        Err(Failure::Invalid(ALREADY_OWNED)) => Outcome::Refusal(ClaimRefusal::AlreadyConnected.into()),
        Err(Failure::Invalid(DISPLACING)) => Outcome::Refusal(ClaimRefusal::Displacing.into()),
        Err(failure) => return Err(errors::operation(&failure)),
    };
    Ok(ClaimResult { outcome: Some(outcome) })
}

async fn activate(service: &SyncService, gateway: &str, operation: &str) -> Result<ActivateResult, Error> {
    let identity = held(service, gateway, operation)?.and_then(|stored| stored.identity);
    let identity = identity.ok_or_else(|| errors::invalid("no claim under this operation ID"))?;
    let control = service.control.clone();
    match service.operations.admit(async move { control.activate(identity).await }).await {
        Ok(_) => Ok(ActivateResult::default()),
        Err(Failure::Unresolved(ROSTER_WAITING)) => Ok(ActivateResult { waiting: true, retired: false }),
        Err(Failure::Invalid(DESTINATION_RETIRED)) => Ok(ActivateResult { waiting: false, retired: true }),
        Err(failure) => Err(errors::operation(&failure)),
    }
}

/// How a gateway ends a claim or queued move.
enum Ending {
    Withdraw,
    /// Withdraws the claim for a handoff to another gateway, keeping the named move's destination for the player.
    Handoff(Option<String>),
    /// Records why its move was abandoned and leaves the withdrawal to control.
    Abandon(String),
}

/// Ends the claim or queued move under `operation` as `ending` says.
async fn withdraw(
    service: &SyncService,
    gateway: &str,
    operation: &str,
    ending: Ending,
) -> Result<WithdrawResult, Error> {
    let Some(stored) = held(service, gateway, operation)? else {
        return Ok(WithdrawResult { unknown: true });
    };
    let control = service.control.clone();
    let withdrawn = service.operations.admit(async move {
        match ending {
            Ending::Withdraw => control.cancel(stored.request).await,
            Ending::Handoff(destination) => control.hand_off(stored.request, destination.as_deref()).await,
            Ending::Abandon(reason) => control.abandon_move(stored.request, reason).await,
        }
    });
    withdrawn.await.map_err(|failure| errors::operation(&failure))?;
    Ok(WithdrawResult { unknown: false })
}

/// Withdraws the claim after its player's connection ended and reports whether their membership ended with it.
async fn depart(service: &SyncService, gateway: &str, operation: &str) -> Result<DepartResult, Error> {
    let stored = held(service, gateway, operation)?;
    let stored = stored.ok_or_else(|| errors::invalid("no claim under this operation ID"))?;
    let control = service.control.clone();
    let departed = service.operations.admit(async move { control.reconcile_departure(stored.request).await });
    let departed = departed.await.map_err(|failure| errors::operation(&failure))?;
    Ok(DepartResult { departed })
}

/// The deployment and destination of the live claim under `operation`, if it holds one.
fn reservation(service: &SyncService, gateway: &str, operation: &str) -> Result<ReservationResult, Error> {
    held(service, gateway, operation)?;
    let reserved = service.control.reservation(operation).map_err(|failure| errors::operation(&failure))?;
    Ok(reservation_result(reserved))
}

/// The deployment and destination of the session `arguments`' player's login returns to, if any.
fn reconnect(service: &SyncService, arguments: &ReconnectArguments) -> Result<ReservationResult, Error> {
    let target = service.control.reconnect(&arguments.player).map_err(|failure| errors::operation(&failure))?;
    Ok(reservation_result(target))
}

fn reservation_result(reserved: Option<chunk_control::Reservation>) -> ReservationResult {
    reserved.map_or_else(ReservationResult::default, |reserved| ReservationResult {
        deployment: reserved.deployment,
        session: reserved.session,
        destination: Some(SessionDemand {
            key: reserved.destination.key,
            session_type: reserved.destination.session_type,
            machine_profile: reserved.destination.machine_profile,
        }),
    })
}

/// The claim or queued move stored under `operation`, which must be `gateway`'s.
fn held(service: &SyncService, gateway: &str, operation: &str) -> Result<Option<StoredClaim>, Error> {
    let stored = service.control.stored_claim(operation).map_err(|failure| errors::operation(&failure))?;
    if stored.as_ref().is_some_and(|stored| stored.request.proxy_id != gateway || !stored.request.seating.is_empty()) {
        return Err(errors::denied("the claim belongs to another gateway"));
    }
    Ok(stored)
}

fn login_request(gateway: &str, operation: &str, login: GatewayLogin) -> control::ClaimRequest {
    let identity = login.player.map(|player| control::Identity {
        player_id: player.player_id,
        display_name: player.display_name,
        claims: player.claims,
    });
    let demand = login.demand.map(|demand| control::SessionDemand {
        key: demand.key,
        session_type: demand.session_type,
        machine_profile: demand.machine_profile,
    });
    control::ClaimRequest {
        operation_id: operation.to_owned(),
        proxy_id: gateway.to_owned(),
        connection_id: login.connection_id,
        identity,
        demand,
        source: None,
        deployment: login.deployment,
        reconnect_session: login.reconnect_session,
        seating: String::new(),
        seats: 0,
    }
}

fn assigned(service: &SyncService, assignment: control::Assignment) -> Result<ClaimAssignment, Error> {
    let incomplete = || errors::error(Code::Unavailable, "control returned an incomplete assignment");
    let claim = assignment.claim.ok_or_else(incomplete)?;
    let delivery = assignment.delivery.ok_or_else(incomplete)?;
    let session = delivery.session.ok_or_else(incomplete)?;
    let deployment = delivery.deployment.ok_or_else(incomplete)?.deployment;
    let configuration = assignment.configuration.ok_or_else(incomplete)?;
    let preparation = assignment.preparation.ok_or_else(incomplete)?;
    let generation = Generation::from_wire(claim.delivery_generation);
    let destination = assignment.destination.map(|demand| SessionDemand {
        key: demand.key,
        session_type: demand.session_type,
        machine_profile: demand.machine_profile,
    });
    let session_type = destination.as_ref().map_or("", |destination| destination.session_type.as_str());
    let adapter = minecraft::encode_assignment(service, configuration.protocol, &deployment, session_type)?;
    Ok(ClaimAssignment {
        generation: Some(Position { epoch: generation.epoch, revision: generation.revision }),
        session: session.id,
        endpoint: preparation.endpoint,
        capability: preparation.capability,
        deployment,
        destination,
        expires_in_ms: assignment.expires_at_ms.saturating_sub(now_ms()),
        adapter,
    })
}

fn now_ms() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}
