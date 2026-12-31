//! Developer commands for the chunk platform.
use clap::{Parser, Subcommand};
use std::{io, path::PathBuf, process::ExitCode};
mod building;
mod cleaning;
mod core;
mod creation;
mod generation;
mod local;
mod migration;
mod nodes;
mod platform;
mod players;
#[cfg(target_os = "linux")]
mod server;

/// Compiling a backend allocates and frees hundreds of megabytes, most of which glibc keeps. jemalloc's background
/// threads return it. Only x86-64 has one page size: on Arm, jemalloc aborts when the kernel's pages are larger than the
/// build machine's.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

// Release builds set the full version, e.g. `0.1.0-nightly.20261004120000.g0123456789ab`; created projects pin the JVM
// libraries published with it.
const RELEASE_VERSION: &str = match option_env!("CHUNK_RELEASE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

#[derive(Parser)]
#[command(name = "chunk", version = RELEASE_VERSION, about = "Build and run Minecraft apps")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Create a Java or Kotlin project using the installed SDK.
    Create(creation::Options),
    /// Run the local dev server.
    #[command(visible_alias = "local")]
    Dev(Box<local::Options>),
    /// Build the backend and apps into one portable release archive.
    Build(building::Options),
    /// Delete build output and local dev state, keeping local backend data unless --data is set.
    Clean(cleaning::Options),
    /// Compile the backend and generate explicitly selected client sources.
    Gen(generation::Options),
    /// Inspect project and app manifests as JSON without building.
    Inspect {
        #[arg(default_value = ".")]
        project: PathBuf,
    },
    /// Generate the schema-aware TypeScript SDK for your editor.
    Codegen {
        #[arg(default_value = ".")]
        project: PathBuf,
    },
    /// Write and check schema migrations in server/migrations.
    Migrate(migration::Options),
    #[command(flatten)]
    Platform(platform::Command),
    /// Install or upgrade a self-hosted platform on this machine.
    #[cfg(target_os = "linux")]
    #[command(subcommand)]
    Server(server::Command),
    /// Move players or drain runtimes.
    Players(players::Options),
    /// Inspect nodes and request shutdown.
    Nodes(nodes::Options),
}
#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let inspection = matches!(&cli.command, Command::Inspect { .. });
    if !inspection && !matches!(&cli.command, Command::Dev(_)) {
        chunk_service::logging();
    }
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::Interrupted => ExitCode::from(130),
        Err(error) => {
            if inspection {
                eprintln!("{error}");
            } else {
                let _ = cliclack::outro_cancel(error);
            }
            ExitCode::FAILURE
        }
    }
}
async fn run(cli: Cli) -> io::Result<()> {
    match cli.command {
        Command::Create(options) => creation::run(&options),
        Command::Dev(options) => local::run(*options).await,
        Command::Build(options) => building::run(options).await,
        Command::Clean(options) => cleaning::run(&options),
        Command::Gen(options) => {
            tokio::task::spawn_blocking(move || generation::run(options)).await.map_err(io::Error::other)?
        }
        Command::Inspect { project } => {
            let metadata = chunk_build::project::inspect(&project)?;
            let stdout = io::stdout();
            let mut output = stdout.lock();
            serde_json::to_writer_pretty(&mut output, &metadata).map_err(io::Error::other)?;
            io::Write::write_all(&mut output, b"\n")
        }
        Command::Codegen { project } => tokio::task::spawn_blocking(move || {
            chunk_build::generate_sdk(&project)?;
            cliclack::log::success(format!("Generated SDK → {}", project.join(".chunk").display()))
        })
        .await
        .map_err(io::Error::other)?,
        Command::Migrate(options) => {
            tokio::task::spawn_blocking(move || migration::run(options)).await.map_err(io::Error::other)?
        }
        Command::Platform(command) => platform::run(command).await,
        #[cfg(target_os = "linux")]
        Command::Server(command) => server::run(command).await,
        Command::Players(options) => players::run(options).await,
        Command::Nodes(options) => nodes::run(options).await,
    }
}

#[cfg(test)]
mod tests;
