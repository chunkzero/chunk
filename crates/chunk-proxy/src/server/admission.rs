//! The flood limit on connections from one client that haven't authenticated yet: those still sending a handshake,
//! waiting for a status answer, or logging in. The gateway's connection limit caps them all together.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// How often refusals are logged at most.
const LOG_EVERY: Duration = Duration::from_secs(10);

pub(super) struct Admission(Arc<Mutex<State>>);

struct State {
    per_client: usize,
    /// Unauthenticated connections by client; a client with none has no entry.
    clients: HashMap<IpAddr, usize>,
    /// Refusals since the last log.
    refused: u64,
    logged_at: Option<Instant>,
}

/// One admitted connection, until it authenticates or closes.
pub(super) struct Permit {
    state: Arc<Mutex<State>>,
    client: IpAddr,
}

impl Admission {
    /// At most `per_client` unauthenticated connections from one client. IPv6 clients are counted by /64, since one
    /// client usually holds a whole /64.
    pub fn new(per_client: usize) -> Self {
        Self(Arc::new(Mutex::new(State { per_client, clients: HashMap::new(), refused: 0, logged_at: None })))
    }

    /// A permit for a connection from `address`, or None over the limit.
    pub fn admit(&self, address: IpAddr) -> Option<Permit> {
        let client = client(address);
        let mut state = lock(&self.0);
        let pending = state.clients.get(&client).copied().unwrap_or_default();
        if pending >= state.per_client {
            state.refused += 1;
            if state.logged_at.is_none_or(|at| at.elapsed() >= LOG_EVERY) {
                tracing::warn!(refused = state.refused, %client, "refusing a client's unauthenticated connections");
                state.refused = 0;
                state.logged_at = Some(Instant::now());
            }
            return None;
        }
        state.clients.insert(client, pending + 1);
        Some(Permit { state: self.0.clone(), client })
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        if let Some(pending) = state.clients.get_mut(&self.client) {
            *pending -= 1;
            if *pending == 0 {
                state.clients.remove(&self.client);
            }
        }
    }
}

fn client(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(address) => IpAddr::V6((address.to_bits() & !u128::from(u64::MAX)).into()),
        address @ IpAddr::V4(_) => address,
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_each_client_by_address_or_64_prefix_and_forgets_idle_clients() {
        let admission = Admission::new(2);
        let v4 = "203.0.113.7".parse().unwrap();
        let first = admission.admit(v4).unwrap();
        let second = admission.admit("::ffff:203.0.113.7".parse().unwrap()).expect("the same client, mapped");
        assert!(admission.admit(v4).is_none(), "over the limit");
        drop(first);
        assert!(admission.admit(v4).is_some(), "room again once one closes");

        let held = ["2001:db8:0:1::1", "2001:db8:0:1:ffff::2"].map(|address| admission.admit(address.parse().unwrap()));
        assert!(admission.admit("2001:db8:0:1:1234::3".parse().unwrap()).is_none(), "the same /64");
        assert!(admission.admit("2001:db8:0:2::1".parse().unwrap()).is_some(), "another /64");
        drop((held, second));
        assert!(lock(&admission.0).clients.is_empty());
    }
}
