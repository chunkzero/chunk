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
#[derive(Clone, Debug, PartialEq, Eq)]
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
#[serde(try_from = "Manifest", into = "Manifest")]
pub struct AppArtifact {
    pub id: String,
    pub program: Program,
    /// The digest of the program's file.
    pub sha256: String,
    pub sessions: BTreeMap<String, SessionDeclaration>,
}

/// An app in `release.json`. A release's ID covers these bytes, so the order of the fields is part of the format.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jar: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    executable: Option<String>,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    java_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    platform: Option<String>,
    sessions: BTreeMap<String, SessionDeclaration>,
}

impl From<AppArtifact> for Manifest {
    fn from(AppArtifact { id, program, sha256, sessions }: AppArtifact) -> Self {
        let (jar, java_version, executable, platform) = match program {
            Program::Jar { jar, java_version } => (Some(jar), Some(java_version), None, None),
            Program::Native { executable, platform } => (None, None, Some(executable), Some(platform)),
        };
        Self { id, jar, executable, sha256, java_version, platform, sessions }
    }
}

impl TryFrom<Manifest> for AppArtifact {
    type Error = &'static str;

    fn try_from(manifest: Manifest) -> Result<Self, Self::Error> {
        let Manifest { id, jar, executable, sha256, java_version, platform, sessions } = manifest;
        let program = match (jar, java_version, executable, platform) {
            (Some(jar), Some(java_version), None, None) => Program::Jar { jar, java_version },
            (None, None, Some(executable), Some(platform)) => Program::Native { executable, platform },
            _ => return Err("an app has either a jar and its java_version or an executable and its platform"),
        };
        Ok(Self { id, program, sha256, sessions })
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_keep_the_bytes_release_ids_cover() {
        let sessions = r#""sessions":{"default":{"machine_profile":"small","capacity":16}}"#;
        for app in [
            format!(r#"{{"id":"lobby","jar":"apps/lobby/ab.jar","sha256":"ab","java_version":25,{sessions}}}"#),
            format!(
                r#"{{"id":"mine","executable":"apps/mine/ab","sha256":"ab","platform":"linux-x86_64",{sessions}}}"#
            ),
        ] {
            let parsed: AppArtifact = serde_json::from_str(&app).unwrap();
            assert_eq!(serde_json::to_string(&parsed).unwrap(), app);
            let unknown = app.replacen('{', r#"{"other":1,"#, 1);
            assert!(serde_json::from_str::<AppArtifact>(&unknown).is_err());
        }
        let both = format!(r#"{{"id":"a","jar":"a","executable":"a","sha256":"ab","java_version":25,{sessions}}}"#);
        assert!(serde_json::from_str::<AppArtifact>(&both).is_err());
    }
}
