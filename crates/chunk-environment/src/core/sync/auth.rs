//! Which class of client a request's credential belongs to.

use chunk_control::MachineKind;
pub(super) use chunk_service::{hex, hmac};
use chunk_service::{same_secret, sign};
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, sync::Arc};
use tonic::{Request, Status};

/// `Unadopted` is a JVM launched before core restarted, which may only call `chunk:register` until it re-attaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Class {
    Gateway { id: String },
    Jvm { host: String },
    Unadopted { host: String },
    Cli,
}

/// A request's credential, the peer it came from, and the class they grant.
#[derive(Clone)]
pub(super) struct Principal {
    pub class: Class,
    pub credential: String,
    /// Unknown only when the transport doesn't report it.
    pub peer: Option<SocketAddr>,
}

pub(super) struct Credentials {
    /// Control's credential, which the CLI presents from a loopback peer.
    pub cli: String,
    pub issuer: Issuer,
    pub control: Arc<chunk_control::Control>,
}

impl Credentials {
    /// # Errors
    /// Reports a missing or unknown credential as `UNAUTHENTICATED`.
    pub fn authenticate<T>(&self, request: &Request<T>) -> Result<Principal, Status> {
        let credential = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| Status::unauthenticated("missing credential"))?;
        let peer = request.remote_addr();
        let class = self.class(credential, peer).ok_or_else(|| Status::unauthenticated("unknown credential"))?;
        Ok(Principal { class, credential: credential.to_owned(), peer })
    }

    /// Whether `principal`'s credential still grants its class.
    pub fn holds(&self, principal: &Principal) -> bool {
        self.class(&principal.credential, principal.peer).as_ref() == Some(&principal.class)
    }

    /// The class `credential` currently grants from `peer`. Control's credential holds only from a loopback peer, a
    /// gateway's whenever its MAC does, a JVM machine's until it's revoked, and a JVM process's until it stops. A JVM
    /// machine credential's row is checked before its MAC.
    fn class(&self, credential: &str, peer: Option<SocketAddr>) -> Option<Class> {
        let loopback = peer.is_some_and(|peer| peer.ip().to_canonical().is_loopback());
        let cli = (same_secret(credential, &self.cli) && loopback) | same_secret(credential, self.issuer.operator());
        if cli {
            Some(Class::Cli)
        } else if let Some(host) = self.control.authenticate(credential) {
            Some(Class::Jvm { host })
        } else if let Some(host) = self.control.unadopted(credential) {
            Some(Class::Unadopted { host })
        } else {
            let (_, kind, id) = Issuer::names(credential)?;
            if kind == MachineKind::Jvm && !self.control.machine(id, kind) {
                return None;
            }
            self.issuer.verify(credential)?;
            Some(match kind {
                MachineKind::Gateway => Class::Gateway { id: id.to_owned() },
                MachineKind::Jvm => Class::Jvm { host: id.to_owned() },
            })
        }
    }

    /// Whether `principal` is a JVM machine presenting the machine credential core minted for its host.
    pub fn jvm_machine(&self, principal: &Principal) -> bool {
        let Class::Jvm { host } = &principal.class else { return false };
        self.issuer.verify(&principal.credential) == Some((MachineKind::Jvm, host.as_str()))
    }
}

/// Derives an environment's machine and operator credentials. Each is `<scope>/<MAC>`: its scope,
/// `machine/v1/<environment>/<kind>/<id>` or `operator/v1/<environment>`, then the lowercase hex HMAC-SHA256 of the
/// scope. So a retry mints the same credential, and management derives a gateway's from the same key without core.
/// Whether a JVM machine's holds is decided by control's rows.
#[derive(Clone)]
pub(crate) struct Issuer {
    environment: String,
    key: Vec<u8>,
    operator: String,
}

impl Issuer {
    /// Keys credentials with SHA-256 of the environment's token when management issued one, and otherwise with
    /// control's credential.
    pub fn new(environment: &str, environment_token: Option<&str>, control: &str) -> Self {
        let key = environment_token.map_or_else(|| control.as_bytes().to_vec(), |token| Sha256::digest(token).to_vec());
        let operator = sign(&key, &format!("operator/v1/{environment}"));
        Self { environment: environment.to_owned(), key, operator }
    }

    /// Machine `id`'s credential as a machine of `kind`.
    pub fn machine(&self, kind: MachineKind, id: &str) -> String {
        sign(&self.key, &format!("machine/v1/{}/{}/{id}", self.environment, kind.name()))
    }

    /// The operator credential management presents when it relays operator calls.
    pub fn operator(&self) -> &str {
        &self.operator
    }

    /// The machine `credential` names, if this issuer minted it.
    fn verify<'a>(&self, credential: &'a str) -> Option<(MachineKind, &'a str)> {
        let (environment, kind, id) = Self::names(credential)?;
        let minted = environment == self.environment && same_secret(credential, &self.machine(kind, id));
        minted.then_some((kind, id))
    }

    /// The environment, kind and ID a machine credential's scope names, unverified.
    fn names(credential: &str) -> Option<(&str, MachineKind, &str)> {
        let (scope, _) = credential.rsplit_once('/')?;
        let mut parts = scope.strip_prefix("machine/v1/")?.rsplitn(3, '/');
        let (id, kind, environment) = (parts.next()?, parts.next()?, parts.next()?);
        let kind = [MachineKind::Gateway, MachineKind::Jvm].into_iter().find(|known| known.name() == kind)?;
        Some((environment, kind, id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_credentials_name_their_machine_and_verify_only_under_their_key() {
        let issuer = Issuer::new("env/one", Some("environment-token"), "control");
        let credential = issuer.machine(MachineKind::Gateway, "gateway-1");
        assert!(credential.starts_with("machine/v1/env/one/gateway/gateway-1/"));
        assert_eq!(issuer.machine(MachineKind::Gateway, "gateway-1"), credential);
        assert_eq!(issuer.verify(&credential), Some((MachineKind::Gateway, "gateway-1")));

        let tampered = credential.replace("/gateway-1/", "/gateway-2/");
        assert_eq!(issuer.verify(&tampered), None);
        assert_eq!(Issuer::new("env/one", None, "control").verify(&credential), None);
        assert_eq!(Issuer::new("env/two", Some("environment-token"), "control").verify(&credential), None);
        assert_eq!(issuer.verify(issuer.operator()), None);
        // The same vector checks management's derivation in `packages/management/test/gateway.test.ts`.
        let shared =
            Issuer::new("env_one", Some("environment-token"), "control").machine(MachineKind::Gateway, "gateway-1");
        assert_eq!(
            shared,
            "machine/v1/env_one/gateway/gateway-1/915d227dcf0cdd0dbd990b408d11e8ef563a922adc1d98640f54c8b9aacf4208"
        );
        // Management keys by the token's digest, so it derives credentials without holding the token.
        assert_eq!(
            issuer.operator(),
            format!("operator/v1/env/one/{}", hex(&hmac(&Sha256::digest("environment-token"), b"operator/v1/env/one")))
        );
    }
}
