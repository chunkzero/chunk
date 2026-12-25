//! The machines core minted credentials for, and whether each credential still holds.

use crate::{Control, Error, Result};

pub use crate::state::MachineKind;

impl Control {
    /// Whether machine `id` of `kind` holds a credential that isn't revoked. False once the store stops.
    #[must_use]
    pub fn machine(&self, id: &str, kind: MachineKind) -> bool {
        let state = self.state();
        state.is_ok_and(|state| state.machines.get(id).is_some_and(|machine| machine.kind == kind && !machine.revoked))
    }
}

/// Requires 1 to 128 visible ASCII characters without `/`.
pub(crate) fn validate(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 128 || !id.bytes().all(|byte| byte.is_ascii_graphic() && byte != b'/') {
        return Err(Error::Invalid("invalid machine ID"));
    }
    Ok(())
}
