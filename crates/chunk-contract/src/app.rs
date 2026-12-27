use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SessionDeclaration {
    pub machine_profile: String,
    pub capacity: u32,
    /// Whether a player who left one of its sessions on a draining release returns to it on logging in again.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub reconnect: bool,
    /// How many idle hosts control keeps launched and ready for its sessions while its release is current.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub warm: u16,
    /// Whether each of its sessions runs on a host of its own, which stops once the session ends.
    #[serde(default, skip_serializing_if = "is_false")]
    pub one_session: bool,
}

fn yes() -> bool {
    true
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde passes the field by reference")]
fn is_zero(value: &u16) -> bool {
    *value == 0
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde passes the field by reference")]
fn is_false(value: &bool) -> bool {
    !*value
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde passes the field by reference")]
fn is_true(value: &bool) -> bool {
    *value
}

/// What runs an app's sessions, and the release file it is in.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum Program {
    Jar {
        jar: String,
        java_version: u32,
    },
    /// An executable for one `platform`, such as `linux-x86_64`.
    Native {
        executable: String,
        platform: String,
    },
}

impl Program {
    /// The release file it is in.
    #[must_use]
    pub fn file(&self) -> &str {
        match self {
            Self::Jar { jar, .. } => jar,
            Self::Native { executable, .. } => executable,
        }
    }
}

/// The platform this process runs on, as [`Program::Native`] names it.
#[must_use]
pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppArtifact {
    pub id: String,
    #[serde(flatten)]
    pub program: Program,
    /// The digest of the program's file.
    pub sha256: String,
    pub sessions: BTreeMap<String, SessionDeclaration>,
}

impl AppArtifact {
    /// # Errors
    /// Rejects malformed app identities and session deployment requirements.
    pub fn validate(&self) -> Result<(), String> {
        if !name(&self.id) || self.sessions.is_empty() || self.sessions.len() > 128 {
            return Err("invalid app manifest".into());
        }
        for (id, session) in &self.sessions {
            if !name(id)
                || !(1..=128).contains(&session.capacity)
                || session.warm > 256
                || session.machine_profile.is_empty()
                || session.machine_profile.len() > 128
                || !session.machine_profile.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            {
                return Err(format!("invalid session declaration {id}"));
            }
        }
        Ok(())
    }
}

fn name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[must_use]
pub fn class_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 1024
        && value.split('.').all(|part| {
            !part.is_empty()
                && part.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
                && part.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        })
}
