//! An environment for tenant tests: a core that places every login on one JVM, that JVM's player listener, and a
//! client that logs in offline.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use chunk_proto::{
    minecraft::v1 as minecraft,
    sync::v1::{
        self as sync, ActivateResult, ActiveArguments, CallRequest, CallResponse, ClaimArguments, ClaimAssignment,
        ClaimPhase, ClaimResult, DepartResult, GatewayClaim, GatewayDeployment, ManifestResult, Position,
        PrepareResult, ReservationResult, SubscribeRequest, Update, WithdrawArguments, WithdrawResult, call_response,
        claim_result,
        core_server::{Core, CoreServer},
        error::Code,
    },
};
use chunk_protocol::{
    McString, Packet, RemainingBytes, Uuid, VarInt, decode_packet,
    versions::v26_2::{
        AcknowledgeConfiguration, ConfigurationClientInformation, ConfigurationClientInformationParticleStatus,
        ConfigurationKeepAlive, ConfigurationKeepAliveResponse, FinishConfiguration, Handshake, LoginAcknowledged,
        LoginPluginRequest, LoginPluginResponse, LoginStart, LoginSuccess,
    },
};
use prost::Message;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc, watch},
};
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::{Request, Response, Status};

use crate::{GatewayCredential, Limits, MachineAddresses, Route, server::transport::Transport};

/// What a core saw.
#[derive(Default)]
pub struct Seen {
    /// Each login's player, by operation.
    pub logins: Vec<String>,
    pub actives: Vec<ActiveArguments>,
    /// Each withdrawal's operation, and whether it was a handoff.
    pub withdrawals: Vec<(String, bool)>,
    claims: BTreeMap<String, GatewayClaim>,
}

/// One environment's core and JVM.
pub struct Environment {
    pub name: String,
    pub core: String,
    pub seen: Arc<Mutex<Seen>>,
    pub jvm: TcpListener,
    broken: Arc<Notify>,
}

impl Environment {
    pub async fn start(name: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let core = format!("http://{}", listener.local_addr().unwrap());
        let jvm = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = Service {
            name: name.into(),
            credential: credential(name),
            jvm: jvm.local_addr().unwrap().to_string(),
            seen: Arc::default(),
            revision: Arc::new(watch::Sender::new(0)),
            broken: Arc::default(),
        };
        let environment =
            Self { name: name.into(), core, seen: service.seen.clone(), jvm, broken: service.broken.clone() };
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(CoreServer::new(service))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        environment
    }

    /// The route to this environment, whose core accepts only its own credential.
    pub fn route(&self, limits: Option<Limits>) -> Route {
        Route {
            environment: self.name.clone(),
            core: Some(self.core.clone()),
            gateway: GatewayCredential { id: "gateway".into(), credential: credential(&self.name) },
            machines: MachineAddresses::Private,
            limits,
            sleeping: crate::Sleeping::default(),
        }
    }

    /// Fails the gateway's `deployment` topic with an error it can't recover from.
    pub fn break_link(&self) {
        self.broken.notify_waiters();
    }

    pub fn seen<T>(&self, read: impl FnOnce(&Seen) -> T) -> T {
        read(&self.seen.lock().unwrap())
    }

    /// Waits until what the core saw satisfies `done`.
    pub async fn until(&self, done: impl Fn(&Seen) -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.seen(&done) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("core {} never saw it", self.name));
    }

    /// Plays the JVM for the next player it takes: their delivery login, then the end of configuration.
    pub async fn accept(&self, profile: &LoginSuccess) -> Transport<TcpStream> {
        let (socket, _) = tokio::time::timeout(Duration::from_secs(10), self.jvm.accept()).await.unwrap().unwrap();
        let mut jvm = Transport::new(socket);
        decode_packet::<Handshake>(&jvm.read_frame(4096).await.unwrap()).unwrap();
        decode_packet::<LoginStart>(&jvm.read_frame(4096).await.unwrap()).unwrap();
        let challenge = LoginPluginRequest {
            message_id: VarInt(1),
            channel: McString::new("chunk:delivery").unwrap(),
            data: RemainingBytes::new(vec![]).unwrap(),
        };
        jvm.write_packet(&challenge).await.unwrap();
        decode_packet::<LoginPluginResponse>(&jvm.read_frame(4096).await.unwrap()).unwrap();
        jvm.write_packet(profile).await.unwrap();
        decode_packet::<LoginAcknowledged>(&jvm.read_frame(4096).await.unwrap()).unwrap();
        decode_packet::<ConfigurationClientInformation>(&jvm.read_frame(4096).await.unwrap()).unwrap();
        jvm.write_packet(&FinishConfiguration).await.unwrap();
        decode_packet::<AcknowledgeConfiguration>(&jvm.read_frame(4096).await.unwrap()).unwrap();
        jvm
    }
}

fn credential(environment: &str) -> String {
    format!("machine/v1/{environment}/gateway/gateway/mac")
}

#[derive(Clone)]
struct Service {
    name: String,
    credential: String,
    jvm: String,
    seen: Arc<Mutex<Seen>>,
    revision: Arc<watch::Sender<u64>>,
    broken: Arc<Notify>,
}

impl Service {
    fn position(&self) -> Position {
        Position { epoch: 1, revision: *self.revision.borrow() }
    }

    /// Commits `change` to the claims at the next revision.
    fn commit(&self, change: impl FnOnce(&mut BTreeMap<String, GatewayClaim>, Position)) {
        self.revision.send_modify(|revision| {
            *revision += 1;
            change(&mut self.seen.lock().unwrap().claims, Position { epoch: 1, revision: *revision });
        });
    }

    fn snapshot(&self) -> Update {
        let claims = self.seen.lock().unwrap().claims.clone();
        let upserts = claims.into_iter().map(|(operation, claim)| sync::Entry {
            key: operation,
            state: Some(sync::entry::State::Value(claim.encode_to_vec().into())),
        });
        let upserts = upserts.collect();
        Update {
            position: Some(self.position()),
            snapshot: true,
            upserts,
            stream: "stream".into(),
            ..Update::default()
        }
    }

    fn call(&self, call: &CallRequest) -> Vec<u8> {
        let operation = call.operation_id.clone();
        match call.method.as_str() {
            "chunk:manifest" => {
                let manifest = serde_json::json!({
                    "version": 1, "apps": {"lobby": ""}, "scopes": {"": {"parent": null}},
                    "hooks": {
                        "scopes/hooks/status": {"domain": "", "event": "server.ping", "export": "status"},
                        "scopes/hooks/route": {"domain": "", "event": "player.route", "export": "route"}
                    }
                });
                ManifestResult { deployment: call.deployment.clone(), manifest_json: json(&manifest) }.encode_to_vec()
            }
            "chunk:prepare" => PrepareResult { operation_id: "prepared".into() }.encode_to_vec(),
            "scopes/hooks/status" => json(&serde_json::json!({"motd": self.name, "online": 0, "max": 10})),
            "scopes/hooks/route" => {
                json(&serde_json::json!({"key": "lobby", "session_type": "lobby/default", "machine_profile": "local"}))
            }
            "chunk:depart" => DepartResult::default().encode_to_vec(),
            "chunk:active" => {
                let arguments = ActiveArguments::decode(call.arguments.as_slice()).unwrap();
                self.seen.lock().unwrap().actives.push(arguments);
                Vec::new()
            }
            "chunk:reconnect" => ReservationResult::default().encode_to_vec(),
            "chunk:claim" => {
                let login = ClaimArguments::decode(call.arguments.as_slice()).unwrap().login.unwrap();
                let mut generation = None;
                self.commit(|claims, position| {
                    let claim = GatewayClaim {
                        generation: Some(position),
                        connection_id: login.connection_id.clone(),
                        phase: ClaimPhase::Reserved.into(),
                        ..GatewayClaim::default()
                    };
                    claims.insert(operation.clone(), claim);
                    generation = Some(position);
                });
                self.seen.lock().unwrap().logins.push(login.player.unwrap().player_id);
                let adapter = minecraft::Assignment { protocol: 776, packs: Vec::new() }.encode_to_vec();
                let assignment = ClaimAssignment {
                    generation,
                    session: "session".into(),
                    endpoint: self.jvm.clone(),
                    capability: vec![0; 32],
                    deployment: "deployment".into(),
                    destination: None,
                    expires_in_ms: 60_000,
                    adapter,
                };
                ClaimResult { outcome: Some(claim_result::Outcome::Assignment(assignment)) }.encode_to_vec()
            }
            "chunk:activate" => {
                self.commit(|claims, _| claims.get_mut(&operation).unwrap().set_phase(ClaimPhase::Arrived));
                ActivateResult::default().encode_to_vec()
            }
            "chunk:withdraw" => {
                let handoff = WithdrawArguments::decode(call.arguments.as_slice()).unwrap().handoff;
                self.seen.lock().unwrap().withdrawals.push((operation.clone(), handoff));
                self.commit(|claims, _| _ = claims.remove(&operation));
                WithdrawResult::default().encode_to_vec()
            }
            method => panic!("unexpected call {method}"),
        }
    }

    fn authorize<T>(&self, request: &Request<T>) -> Result<(), Status> {
        let bearer = request.metadata().get("authorization").and_then(|value| value.to_str().ok());
        if bearer != Some(format!("Bearer {}", self.credential).as_str()) {
            return Err(Status::unauthenticated("another environment's credential"));
        }
        Ok(())
    }
}

fn json(value: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

#[tonic::async_trait]
impl Core for Service {
    async fn call(&self, request: Request<CallRequest>) -> Result<Response<CallResponse>, Status> {
        self.authorize(&request)?;
        let result = self.call(request.get_ref());
        let outcome = Some(call_response::Outcome::Result(result));
        Ok(Response::new(CallResponse { position: Some(self.position()), outcome }))
    }

    type SubscribeStream = ReceiverStream<Result<Update, Status>>;
    async fn subscribe(&self, request: Request<SubscribeRequest>) -> Result<Response<Self::SubscribeStream>, Status> {
        self.authorize(&request)?;
        let (sender, receiver) = mpsc::channel(1);
        let service = self.clone();
        if request.get_ref().topic == "deployment" {
            let broken = self.broken.clone();
            tokio::spawn(async move {
                let current = GatewayDeployment { deployment: "deployment".into() }.encode_to_vec();
                let entry =
                    sync::Entry { key: "current".into(), state: Some(sync::entry::State::Value(current.into())) };
                let update = Update { snapshot: true, upserts: vec![entry], ..Update::default() };
                if sender.send(Ok(update)).await.is_err() {
                    return;
                }
                broken.notified().await;
                let error = sync::Error { code: Code::Invalid.into(), message: "broken".into() };
                _ = sender.send(Ok(Update { error: Some(error), ..Update::default() })).await;
            });
            return Ok(Response::new(ReceiverStream::new(receiver)));
        }
        assert_eq!(request.get_ref().topic, "gateway/gateway");
        let mut revision = self.revision.subscribe();
        tokio::spawn(async move {
            loop {
                revision.borrow_and_update();
                if sender.send(Ok(service.snapshot())).await.is_err() || revision.changed().await.is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(receiver)))
    }
}

/// A player's client, logged in offline to `host` through the gateway at `address`.
pub struct Client {
    pub transport: Transport<TcpStream>,
    pub profile: LoginSuccess,
}

impl Client {
    /// Logs `username` in to `host`, up to the gateway's answer to Login Start.
    pub async fn start(address: SocketAddr, host: &str, username: &str) -> Transport<TcpStream> {
        let mut transport = Transport::new(TcpStream::connect(address).await.unwrap());
        let handshake = Handshake {
            protocol_version: VarInt(776),
            server_address: McString::new(host).unwrap(),
            server_port: address.port(),
            next_state: VarInt(2),
        };
        transport.write_packet(&handshake).await.unwrap();
        let start = LoginStart { username: McString::new(username).unwrap(), player_uuid: Uuid([0; 16]) };
        transport.write_packet(&start).await.unwrap();
        transport
    }

    /// Logs `username` in to `host` and through configuration, while `environment`'s JVM takes them.
    pub async fn join(
        address: SocketAddr,
        host: &str,
        username: &str,
        environment: &Environment,
    ) -> (Self, Transport<TcpStream>) {
        let mut transport = Self::start(address, host, username).await;
        let profile = decode_packet::<LoginSuccess>(&transport.read_frame(65536).await.unwrap()).unwrap();
        transport.write_packet(&LoginAcknowledged).await.unwrap();
        transport.write_packet(&settings()).await.unwrap();
        let mut client = Self { transport, profile: profile.clone() };
        let (jvm, ()) = tokio::join!(environment.accept(&profile), async {
            client.read::<FinishConfiguration>().await;
            client.transport.write_packet(&AcknowledgeConfiguration).await.unwrap();
        });
        (client, jvm)
    }

    /// Reads frames, answering configuration keepalives, until one is a `P`, which it returns.
    pub async fn read<P: Packet + chunk_protocol::Decode>(&mut self) -> P {
        let reading = async {
            loop {
                let frame = self.transport.read_frame(65536).await.unwrap();
                let id = crate::server::configuration::packet_id(&frame).unwrap();
                if id == P::ID {
                    return decode_packet::<P>(&frame).unwrap();
                }
                if id == ConfigurationKeepAlive::ID {
                    let keep_alive_id = decode_packet::<ConfigurationKeepAlive>(&frame).unwrap().keep_alive_id;
                    self.transport.write_packet(&ConfigurationKeepAliveResponse { keep_alive_id }).await.unwrap();
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), reading).await.unwrap()
    }
}

fn settings() -> ConfigurationClientInformation {
    ConfigurationClientInformation {
        locale: McString::new("en_US").unwrap(),
        view_distance: 8,
        chat_flags: VarInt(0),
        chat_colors: true,
        skin_parts: 127,
        main_hand: VarInt(1),
        enable_text_filtering: false,
        enable_server_listing: true,
        particle_status: ConfigurationClientInformationParticleStatus::All,
    }
}
