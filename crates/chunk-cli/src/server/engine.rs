//! Docker or Podman, called through its command line.

use std::{
    io,
    os::unix::fs::MetadataExt as _,
    path::Path,
    process::{Output, Stdio},
};

use tokio::process::Command;

use super::settings::Settings;

pub(super) struct Engine {
    program: &'static str,
}

impl Engine {
    /// Docker when it works here, or else Podman, with Compose.
    pub(super) async fn detect() -> io::Result<Self> {
        let mut problems = Vec::new();
        for program in ["docker", "podman"] {
            let engine = Self { program };
            let checked = match engine.output(&["info"]).await {
                Ok(_) => engine.output(&["compose", "version"]).await,
                Err(error) => Err(error),
            };
            match checked {
                Ok(_) => return Ok(engine),
                Err(error) => problems.push(error.to_string()),
            }
        }
        Err(io::Error::other(format!(
            "chunk runs on Docker or Podman, with Docker Compose. Neither works here:\n{}",
            problems.join("\n")
        )))
    }

    /// The engine's socket, and the group that may use it inside a container.
    pub(super) async fn socket(&self) -> io::Result<(String, u32)> {
        let (address, rootless) = if self.program == "docker" {
            let host = self.output(&["context", "inspect", "--format", "{{.Endpoints.docker.Host}}"]).await?;
            let security = self.output(&["info", "--format", "{{.SecurityOptions}}"]).await?;
            (host, security.contains("rootless"))
        } else {
            let info =
                self.output(&["info", "--format", "{{.Host.RemoteSocket.Path}} {{.Host.Security.Rootless}}"]).await?;
            let (path, rootless) = info.split_once(' ').unwrap_or((&info, "false"));
            (path.to_owned(), rootless == "true")
        };
        let path = address.strip_prefix("unix://").unwrap_or(&address);
        let metadata = std::fs::metadata(path).map_err(|error| {
            let hint = match (self.program, rootless) {
                ("docker", _) => "chunk needs a Docker engine on this machine",
                (_, true) => "enable it with `systemctl --user enable --now podman.socket`",
                (_, false) => "enable it with `systemctl enable --now podman.socket`",
            };
            io::Error::other(format!("cannot use the engine's socket at {path}: {error}; {hint}"))
        })?;
        // A rootless engine maps its user, who owns the socket, to root in containers.
        Ok((path.to_owned(), if rootless { 0 } else { metadata.gid() }))
    }

    /// Runs Compose in `directory`, where it reads `compose.yaml` and the operator's `compose.override.yaml`.
    pub(super) async fn compose(&self, directory: &Path, settings: &Settings, arguments: &[&str]) -> io::Result<()> {
        let status = self.compose_command(directory, settings, arguments).stdin(Stdio::null()).status().await?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "`{} compose {}` failed ({status})",
                self.program,
                arguments.join(" ")
            )));
        }
        Ok(())
    }

    pub(super) async fn run(&self, arguments: &[&str]) -> io::Result<()> {
        self.output(arguments).await.map(drop)
    }

    /// The version `gateway` runs, or none when it isn't running.
    pub(super) async fn gateway_version(
        &self,
        directory: &Path,
        settings: &Settings,
        gateway: &str,
    ) -> io::Result<Option<String>> {
        let Some(container) = self.container(directory, settings, gateway).await? else { return Ok(None) };
        let image = self.output(&["inspect", "--format", "{{.Config.Image}}", &container]).await?;
        Ok(image.rsplit_once(':').map(|(_, version)| version.to_owned()))
    }

    /// Asks `gateway` to stop once its players have left, without the engine starting it again.
    pub(super) async fn retire(&self, directory: &Path, settings: &Settings, gateway: &str) -> io::Result<()> {
        let Some(container) = self.container(directory, settings, gateway).await? else { return Ok(()) };
        self.run(&["update", "--restart=no", &container]).await?;
        self.run(&["kill", "--signal=TERM", &container]).await
    }

    /// Has a retiring `gateway` move its remaining players now, and waits until it has stopped.
    pub(super) async fn finish_retiring(&self, directory: &Path, settings: &Settings, gateway: &str) -> io::Result<()> {
        let Some(container) = self.container(directory, settings, gateway).await? else { return Ok(()) };
        self.run(&["kill", "--signal=TERM", &container]).await?;
        self.run(&["wait", &container]).await
    }

    async fn container(&self, directory: &Path, settings: &Settings, service: &str) -> io::Result<Option<String>> {
        let arguments = ["--profile", service, "ps", "--quiet", "--status", "running", service];
        let output = self.compose_command(directory, settings, &arguments).output().await?;
        Ok(Some(checked("compose ps", &output)?).filter(|container| !container.is_empty()))
    }

    fn compose_command(&self, directory: &Path, settings: &Settings, arguments: &[&str]) -> Command {
        let mut command = Command::new(self.program);
        command.arg("compose").args(arguments).current_dir(directory);
        // Compose reads the file itself, but lets this shell's variables win over it.
        for (name, _) in settings.entries() {
            command.env_remove(name);
        }
        // An upgrade changes these before it saves them.
        for name in ["CHUNK_VERSION", "COMPOSE_PROFILES"] {
            command.env(name, settings.get(name).unwrap_or_default());
        }
        command
    }

    async fn output(&self, arguments: &[&str]) -> io::Result<String> {
        let output = Command::new(self.program)
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|error| io::Error::other(format!("{}: {error}", self.program)))?;
        checked(&format!("{} {}", self.program, arguments[0]), &output)
    }
}

fn checked(what: &str, output: &Output) -> io::Result<String> {
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("`{what}` failed: {}", detail.trim())));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
