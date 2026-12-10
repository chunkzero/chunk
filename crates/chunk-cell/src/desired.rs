//! The cores management wants on the cell, checked before the agent acts on them.

use chunk_management::v1::{CellCore, CellServiceAttachResponse};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub(crate) struct Desired {
    pub(crate) revision: u64,
    pub(crate) cores: BTreeMap<String, Arc<CellCore>>,
    /// Why a listed core can't run. It is kept stopped, with its directory.
    pub(crate) problems: BTreeMap<String, String>,
    /// Listed IDs that can't name a directory, which the agent ignores.
    pub(crate) invalid: Vec<String>,
}

impl Desired {
    /// Checks `message`'s cores, of which slot uids matter only when the agent runs as `root`.
    pub(crate) fn new(message: &CellServiceAttachResponse, root: bool) -> Self {
        let mut desired =
            Self { revision: message.revision, cores: BTreeMap::new(), problems: BTreeMap::new(), invalid: Vec::new() };
        let (mut ports, mut uids) = (BTreeSet::new(), BTreeSet::new());
        for core in &message.cores {
            let id = &core.environment_id;
            if !valid_id(id) {
                desired.invalid.push(id.clone());
                continue;
            }
            if desired.cores.contains_key(id) {
                desired.problems.insert(id.clone(), "listed more than once".into());
                continue;
            }
            let slot = core.slot.unwrap_or_default();
            let problem = if slot.port == 0 || slot.port > u32::from(u16::MAX) {
                Some("its slot has no valid port")
            } else if !ports.insert(slot.port) {
                Some("its slot's port belongs to another core")
            } else if root && slot.uid == 0 {
                Some("its slot's uid is 0")
            } else if root && !uids.insert(slot.uid) {
                Some("its slot's uid belongs to another core")
            } else {
                None
            };
            let mut core = core.clone();
            if let Some(problem) = problem {
                desired.problems.insert(id.clone(), problem.into());
                core.running = false;
            }
            desired.cores.insert(id.clone(), Arc::new(core));
        }
        desired
    }
}

/// Whether `id` is safe as a directory and cgroup name.
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

/// Whether `a` and `b` run the same way, whether or not each is to run.
pub(crate) fn same_core(a: &CellCore, b: &CellCore) -> bool {
    CellCore { running: b.running, ..a.clone() } == *b
}
