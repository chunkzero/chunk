mod commands;
mod moves;
mod packs;
mod relay;

#[cfg(feature = "bench-support")]
pub mod benchmark;
#[cfg(feature = "test-support")]
pub mod testing;
#[cfg(test)]
mod tests;

use std::{io, sync::Arc, time::Duration};

use chunk_proto::{
    minecraft::v1::{self as minecraft, ResourcePack},
    sync::v1::{
        AbandonMoveArguments, ActivateResult, ClaimArguments, ClaimAssignment, ClaimPhase, ClaimRefusal, ClaimResult,
        GatewayLogin, PlayerIdentity, PlayerSetup, Position, ReconnectArguments, ReservationResult, SessionDemand,
        WithdrawArguments, WithdrawResult, claim_result::Outcome, error::Code,
    },
};
use chunk_protocol::{
    BoundedArray, McString, VarInt,
    commands::{PlainText, SystemMessage},
    versions::v26_4::{PLAY_DISCONNECT_ID, PlayTransfer},
};
use prost::Message;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::{Instant, sleep, timeout, timeout_at},
};

use super::{
    Retarget,
    authentication::Authenticated,
    claim::{Claim, ClaimIdentity},
    configuration,
    drain::Handoff,
    gameplay,
    platform::{Lifecycle, Platform, RPC_TIMEOUT, failure, generation},
    tenants::{Tenant, Tenants},
    transport::{Transport, WRITE_TIMEOUT, invalid_data, timed_out, within},
};

use moves::{check_move, next_move};

const WAIT_TIMEOUT: Duration = Duration::from_secs(45);
/// How long a login waits for its environment to wake and its tenant to link.
const WAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a client may take to load its resource packs.
const PACK_TIMEOUT: Duration = Duration::from_secs(30);
/// What a claim's lifetime keeps, after its client loaded its packs, for a keepalive the client still owes and for
/// connecting to its JVM.
const CONNECT_RESERVE: Duration = Duration::from_secs(20);
/// The longest wait between claims of a login that displaces the player's older one.
const DISPLACING_BACKOFF: Duration = Duration::from_secs(1);
/// How long a login waits before it first claims again.
const CLAIM_RETRY: Duration = Duration::from_millis(100);
/// The longest wait between claims whose sessions retired, each of which may have core start another session.
const RETIRED_BACKOFF: Duration = Duration::from_secs(2);
/// What a player whose newer login took them over is told.
const DISPLACED: &str = "You logged in from another location.";

struct ClaimGuard {
    platform: Platform,
    claim: Claim,
    armed: bool,
    failure: Option<String>,
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let guard = Self {
            platform: self.platform.clone(),
            claim: self.claim.clone(),
            armed: false,
            failure: self.failure.clone(),
        };
        self.platform.cleanup.spawn(async move {
            // A claim still reserving is unknown to core until its reservation commits.
            for attempt in 0..2 {
                match guard.cancel(&WithdrawArguments::default()).await {
                    Ok((result, _)) if result.unknown && attempt == 0 => sleep(Duration::from_millis(100)).await,
                    _ => return,
                }
            }
        });
    }
}

impl ClaimGuard {
    /// Withdraws the claim as `arguments` say, or with a `failure`, abandons its move.
    async fn cancel(&self, arguments: &WithdrawArguments) -> io::Result<(WithdrawResult, Option<Position>)> {
        let operation = &self.claim.operation_id;
        match &self.failure {
            Some(reason) => {
                let arguments = AbandonMoveArguments { reason: reason.clone() };
                self.platform.call("abandon_move", operation, &arguments, RPC_TIMEOUT).await
            }
            None => self.platform.call("withdraw", operation, arguments, RPC_TIMEOUT).await,
        }
    }
}

/// Where core placed a claim's player.
struct Assignment {
    /// The claim as hooks and commands name it.
    identity: ClaimIdentity,
    /// The session the claim placed the player in.
    #[cfg(feature = "test-support")]
    session: String,
    protocol: i32,
    /// The deployment of the release the session runs.
    deployment: String,
    /// The session's destination.
    destination: SessionDemand,
    /// The destination JVM's player listener.
    endpoint: String,
    setup: PlayerSetup,
    /// The resource packs the session's app declares.
    packs: Vec<ResourcePack>,
    /// When core cancels the claim unless the player is activated in its session.
    expires: Instant,
}

impl Assignment {
    fn new(assigned: ClaimAssignment, claim: &Claim) -> io::Result<Self> {
        let delivery =
            assigned.generation.as_ref().map(generation).ok_or_else(|| invalid_data("missing generation"))?;
        let adapter = minecraft::Assignment::decode(assigned.adapter.as_slice()).map_err(invalid_data)?;
        Ok(Self {
            identity: ClaimIdentity { operation_id: claim.operation_id.clone(), delivery_generation: delivery },
            #[cfg(feature = "test-support")]
            session: assigned.session,
            protocol: adapter.protocol,
            deployment: assigned.deployment,
            destination: assigned.destination.unwrap_or_default(),
            endpoint: assigned.endpoint,
            setup: PlayerSetup { operation_id: claim.operation_id.clone(), capability: assigned.capability },
            packs: adapter.packs,
            expires: Instant::now() + Duration::from_millis(assigned.expires_in_ms),
        })
    }
}

/// Asks core to place `guard`'s login or queued move. A login whose player an older login still holds is claimed again,
/// with backoff, until core released the older one, and any login until core answers; the caller bounds the wait.
async fn claim(guard: &ClaimGuard) -> io::Result<Claimed> {
    let arguments = ClaimArguments {
        login: guard.claim.source.is_none().then(|| login(&guard.claim)),
        deployment: guard.claim.deployment.clone(),
    };
    let operation = &guard.claim.operation_id;
    let mut backoff = Duration::from_millis(100);
    loop {
        let (result, _): (ClaimResult, _) =
            match guard.platform.call("claim", operation, &arguments, WAIT_TIMEOUT).await {
                // Moves are prepared again as a whole.
                Err(error) if guard.claim.source.is_none() && restarting(&error) => {
                    sleep(CLAIM_RETRY).await;
                    continue;
                }
                result => result?,
            };
        return match result.outcome {
            Some(Outcome::Assignment(assigned)) => {
                Assignment::new(assigned, &guard.claim).map(|assignment| Claimed::Placed(assignment.into()))
            }
            Some(Outcome::Refusal(refusal)) => match ClaimRefusal::try_from(refusal) {
                Ok(ClaimRefusal::RouteAgain) => Ok(Claimed::RouteAgain),
                Ok(ClaimRefusal::DestinationRetired) => Ok(Claimed::Retired),
                Ok(ClaimRefusal::Displacing) => {
                    sleep(backoff).await;
                    backoff = (backoff * 2).min(DISPLACING_BACKOFF);
                    continue;
                }
                Ok(ClaimRefusal::AlreadyConnected) => {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "You are already connected."))
                }
                _ => Err(invalid_data("unknown claim refusal")),
            },
            None => Err(invalid_data("missing claim outcome")),
        };
    }
}

/// What core made of a claim.
enum Claimed {
    Placed(Box<Assignment>),
    /// The deployment that admitted the claim no longer accepts it; it is admitted again under the same operation ID.
    RouteAgain,
    /// The claim's session retired and core ended the claim; its player is routed again under a new operation ID.
    Retired,
}

fn login(claim: &Claim) -> GatewayLogin {
    GatewayLogin {
        connection_id: claim.connection_id.clone(),
        player: Some(claim.player.clone()),
        demand: Some(claim.demand.clone()),
        deployment: claim.deployment.clone(),
        reconnect_session: claim.reconnect.clone(),
    }
}

/// Where a login joined: the hostname and port a drain sends its player back to, whether another server transferred it
/// here, and its place in that drain.
pub(super) struct Joined {
    pub host: String,
    pub port: u16,
    pub transferred: bool,
    pub handoff: Handoff,
}

#[cfg(test)]
impl Joined {
    /// A login at `localhost:25565`, in a drain of its own.
    pub fn local() -> Self {
        Self { host: "localhost".into(), port: 25565, transferred: false, handoff: super::Drain::default().register() }
    }
}

/// The platform at `tenant`'s current release, waking its environment when it sleeps.
pub(super) async fn current(tenant: &Arc<Tenant>, tenants: &Arc<Tenants>) -> io::Result<Retarget> {
    timeout(WAKE_TIMEOUT, tenant.current(tenants, Some(crate::WakeReason::Login)))
        .await
        .map_err(|_| timed_out("environment unavailable"))??
        .ok_or_else(|| io::Error::other("environment didn't wake"))
}

/// Serves a login, holding it in configuration until `current` gives the platform at its environment's current
/// release, then routed and claimed through that release, routing it again whenever that release becomes obsolete
/// before control reserves it. A drain hands the player off to where they `joined`, at their next move or once it signals
/// them.
pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    authenticated: Authenticated<S>,
    current: impl Future<Output = io::Result<Retarget>>,
    mut joined: Joined,
    deadline: Duration,
) -> io::Result<()> {
    let player = gameplay::identity(&authenticated.profile);
    let destination = async {
        let current = current.await?;
        let login = login_claim(player, current.platform().connection_id());
        let claimed = timeout(WAIT_TIMEOUT, claim_destination(&login, &current)).await.map_err(io::Error::other)??;
        Ok((current, claimed))
    };
    let (mut authenticated, mut settings, (current, (mut guard, mut assignment))) =
        configuration::wait_for_destination(authenticated, destination, deadline.min(WAKE_TIMEOUT + WAIT_TIMEOUT))
            .await?;
    let current = &current;
    let mut platform = guard.platform.clone();
    let mut lifecycle = Lifecycle::new(platform.clone());
    let mut commands = commands::Commands::new(&platform).await?;
    let mut packs = packs::Packs::new(joined.transferred);
    let mut rerouted = false;
    loop {
        if guard.platform.target.deployment != platform.target.deployment {
            platform = guard.platform.clone();
            lifecycle.rebind(platform.clone());
            commands = commands::Commands::new(&platform).await?;
        }
        commands.bind(&guard.claim, &assignment.identity)?;
        // Packs load within what the claim's lifetime leaves, keeping time to connect before it expires.
        let remaining = assignment.expires.saturating_duration_since(Instant::now()).saturating_sub(CONNECT_RESERVE);
        packs
            .apply(
                &mut authenticated.transport,
                &mut settings,
                &assignment.packs,
                deadline.min(PACK_TIMEOUT).min(remaining),
            )
            .await?;
        // Activation and, when the session retired first, routing the player again share this one bound.
        let budget = Instant::now() + deadline.min(WAIT_TIMEOUT);
        let opened = timeout_at(budget, open(&assignment, &guard, &authenticated, &settings))
            .await
            .map_err(io::Error::other)??;
        let Some(mut internal) = opened else {
            let next = reroute_once(rerouted, guard, current, budget).await;
            (guard, assignment) =
                or_disconnect(&mut authenticated.transport, 0x02, "Server temporarily unavailable", next).await?;
            lifecycle.cutover(&guard.claim);
            rerouted = true;
            continue;
        };
        timeout(
            deadline.min(WAIT_TIMEOUT),
            Box::pin(configuration::relay(&mut authenticated.transport, &mut internal, &mut settings)),
        )
        .await
        .map_err(io::Error::other)??;
        let identity = assignment.identity.clone();
        let arrival = relay::until(
            &mut authenticated.transport,
            &mut internal,
            &mut settings,
            Box::pin(arrive(&guard, identity.clone())),
            true,
            Some(&mut commands),
        )
        .await?;
        or_disconnect(&mut authenticated.transport, PLAY_DISCONNECT_ID, "Server temporarily unavailable", arrival)
            .await?;
        lifecycle.arrived(&guard.claim)?;
        commands.arrived();
        rerouted = false;
        tracing::info!(operation = %guard.claim.operation_id, player = %guard.claim.player.player_id, "player arrived in managed session");
        let next = live_move(
            &mut authenticated.transport,
            &mut internal,
            &mut settings,
            Some(&mut commands),
            (&guard, &identity, authenticated.protocol_version),
            (current, &platform, &mut joined.handoff),
        )
        .await?;
        let next = match next {
            Some(next) if !joined.handoff.draining() => next,
            next => return hand_off(&mut authenticated.transport, guard, next.map(|next| next.0), &joined).await,
        };
        commands.configuration();
        timeout(
            Duration::from_secs(10),
            relay::start_configuration(&mut authenticated.transport, &mut internal, &mut settings, Some(&commands)),
        )
        .await
        .map_err(io::Error::other)??;
        // A destination that retired while the client configured is routed again once the source is withdrawn.
        if let Err(error) = check_move(&platform, &next.0.claim).await
            && !retired(&next.0, deadline).await
        {
            return Err(error);
        }
        // The client's acknowledgment fences all remaining source PLAY input.
        let withdrawn = withdraw(&guard, &WithdrawArguments::default()).await;
        or_disconnect(&mut authenticated.transport, 0x02, "Session move unavailable", withdrawn).await?;
        lifecycle.cutover(&next.0.claim);
        guard.armed = false;
        drop(internal);
        (guard, assignment) = next;
    }
}

/// `result`, once the client is disconnected with `reason` through configuration packet `packet` when it's an error.
async fn or_disconnect<T, S: AsyncRead + AsyncWrite + Unpin>(
    transport: &mut Transport<S>,
    packet: i32,
    reason: &str,
    result: io::Result<T>,
) -> io::Result<T> {
    if result.is_err() {
        let _ = configuration::disconnect(transport, packet, reason).await;
    }
    result
}

/// Whether core reports that `destination`'s session retired.
async fn retired(destination: &ClaimGuard, deadline: Duration) -> bool {
    matches!(timeout(deadline.min(WAIT_TIMEOUT), activate(destination)).await, Ok(Ok(false)))
}

/// Routes the player of `retired` as a login again within `budget`, unless that already happened since they arrived.
/// The client is configuring and their player holds no other claim.
async fn reroute_once(
    rerouted: bool,
    retired: ClaimGuard,
    current: &Retarget,
    budget: Instant,
) -> io::Result<(ClaimGuard, Assignment)> {
    if rerouted {
        return Err(io::Error::other("destination session retired after routing again"));
    }
    timeout_at(budget, reroute(retired, current)).await.map_err(io::Error::other).flatten()
}

/// What ends a player's stay in their session.
enum Next {
    Move(Box<(ClaimGuard, Assignment)>),
    /// A newer login of the player took them over.
    Displaced,
    /// This gateway drains, and hands the player off without waiting for a move.
    HandOff,
}

/// Waits for a move from `source` whose claim core still holds, relaying the delivery meanwhile, or `None` once the
/// drain hands the player off, whose notices the player gets in chat. A move that ended after it was prepared, as when its destination retired, is abandoned
/// and the player stays in play.
async fn live_move<S, I>(
    public: &mut Transport<S>,
    internal: &mut Transport<I>,
    settings: &mut chunk_protocol::versions::v26_4::ConfigurationClientInformation,
    mut commands: Option<&mut commands::Commands>,
    (source, identity, protocol): (&ClaimGuard, &ClaimIdentity, i32),
    (current, platform, handoff): (&Retarget, &Platform, &mut Handoff),
) -> io::Result<Option<(ClaimGuard, Assignment)>>
where
    S: AsyncRead + AsyncWrite + Unpin,
    I: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let signaled = handoff.signaled();
        let mut ready = Box::pin(async {
            tokio::select! {
                next = next_move(source, identity, protocol, current) => next.map(|next| Next::Move(Box::new(next))),
                displaced = displaced(source, identity) => displaced.map(|()| Next::Displaced),
                () = signaled => Ok(Next::HandOff),
            }
        });
        let next = loop {
            let event = Box::pin(async {
                tokio::select! {
                    next = &mut ready => Ok(next),
                    notice = handoff.notice() => Err(notice),
                }
            });
            match relay::until(public, internal, settings, event, true, commands.as_deref_mut()).await? {
                Ok(next) => break next?,
                Err(notice) => {
                    let text = PlainText::new(notice.to_owned()).map_err(invalid_data)?;
                    within(WRITE_TIMEOUT, public.write_packet(&SystemMessage { text, overlay: false })).await?;
                }
            }
        };
        let mut next = match next {
            Next::Move(next) => *next,
            Next::Displaced => {
                let _ = configuration::disconnect(public, PLAY_DISCONNECT_ID, DISPLACED).await;
                return Err(io::Error::other("a newer login of the player took them over"));
            }
            Next::HandOff => return Ok(None),
        };
        if check_move(platform, &next.0.claim).await.is_ok() {
            return Ok(Some(next));
        }
        tracing::warn!(operation = %next.0.claim.operation_id, "move ended before configuration; source remains active");
        next.0.failure = Some("move ended before configuration".into());
        if next.0.cancel(&WithdrawArguments::default()).await.is_ok() {
            next.0.armed = false;
        }
    }
}

/// Withdraws `guard`'s claim as a handoff, then sends its player, who is in play, to where they `joined` again, where
/// another gateway takes them: into the session `destination`, the move they were about to make, reserved, or back to
/// the one they are in.
async fn hand_off<S: AsyncRead + AsyncWrite + Unpin>(
    public: &mut Transport<S>,
    mut guard: ClaimGuard,
    destination: Option<ClaimGuard>,
    joined: &Joined,
) -> io::Result<()> {
    let operation = destination.as_ref().map(|destination| destination.claim.operation_id.clone());
    let arguments = WithdrawArguments { handoff: true, destination: operation.unwrap_or_default() };
    if let Err(error) = withdraw(&guard, &arguments).await {
        let _ =
            configuration::disconnect(public, PLAY_DISCONNECT_ID, "This server is restarting. Reconnect in a moment.")
                .await;
        return Err(error);
    }
    guard.armed = false;
    if let Some(mut destination) = destination {
        destination.armed = false;
    }
    let (operation, player) = (&guard.claim.operation_id, &guard.claim.player.player_id);
    tracing::info!(%operation, %player, destination = arguments.destination, "handing player off");
    let transfer = PlayTransfer {
        host: McString::new(crate::normalize(&joined.host)).map_err(invalid_data)?,
        port: VarInt(i32::from(joined.port)),
        properties: BoundedArray::new(Vec::new()).map_err(invalid_data)?,
    };
    within(WRITE_TIMEOUT, public.write_packet(&transfer)).await?;
    within(WRITE_TIMEOUT, public.shutdown()).await
}

/// Routes the player of `retired`, a claim whose session retired before admitting them, as a login again. Core admits
/// that login once `retired` is withdrawn, as the player then holds no claim: a move fenced its source before
/// activating. A move is first recorded as failed.
async fn reroute(mut retired: ClaimGuard, current: &Retarget) -> io::Result<(ClaimGuard, Assignment)> {
    let operation = retired.claim.operation_id.clone();
    tracing::warn!(%operation, player = %retired.claim.player.player_id, "session retired before activation; routing its player again");
    if retired.claim.source.is_some() {
        retired.failure = Some("destination session retired".into());
        if let Err(error) = retired.cancel(&WithdrawArguments::default()).await {
            tracing::debug!(%error, %operation, "retired move's failure unrecorded");
        }
        retired.failure = None;
    }
    withdraw(&retired, &WithdrawArguments::default()).await?;
    retired.armed = false;
    let Claim { connection_id, player, .. } = retired.claim.clone();
    let login = Claim { operation_id: uuid::Uuid::new_v4().to_string(), connection_id, player, ..Claim::default() };
    claim_destination(&login, current).await
}

/// Routes and claims `login` through the current release. A login whose player may return to the session they left on
/// an earlier release is admitted there, as that session's destination, without consulting the current release's hooks,
/// and claimed for exactly that session; otherwise it is routed and placed with the current release. A failed routing
/// through a release that is no longer current, which a reload may have released meanwhile, is routed again, as is a
/// claim core refuses because its release no longer accepts logins or the session no longer takes the player back. A
/// claim whose session retired is made again with backoff, since the next session may fail to start too. A login that
/// arrives while core is being replaced waits for the next one. The caller bounds the retries.
async fn claim_destination(login: &Claim, current: &Retarget) -> io::Result<(ClaimGuard, Assignment)> {
    let mut login = login.clone();
    let mut backoff = CLAIM_RETRY;
    loop {
        let platform = current.platform();
        let mut guard = match reconnect(&platform, &login).await {
            Err(error) if restarting(&error) => {
                sleep(CLAIM_RETRY).await;
                continue;
            }
            Err(error) => return Err(error),
            Ok(Reconnect::Admitted(guard)) => *guard,
            Ok(Reconnect::Declined) => {
                login.decline_reconnect = true;
                continue;
            }
            Ok(Reconnect::None) => {
                let deployment = &platform.target.deployment;
                let mut claim = Claim { deployment: deployment.clone(), ..login.clone() };
                claim.demand = match platform.route_claim(&claim).await {
                    Ok(demand) => demand,
                    Err(_) if current.platform().target.deployment != *deployment => continue,
                    Err(error) if restarting(&error) => {
                        sleep(CLAIM_RETRY).await;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                // Construct before sending: cancellation must cover a claim whose reply was lost.
                ClaimGuard { platform: platform.clone(), claim, armed: true, failure: None }
            }
        };
        match self::claim(&guard).await? {
            Claimed::Placed(assignment) => return Ok((guard, *assignment)),
            Claimed::RouteAgain => {
                guard.armed = false;
                sleep(CLAIM_RETRY).await;
            }
            Claimed::Retired => {
                guard.armed = false;
                login.operation_id = uuid::Uuid::new_v4().to_string();
                sleep(backoff).await;
                backoff = (backoff * 2).min(RETIRED_BACKOFF);
            }
        }
    }
}

/// What asking core whether `login`'s player may return to an earlier release's session came to.
enum Reconnect {
    /// There is no such session, or the login declines it.
    None,
    /// The session's deployment denied the login or couldn't admit it, which then goes to the current release.
    Declined,
    /// The session's deployment admitted the login, which core can now claim there.
    Admitted(Box<ClaimGuard>),
}

async fn reconnect(platform: &Platform, login: &Claim) -> io::Result<Reconnect> {
    if login.decline_reconnect {
        return Ok(Reconnect::None);
    }
    let arguments = ReconnectArguments { player: login.player.player_id.clone() };
    let (target, _): (ReservationResult, _) =
        platform.call("reconnect", &login.operation_id, &arguments, RPC_TIMEOUT).await?;
    let Some(destination) = target.destination.filter(|_| !target.deployment.is_empty()) else {
        return Ok(Reconnect::None);
    };
    let placed = platform.bind(&target.deployment);
    let claim =
        Claim { deployment: target.deployment, demand: destination, reconnect: target.session, ..login.clone() };
    match placed.admit_login(&claim).await {
        Ok(()) => Ok(Reconnect::Admitted(Box::new(ClaimGuard { platform: placed, claim, armed: true, failure: None }))),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(Reconnect::Declined),
        Err(error) if restarting(&error) => Err(error),
        // The earlier release may have retired since the lookup; the login then goes to the current one.
        Err(error) => {
            tracing::debug!(%error, "reconnect admission failed; routing the login normally");
            Ok(Reconnect::Declined)
        }
    }
}

/// Whether `error` says that core stopped or can't be reached, as while an upgrade replaces it. A call that timed out
/// has waited long enough.
fn restarting(error: &io::Error) -> bool {
    let unreachable = |status: &tonic::Status| {
        matches!(status.code(), tonic::Code::Unavailable | tonic::Code::Unknown | tonic::Code::Cancelled)
    };
    moves::rpc_error(error).is_some_and(unreachable)
        || failure(error).is_some_and(|failure| matches!(failure.code(), Code::Unavailable | Code::Stopped))
}

fn login_claim(player: PlayerIdentity, connection_id: String) -> Claim {
    Claim { operation_id: uuid::Uuid::new_v4().to_string(), connection_id, player, ..Claim::default() }
}

/// Activates `guard`'s claim and connects to its JVM, or returns `None` when the claim's session retired first.
async fn open<S>(
    assignment: &Assignment,
    guard: &ClaimGuard,
    authenticated: &Authenticated<S>,
    settings: &chunk_protocol::versions::v26_4::ConfigurationClientInformation,
) -> io::Result<Option<Transport<tokio::net::TcpStream>>> {
    if assignment.protocol != authenticated.protocol_version {
        return Err(invalid_data("destination protocol differs from client"));
    }
    if !activate(guard).await? {
        return Ok(None);
    }
    let machines = guard.platform.target.machines.current();
    gameplay::login(authenticated, settings, &assignment.endpoint, &machines, assignment.setup.clone()).await.map(Some)
}

/// Records admission intent, returning whether core admitted the claim: `false` means its session retired first, which
/// ends the claim. A roster member waits for the rest of its group; the caller bounds the wait.
async fn activate(guard: &ClaimGuard) -> io::Result<bool> {
    loop {
        let operation = &guard.claim.operation_id;
        let (result, _): (ActivateResult, _) = match guard.platform.call("activate", operation, &(), RPC_TIMEOUT).await
        {
            Err(error) if restarting(&error) => {
                sleep(CLAIM_RETRY).await;
                continue;
            }
            result => result?,
        };
        if result.retired || !result.waiting {
            return Ok(!result.retired);
        }
        sleep(Duration::from_millis(250)).await;
    }
}

async fn withdraw(source: &ClaimGuard, arguments: &WithdrawArguments) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        match source.cancel(arguments).await {
            Ok((result, _)) if !result.unknown => return Ok(()),
            Ok(_) => return Err(invalid_data("source claim unknown")),
            Err(error)
                if moves::transient(&error)
                    || moves::rpc_error(&error).is_some_and(|status| status.code() == tonic::Code::Unknown) => {}
            Err(error) => return Err(error),
        }
        // Repeating the withdrawal names the same claim under its operation ID.
        sleep(Duration::from_millis(100)).await;
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "source withdrawal unresolved"))
}

/// Withdraws each claim this gateway's view shows that another process under its ID created, retrying each until core
/// takes its withdrawal. `ready` is called once every such claim in the first live view is withdrawing or gone; later
/// ones, such as those of calls a replaced process made before it lost the ID, are withdrawn as they appear. Returns
/// once the view fails, as when another process takes the ID over. Control completes a withdrawal whose JVM has yet to
/// confirm it.
pub(super) async fn withdraw_inherited(platform: &Platform, ready: impl FnOnce()) -> io::Error {
    let (mut ready, mut first, mut settled) = (Some(ready), None, None);
    loop {
        let inherited = platform.claims(|view| {
            let inherited = view.inherited();
            let first = first.get_or_insert_with(|| inherited.clone());
            let waiting = ready.is_some() && first.is_disjoint(&inherited);
            (view.passed(settled.as_ref()) && (waiting || !inherited.is_empty())).then_some(inherited)
        });
        let inherited = match inherited.await {
            Ok(inherited) => inherited,
            Err(error) => return error,
        };
        if first.as_ref().is_some_and(|first| first.is_disjoint(&inherited))
            && let Some(ready) = ready.take()
        {
            ready();
        }
        if !inherited.is_empty() {
            tracing::info!(claims = inherited.len(), "withdrawing claims another gateway process left open");
        }
        let mut failed = false;
        for operation in inherited {
            match platform.call::<WithdrawResult>("withdraw", &operation, &(), RPC_TIMEOUT).await {
                Ok((_, position)) if position.as_ref().map(generation) > settled.as_ref().map(generation) => {
                    settled = position;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, operation, "inherited claim withdrawal unresolved; retrying");
                    failed = true;
                }
            }
        }
        if failed {
            sleep(Duration::from_secs(1)).await;
        }
    }
}

/// Waits until the claim view shows a newer login of the player taking them over from `identity`'s claim.
async fn displaced(guard: &ClaimGuard, identity: &ClaimIdentity) -> io::Result<()> {
    guard.platform.claims(|view| view.claim(identity).is_some_and(|claim| claim.displaced).then_some(())).await
}

/// Waits until the claim view shows the claim arrived.
async fn arrive(guard: &ClaimGuard, identity: ClaimIdentity) -> io::Result<()> {
    let arrived = guard.platform.claims(|view| {
        if view.released(&identity) {
            return Some(false);
        }
        match view.claim(&identity).and_then(|claim| ClaimPhase::try_from(claim.phase).ok())? {
            ClaimPhase::Arrived => Some(true),
            ClaimPhase::Withdrawing => Some(false),
            _ => None,
        }
    });
    match timeout(Duration::from_secs(20), arrived).await {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err(io::Error::other("claim withdrawn during activation")),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "session arrival timed out")),
    }
}
