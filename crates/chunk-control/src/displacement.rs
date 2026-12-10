//! Ending a gateway's hold on its players: a newer login displaces its player's older claims, and core releases a
//! gateway it can no longer hear from. Either withdraws the claims and cancels the moves pending from them, and the
//! JVMs' reports, or reconciliation, release them.

use std::collections::BTreeSet;

use crate::{
    Control, Error, Result,
    delivery::withdraw,
    state::{Phase, State, Withdrawal},
};

impl Control {
    /// The gateways holding claims that aren't withdrawing yet.
    /// # Errors
    /// Reports a stopped store.
    pub fn held_gateways(&self) -> Result<BTreeSet<String>> {
        let state = self.state()?;
        let open = state.claims.values().filter(|claim| claim.seating.is_none() && claim.phase < Phase::Withdrawing);
        Ok(open.map(|claim| claim.proxy.clone()).collect())
    }

    /// Withdraws every claim `gateway` holds that isn't withdrawing yet, as once core can no longer hear from it, and
    /// returns how many it withdrew.
    /// # Errors
    /// Reports a stopped store.
    pub fn release_gateway(&self, gateway: &str) -> Result<usize> {
        let open = |state: &State| -> Vec<String> {
            let open =
                state.claims.iter().filter(|(_, claim)| claim.held_by(gateway) && claim.phase < Phase::Withdrawing);
            open.map(|(operation, _)| operation.clone()).collect()
        };
        if open(&*self.state()?).is_empty() {
            return Ok(0);
        }
        self.update(|state| {
            let operations = open(state);
            for operation in &operations {
                end(state, operation, None)?;
            }
            Ok(operations.len())
        })
    }
}

/// Withdraws the claims `player` owns so a newer login can take them over, returning whether they own any. The login
/// waits until they're released.
/// # Errors
/// Refuses a seated player with [`crate::ALREADY_OWNED`], since no gateway holds them to disconnect.
pub(crate) fn displace(state: &mut State, player: &str) -> Result<bool> {
    let Some(owner) = state.players.get(player) else { return Ok(false) };
    let claims: Vec<_> = [&owner.current, &owner.pending].into_iter().flatten().cloned().collect();
    if claims.iter().any(|operation| state.claims.get(operation).is_none_or(|claim| claim.seating.is_some())) {
        return Err(Error::Invalid(crate::ALREADY_OWNED));
    }
    for operation in &claims {
        if state.claims[operation].phase < Phase::Withdrawing {
            end(state, operation, Some(Withdrawal::Displaced))?;
        }
    }
    Ok(!claims.is_empty())
}

/// Withdraws open claim `operation` for `withdrawal` and cancels the moves pending from it.
fn end(state: &mut State, operation: &str, withdrawal: Option<Withdrawal>) -> Result<()> {
    withdraw(state, operation, withdrawal)?;
    for id in state.move_sources.get(operation).cloned().unwrap_or_default() {
        if let Some(intent) = state.moves.get_mut(&id) {
            intent.canceled = true;
        }
    }
    Ok(())
}
