//! The operator's seatings, `chunk:seat` and `chunk:unseat`: claims core holds for players whose clients connect to
//! their host with a ticket, as seats.proto describes. Only the CLI's credential may call them, under an `operator:`
//! operation ID, and each runs as an accepted control operation, so shutdown refuses new ones and awaits running ones.

use super::{
    super::{
        SyncService, app,
        auth::{Class, Principal},
        errors, position,
    },
    decode,
};
use chunk_control::{ALREADY_OWNED, DESTINATION_RETIRED, Error as Failure, ROUTE_AGAIN, SeatRequest, Seating};
use chunk_proto::{
    control::v1 as control,
    sync::v1::{
        CallRequest, ClaimRefusal, Error, Position, SeatArguments, SeatAssignment, SeatResult, Ticket, WithdrawResult,
        seat_result::Outcome,
    },
};
use chunk_store::Revision;
use prost::Message;

#[derive(Clone, Copy)]
pub(super) enum Method {
    Seat,
    Unseat,
}

impl Method {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "seat" => Self::Seat,
            "unseat" => Self::Unseat,
            _ => return None,
        })
    }
}

/// Runs `method` for the operator, returning its encoded result and control's position after it.
pub(super) async fn call(
    service: &SyncService,
    principal: &Principal,
    method: Method,
    request: &CallRequest,
) -> Result<(Option<Position>, Vec<u8>), Error> {
    if principal.class != Class::Cli {
        return Err(errors::denied("only the operator seats players"));
    }
    if !request.deployment.is_empty() || request.caller.is_some() || !request.stream.is_empty() {
        return Err(errors::invalid("a seat method takes no deployment, caller or stream"));
    }
    if !request.operation_id.starts_with(app::OPERATOR) {
        return Err(errors::invalid("a seat method requires an operation ID beginning with operator:"));
    }
    let control = service.control.clone();
    let operation = request.operation_id.clone();
    let result = match method {
        Method::Seat => {
            let arguments: SeatArguments = decode(&request.arguments)?;
            let seating = seat_request(operation, arguments);
            let seated = service.operations.admit(async move { control.seat(&seating).await }).await;
            let outcome = match seated {
                Ok(seating) => Outcome::Assignment(assignment(seating)),
                Err(Failure::Unresolved(ROUTE_AGAIN)) => Outcome::Refusal(ClaimRefusal::RouteAgain.into()),
                Err(Failure::Invalid(ALREADY_OWNED)) => Outcome::Refusal(ClaimRefusal::AlreadyConnected.into()),
                Err(Failure::Invalid(DESTINATION_RETIRED)) => Outcome::Refusal(ClaimRefusal::DestinationRetired.into()),
                Err(failure) => return Err(errors::operation(&failure)),
            };
            SeatResult { outcome: Some(outcome) }.encode_to_vec()
        }
        Method::Unseat => {
            if !request.arguments.is_empty() {
                return Err(errors::invalid("chunk:unseat takes no arguments"));
            }
            let unseated = service.operations.admit(async move { control.unseat(&operation).await }).await;
            let held = unseated.map_err(|failure| errors::operation(&failure))?;
            WithdrawResult { unknown: !held }.encode_to_vec()
        }
    };
    let generation = *service.control.subscribe().borrow();
    Ok((position(generation.epoch, Revision(generation.revision)), result))
}

fn seat_request(operation: String, arguments: SeatArguments) -> SeatRequest {
    let demand = arguments.destination.unwrap_or_default();
    let players = arguments.players.into_iter().map(|player| control::Identity {
        player_id: player.player_id,
        display_name: player.display_name,
        claims: player.claims,
    });
    SeatRequest {
        operation_id: operation,
        deployment: arguments.deployment,
        demand: control::SessionDemand {
            key: demand.key,
            session_type: demand.session_type,
            machine_profile: demand.machine_profile,
        },
        players: players.collect(),
    }
}

fn assignment(seating: Seating) -> SeatAssignment {
    let tickets = seating.tickets.into_iter().map(|(player, ticket)| {
        let ticket = Ticket {
            operation_id: ticket.operation_id,
            endpoint: ticket.endpoint,
            capability: ticket.capability,
            expires_at_ms: ticket.expires_at_ms,
        };
        (player, ticket)
    });
    SeatAssignment { session: seating.session, tickets: tickets.collect() }
}
