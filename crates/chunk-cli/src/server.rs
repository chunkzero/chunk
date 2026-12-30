//! Installs and upgrades a self-hosted platform on this machine: the Compose bundle in `deploy/compose`, at this CLI's
//! own version.

use std::{
    fs, io,
    path::PathBuf,
};

use clap::{Args, Subcommand};
use semver::Version;

use crate::RELEASE_VERSION;

mod engine;
mod settings;

use engine::Engine;
use settings::Settings;

const COMPOSE: &str = include_str!("../../../deploy/compose/compose.yaml");

/// The Compose services that take turns at being the gateway. Each has a profile of the same name, and only the serving
/// one's is on, so `docker compose up` leaves a retiring gateway alone.
const GATEWAYS: [&str; 2] = ["gateway-a", "gateway-b"];

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Install and start a platform on this machine with Docker or Podman.
    Install(Install),
    /// Upgrade the platform on this machine to this CLI's version, keeping its players connected.
    Upgrade(Upgrade),
}

#[derive(Args)]
struct Location {
    /// Where the install's settings live [default: ~/.local/share/chunk/server].
    #[arg(long)]
    directory: Option<PathBuf>,
}

#[derive(Args)]
pub(crate) struct Install {
    #[command(flatten)]
    location: Location,
    /// The domain to serve the dashboard and API at over HTTPS, below which environments get their hostnames. Without
    /// one, only this machine can use the install.
    #[arg(long, value_parser = domain)]
    domain: Option<String>,
    /// The port players connect to.
    #[arg(long, default_value_t = 25565)]
    player_port: u16,
    /// Where to get the images from; `localhost` runs ones built from a checkout.
    #[arg(long, default_value = "ghcr.io/chunkzero")]
    image_registry: String,
}

#[derive(Args)]
pub(crate) struct Upgrade {
    #[command(flatten)]
    location: Location,
    /// Move players off the previous gateway now, instead of as they change servers over the next hours.
    #[arg(long)]
    now: bool,
}

impl Location {
    fn resolve(self) -> io::Result<PathBuf> {
        match self.directory {
            Some(directory) => std::path::absolute(directory),
            None => Ok(dirs::data_local_dir()
                .ok_or_else(|| io::Error::other("cannot locate your data directory; pass --directory"))?
                .join("chunk/server")),
        }
    }
}

pub(crate) async fn run(command: Command) -> io::Result<()> {
    match command {
        Command::Install(options) => install(options).await,
        Command::Upgrade(options) => upgrade(options).await,
    }
}

async fn install(options: Install) -> io::Result<()> {
    let engine = Engine::detect().await?;
    let directory = options.location.resolve()?;
    let path = directory.join(".env");
    // A failed install leaves its settings, whose secrets the database may already hold, for the next attempt.
    let settings = if path.exists() {
        let settings = Settings::load(&path)?;
        let version = settings.version()?;
        if version != RELEASE_VERSION {
            return Err(io::Error::other(format!(
                "{} already holds an install of chunk {version}; run `chunk server upgrade`.",
                directory.display()
            )));
        }
        cliclack::log::info(format!("Using the settings in {}", path.display()))?;
        settings
    } else {
        let (socket, group) = engine.socket().await?;
        let mut settings = Settings::generate(&path)?;
        settings.set("CHUNK_VERSION", RELEASE_VERSION);
        settings.set("CHUNK_IMAGE_REGISTRY", &options.image_registry);
        settings.set("CHUNK_ENGINE_SOCKET", &socket);
        settings.set("CHUNK_ENGINE_GID", &group.to_string());
        settings.set("CHUNK_PLAYER_PORT", &options.player_port.to_string());
        let mut profiles = GATEWAYS[0].to_owned();
        if let Some(domain) = &options.domain {
            profiles.push_str(",https");
            settings.set("CHUNK_DOMAIN", domain);
            settings.set("CHUNK_PUBLIC_URL", &format!("https://{domain}"));
            settings.set("CHUNK_GATEWAY_DOMAIN", domain);
        }
        settings.set("COMPOSE_PROFILES", &profiles);
        fs::create_dir_all(&directory)?;
        settings.save()?;
        settings
    };
    fs::write(directory.join("compose.yaml"), COMPOSE)?;
    pull(&engine, &settings).await?;
    cliclack::log::step("Starting chunk")?;
    engine.compose(&directory, &settings, &["up", "-d", "--wait"]).await?;

    let url = settings.get("CHUNK_PUBLIC_URL").unwrap_or("http://localhost:8080");
    cliclack::log::success(format!("chunk {RELEASE_VERSION} is running at {url}"))?;
    if let Some(domain) = settings.get("CHUNK_DOMAIN") {
        cliclack::log::info(format!(
            "Point {domain} and *.{domain} at this machine, and let ports 80, 443 and {} through its firewall.",
            settings.get("CHUNK_PLAYER_PORT").unwrap_or("25565")
        ))?;
    }
    cliclack::log::info(format!(
        "Next:\n  chunk auth login --url {url}\n\nSign in with CHUNK_OPERATOR_TOKEN from {0}. Keep a copy of {0} somewhere \
         safe: backups can't be read without it.",
        path.display()
    ))
}

async fn upgrade(options: Upgrade) -> io::Result<()> {
    let engine = Engine::detect().await?;
    let directory = options.location.resolve()?;
    let path = directory.join(".env");
    if !path.exists() {
        return Err(io::Error::other(format!(
            "{} holds no install; run `chunk server install`, or pass its --directory.",
            directory.display()
        )));
    }
    let mut settings = Settings::load(&path)?;
    let from = settings.version()?.to_owned();
    refuse_downgrade(&from, RELEASE_VERSION)?;
    let (serving, spare) = settings.gateways()?;

    // Only two gateways fit, so one still emptying from the previous upgrade has to finish first.
    let replace_gateway =
        engine.gateway_version(&directory, &settings, serving).await?.as_deref() != Some(RELEASE_VERSION);
    let retiring = engine.gateway_version(&directory, &settings, spare).await?.is_some();
    if retiring && options.now {
        cliclack::log::step("Moving players off the previous gateway")?;
        engine.finish_retiring(&directory, &settings, spare).await?;
    } else if retiring && replace_gateway {
        return Err(io::Error::other(
            "Players are still leaving the gateway the last upgrade replaced. Try again later, or pass --now to move them \
             at once.",
        ));
    }

    if from != RELEASE_VERSION {
        settings.set("CHUNK_VERSION", RELEASE_VERSION);
        pull(&engine, &settings).await?;
        cliclack::log::step("Backing up the database")?;
        let backup =
            format!("pg_dump -Fc -f /backups/.partial && mv /backups/.partial /backups/before-{RELEASE_VERSION}.dump");
        engine.compose(&directory, &settings, &["exec", "-T", "backup", "sh", "-c", &backup]).await?;
    }
    // Saved before anything runs the new version, which may migrate the database, so nothing starts the old one again.
    fs::write(directory.join("compose.yaml"), COMPOSE)?;
    settings.save()?;

    cliclack::log::step("Upgrading management")?;
    let mut up = vec!["up", "-d", "--wait", "postgres", "backup", "management", "player-port"];
    if settings.profiles().any(|profile| profile == "https") {
        up.push("https");
    }
    engine.compose(&directory, &settings, &up).await?;

    if replace_gateway {
        cliclack::log::step("Starting the new gateway")?;
        settings.serve_with(spare);
        engine.compose(&directory, &settings, &["up", "-d", "--wait", "--no-deps", spare]).await?;
        settings.save()?;
        engine.retire(&directory, &settings, serving).await?;
        if options.now {
            cliclack::log::step("Moving players off the previous gateway")?;
            engine.finish_retiring(&directory, &settings, serving).await?;
        }
    }
    cliclack::log::success(format!("Upgraded chunk {from} to {RELEASE_VERSION}"))?;
    if replace_gateway && !options.now {
        cliclack::log::info(
            "Players move to the new gateway as they change servers. To move the rest now, run `chunk server upgrade --now`.",
        )?;
    }
    Ok(())
}

/// Fetches chunk's images before anything stops, including those management starts machines from.
async fn pull(engine: &Engine, settings: &Settings) -> io::Result<()> {
    let registry = settings.get("CHUNK_IMAGE_REGISTRY").unwrap_or("ghcr.io/chunkzero");
    if registry == "localhost" {
        return Ok(());
    }
    cliclack::log::step(format!("Downloading chunk {RELEASE_VERSION}"))?;
    for (name, suffix) in
        [("chunk-management", ""), ("chunk-gateway", ""), ("chunk-environment", ""), ("chunk-jvm", "-java25")]
    {
        engine.run(&["pull", "--quiet", &format!("{registry}/{name}:{RELEASE_VERSION}{suffix}")]).await?;
    }
    Ok(())
}

/// Stored data only migrates forward.
fn refuse_downgrade(from: &str, to: &str) -> io::Result<()> {
    let parse =
        |version| Version::parse(version).map_err(|error| io::Error::other(format!("version {version}: {error}")));
    if parse(from)? > parse(to)? {
        return Err(io::Error::other(format!(
            "The install runs chunk {from}, which is newer than this CLI ({to}). Update the CLI first."
        )));
    }
    Ok(())
}

fn domain(value: &str) -> Result<String, String> {
    let label = |label: &str| {
        (1..=63).contains(&label.len())
            && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    if value.len() <= 253 && value.contains('.') && value.split('.').all(label) {
        Ok(value.to_ascii_lowercase())
    } else {
        Err("expected a domain name, such as chunk.example.com".into())
    }
}

#[cfg(test)]
mod tests;
