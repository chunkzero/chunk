//! Core's network listener and the credentials other machines present on it.

use super::{
    commands::{Arrived, Gateway},
    *,
};
use chunk_control::MachineKind;
use chunk_proto::sync::v1::{ActiveArguments, GatewayDeployment};
use tonic::transport::server::TcpConnectInfo;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_credential_holds_by_its_mac_in_its_own_environment_only() {
    let fixture = Fixture::start().await;
    let issuer = Issuer::new("test", None, &fixture.cli);
    let credential = issuer.machine(MachineKind::Gateway, "remote");
    let mut client = CoreClient::connect(fixture.network.clone()).await.unwrap();
    let mut updates = client.subscribe(authorized(gateway_topic("remote", "test"), &credential)).await.unwrap();
    let first = next(updates.get_mut()).await;
    assert!(first.error.is_none() && !first.stream.is_empty());
    let read =
        CallRequest { method: "get".into(), arguments: "null".into(), deployment: "test".into(), ..Default::default() };
    for credential in [credential.as_str(), issuer.operator()] {
        let response = client.call(authorized(read.clone(), credential)).await.unwrap().into_inner();
        assert_eq!(response.outcome, Some(Outcome::Result(b"0".to_vec())));
    }

    // Another environment's key, even naming this environment, and a MAC moved to another ID hold nowhere here.
    let mac = credential.rsplit_once('/').unwrap().1;
    let forged = [
        Issuer::new("other", None, &fixture.cli).machine(MachineKind::Gateway, "remote"),
        Issuer::new("test", Some("another environment's token"), &fixture.cli).machine(MachineKind::Gateway, "remote"),
        format!("machine/v1/test/gateway/other/{mac}"),
    ];
    for forged in forged {
        let status = client.call(authorized(read.clone(), &forged)).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unauthenticated, "{forged}");
    }
    drop(updates);
    fixture.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_gateway_follows_the_deployment_topic() {
    let fixture = Fixture::start().await;
    let issuer = Issuer::new("test", None, &fixture.cli);
    let mut client = CoreClient::connect(fixture.network.clone()).await.unwrap();
    let subscription = SubscribeRequest { topic: "deployment".into(), ..SubscribeRequest::default() };
    let mut denied = fixture.client.clone().subscribe(authorized(subscription.clone(), &fixture.cli)).await.unwrap();
    assert_eq!(next(denied.get_mut()).await.error.unwrap().code(), Code::Denied);

    let mut streams = Vec::new();
    for id in ["one", "two"] {
        let credential = issuer.machine(MachineKind::Gateway, id);
        let mut updates = client.subscribe(authorized(subscription.clone(), &credential)).await.unwrap().into_inner();
        let first = next(&mut updates).await;
        assert!(first.snapshot && first.upserts.is_empty() && !first.stream.is_empty());
        streams.push(updates);
    }
    let current = |deployment: &str| {
        let value = GatewayDeployment { deployment: deployment.into() }.encode_to_vec();
        [Entry { key: "current".into(), state: Some(State::Value(value.into())) }]
    };
    fixture.control.activate_release(runtime::release(), chunk_control::DrainPolicy::default()).unwrap();
    let mut release = runtime::release();
    release.deployment.deployment = "next".into();
    for deployment in ["test", "next"] {
        if deployment == "next" {
            fixture.control.activate_release(release.clone(), chunk_control::DrainPolicy::default()).unwrap();
        }
        for updates in &mut streams {
            let update = next(updates).await;
            assert!(update.snapshot && update.position.is_some() && update.error.is_none());
            assert_eq!(update.upserts, current(deployment));
        }
    }
    fixture.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leaving_gateway_is_released_at_once() {
    let (fixture, jvm) = runtime::with_jvm().await;
    let credential = Issuer::new("test", None, &fixture.cli).machine(MachineKind::Gateway, "proxy");
    let (updates, gateway) = Gateway::follow_own(&fixture, credential.clone(), "proxy").await;
    let mut arrived = Arrived { fixture, updates, gateway, jvm };
    arrived.arrive().await;
    assert!(arrived.fixture.liveness.active());
    assert_eq!(arrived.fixture.control.held_gateways().unwrap().len(), 1);

    let stream = arrived.gateway.stream.clone();
    let leaving = ActiveArguments { connections: 0, leaving: true };
    let left = arrived.fixture.platform(&credential, &stream, "", "chunk:active", &leaving).await;
    assert!(matches!(left.outcome, Some(Outcome::Result(_))), "{left:?}");
    assert!(!arrived.fixture.liveness.active());
    assert!(arrived.fixture.control.held_gateways().unwrap().is_empty());
    arrived.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_credential_holds_only_from_loopback_and_the_operator_credential_from_any_peer() {
    let fixture = Fixture::start().await;
    let issuer = Issuer::new("test", None, &fixture.cli);
    let credentials = auth::Credentials {
        cli: fixture.cli.clone(),
        issuer: issuer.clone(),
        control: fixture.control.clone(),
    };
    let class = |peer: &str, credential: &str| {
        let mut request = authorized((), credential);
        let remote_addr = Some(peer.parse().unwrap());
        request.extensions_mut().insert(TcpConnectInfo { local_addr: None, remote_addr });
        credentials.authenticate(&request).map(|principal| principal.class).map_err(|status| status.code())
    };
    assert_eq!(class("127.0.0.1:1", &fixture.cli), Ok(auth::Class::Cli));
    assert_eq!(class("[::ffff:127.0.0.1]:1", &fixture.cli), Ok(auth::Class::Cli));
    assert_eq!(class("10.0.0.5:1", &fixture.cli), Err(tonic::Code::Unauthenticated));
    assert_eq!(class("10.0.0.5:1", issuer.operator()), Ok(auth::Class::Cli));
    fixture.stop().await;
}
