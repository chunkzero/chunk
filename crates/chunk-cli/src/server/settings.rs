//! An install's `.env`, edited in place so an operator's own settings and comments survive.

use std::{
    fmt::Write as _,
    fs,
    io::{self, Read as _, Write as _},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};

use super::GATEWAYS;

const EXAMPLE: &str = include_str!("../../../../deploy/compose/.env.example");

pub(super) struct Settings {
    path: PathBuf,
    text: String,
}

impl Settings {
    pub(super) fn load(path: &Path) -> io::Result<Self> {
        Ok(Self { path: path.to_owned(), text: fs::read_to_string(path)? })
    }

    /// The example's settings with fresh secrets, not saved yet.
    pub(super) fn generate(path: &Path) -> io::Result<Self> {
        let mut settings = Self { path: path.to_owned(), text: EXAMPLE.to_owned() };
        settings.set("CHUNK_SECRET_KEY", &STANDARD.encode(random::<32>()?));
        settings.set("CHUNK_OPERATOR_TOKEN", &format!("chunk_{}", hex(random::<32>()?)));
        settings.set("CHUNK_GATEWAY_TOKEN", &format!("chunk_{}", hex(random::<32>()?)));
        settings.set("POSTGRES_PASSWORD", &hex(random::<24>()?));
        Ok(settings)
    }

    /// Replaces the file at once, readable only by its owner.
    pub(super) fn save(&self) -> io::Result<()> {
        let directory = self.path.parent().expect("a settings file has a directory");
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(self.text.as_bytes())?;
        file.as_file().set_permissions(fs::Permissions::from_mode(0o600))?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        Ok(())
    }

    pub(super) fn get(&self, name: &str) -> Option<&str> {
        self.entries().filter(|(key, _)| *key == name).map(|(_, value)| value).last().filter(|value| !value.is_empty())
    }

    /// Replaces the setting where it is, or where the example has it commented out, or else appends it.
    pub(super) fn set(&mut self, name: &str, value: &str) {
        let line = format!("{name}={value}");
        let assigns = |text: &str| text.split_once('=').is_some_and(|(key, _)| key.trim() == name);
        let mut lines: Vec<&str> = self.text.lines().collect();
        let place = lines
            .iter()
            .rposition(|text| assigns(text))
            .or_else(|| lines.iter().position(|text| text.strip_prefix("# ").is_some_and(assigns)));
        match place {
            Some(index) => lines[index] = &line,
            None => lines.push(&line),
        }
        self.text = lines.join("\n") + "\n";
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.text
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.trim(), value.trim().trim_matches(['"', '\''])))
    }

    pub(super) fn version(&self) -> io::Result<&str> {
        self.get("CHUNK_VERSION")
            .ok_or_else(|| io::Error::other(format!("{} sets no CHUNK_VERSION", self.path.display())))
    }

    pub(super) fn profiles(&self) -> impl Iterator<Item = &str> {
        self.get("COMPOSE_PROFILES").unwrap_or_default().split(',').map(str::trim)
    }

    /// The serving gateway's service and the other one.
    pub(super) fn gateways(&self) -> io::Result<(&'static str, &'static str)> {
        let [a, b] = GATEWAYS;
        match GATEWAYS.map(|gateway| self.profiles().any(|profile| profile == gateway)) {
            [true, false] => Ok((a, b)),
            [false, true] => Ok((b, a)),
            _ => Err(io::Error::other(format!(
                "COMPOSE_PROFILES in {} must name one of {a} and {b}, the gateway that is serving",
                self.path.display()
            ))),
        }
    }

    /// Makes `gateway` the one Compose runs.
    pub(super) fn serve_with(&mut self, gateway: &str) {
        let others = self.profiles().filter(|profile| !profile.is_empty() && !GATEWAYS.contains(profile));
        let profiles = [gateway].into_iter().chain(others).collect::<Vec<_>>().join(",");
        self.set("COMPOSE_PROFILES", &profiles);
    }
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn hex<const N: usize>(bytes: [u8; N]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").expect("writing to String cannot fail");
        text
    })
}
