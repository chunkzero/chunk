use std::{collections::BTreeMap, io, path::PathBuf, time::Instant};

use chunk_build::{JavaRuntime, Release, ReleaseInputs, assets::Store, project::ProjectMetadata};
use chunk_contract::AssetRevision;
use tokio_util::sync::CancellationToken;

pub(crate) mod blood;
mod gradle;
mod output;
mod process;
pub(crate) mod progress;

use progress::{Event, Phase, Progress};

#[derive(Clone, clap::Args)]
#[group(id = "build")]
pub(crate) struct Options {
    #[arg(default_value = ".")]
    pub project: PathBuf,
    /// Release output directory (defaults to PROJECT/dist).
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// Fail instead of recording additive schema changes in server/migrations/, for CI.
    #[arg(long)]
    pub frozen: bool,
    /// What the machines that run the release's Blood apps are. JVM apps run on either.
    #[arg(long, value_enum, default_value_t)]
    pub platform: Platform,
}

/// A platform to build Blood apps for.
#[derive(Clone, Copy, Default, clap::ValueEnum)]
pub(crate) enum Platform {
    #[default]
    #[value(name = "linux-x86_64")]
    X86_64,
    #[value(name = "linux-aarch64")]
    Aarch64,
}

impl Platform {
    /// Its name in a release, as [`chunk_contract::platform`] gives a machine's own.
    fn name(self) -> &'static str {
        match self {
            Self::X86_64 => "linux-x86_64",
            Self::Aarch64 => "linux-aarch64",
        }
    }

    /// Its name for Blood.
    fn target(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64-unknown-linux-gnu",
            Self::Aarch64 => "aarch64-unknown-linux-gnu",
        }
    }
}

pub(crate) struct Project {
    pub root: PathBuf,
    pub frozen: bool,
    /// What release builds make Blood apps for; `chunk dev` makes them for this machine.
    pub platform: Platform,
    pub metadata: ProjectMetadata,
    pub output: PathBuf,
}

/// How a build packages the project.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildMode {
    /// A portable archive; Gradle's JVM stops once the build finishes.
    Release,
    /// No archive, from a Gradle daemon that exits after 15 idle minutes.
    Dev,
}

pub(crate) struct Built {
    pub release: Release,
    /// The Java its JVM apps run on, if it has any.
    pub java: Option<JavaRuntime>,
    /// The asset revision built from the project's sources, written to `asset_store`.
    pub assets: AssetRevision,
    pub asset_store: PathBuf,
}

pub(crate) fn prepare(options: &Options) -> io::Result<Project> {
    let root = options.project.canonicalize()?;
    let output = crate::generation::destination(options.output.as_deref().unwrap_or(&root.join("dist")))?;
    for source in [root.join(".chunk"), root.join("server"), root.join("apps"), root.join("assets")] {
        let source = crate::generation::destination(&source)?;
        if output.starts_with(&source) || source.starts_with(&output) {
            return Err(io::Error::other("release output must be separate from project sources and build outputs"));
        }
    }
    Ok(Project { frozen: options.frozen, platform: options.platform, ..inspect(root, output)? })
}

/// Inspects the project at canonical `root`, whose releases publish into `output`.
pub(crate) fn inspect(root: PathBuf, output: PathBuf) -> io::Result<Project> {
    let metadata = chunk_build::project::inspect(&root)?;
    Ok(Project { root, frozen: false, platform: Platform::default(), metadata, output })
}

pub(crate) async fn run(options: Options) -> io::Result<()> {
    chunk_service::run(|stop| async move {
        let project = prepare(&options)?;
        cliclack::log::info("Building application release…")?;
        let built = execute(&project, BuildMode::Release, stop, Progress::downloads()).await?;
        warn_irreversible(&project.root.join(".chunk/build/backend/contract.json"))?;
        let release = built.release.archive.as_ref().unwrap_or(&built.release.directory);
        cliclack::log::success(format!(
            "Built → {}\nAssets → revision {} in {}",
            release.display(),
            built.assets.id(),
            built.asset_store.display()
        ))
    })
    .await
}

pub(crate) async fn execute(
    project: &Project,
    mode: BuildMode,
    stop: CancellationToken,
    progress: Progress,
) -> io::Result<Built> {
    cancelled(&stop)?;
    if chunk_build::scriptc::Toolchain::cached()?.is_none() {
        let started = Instant::now();
        progress.emit(Event::Started(Phase::Toolchain));
        tokio::task::spawn_blocking(chunk_build::scriptc::Toolchain::install).await.map_err(io::Error::other)??;
        progress.emit(Event::Finished(Phase::Toolchain, started.elapsed()));
        cancelled(&stop)?;
    }
    let started = Instant::now();
    progress.emit(Event::Started(Phase::Compile));
    let backend = project.root.join(".chunk/build/backend");
    let (jvm, blood): (Vec<_>, Vec<_>) = project.metadata.apps.iter().partition(|app| app.gradle_project.is_some());
    if jvm.is_empty() {
        let (root, backend, frozen) = (project.root.clone(), backend.clone(), project.frozen);
        tokio::task::spawn_blocking(move || chunk_build::compile_with(&root, &backend, frozen))
            .await
            .map_err(io::Error::other)??;
    } else {
        gradle::run(&project.root, &std::env::current_exe()?, mode, project.frozen, &stop, &progress).await?;
    }
    progress.emit(Event::Finished(Phase::Compile, started.elapsed()));
    let mut executables = BTreeMap::new();
    if !blood.is_empty() {
        cancelled(&stop)?;
        let bloodyhell = blood::bloodyhell(&stop, &progress).await?;
        let started = Instant::now();
        progress.emit(Event::Started(Phase::Blood));
        let target = (mode == BuildMode::Release).then(|| project.platform.target());
        executables = blood::run(&project.root, &backend, bloodyhell, &blood, target, &stop, &progress).await?;
        progress.emit(Event::Finished(Phase::Blood, started.elapsed()));
    }
    cancelled(&stop)?;
    let started = Instant::now();
    progress.emit(Event::Started(Phase::Release));
    let inputs = ReleaseInputs {
        project: project.root.clone(),
        backend,
        jvm_descriptor: (!jvm.is_empty()).then(|| project.root.join(".chunk/build/jvm/artifacts.json")),
        executables,
        platform: match mode {
            BuildMode::Release => project.platform.name().into(),
            BuildMode::Dev => chunk_contract::platform(),
        },
        archive: mode == BuildMode::Release,
    };
    let output = project.output.clone();
    let asset_store = match mode {
        BuildMode::Release => output.join("assets"),
        BuildMode::Dev => project.root.join(".chunk/local/assets"),
    };
    let built = tokio::task::spawn_blocking(move || {
        let java = match &inputs.jvm_descriptor {
            Some(path) => {
                let descriptor = chunk_build::read_jvm_descriptor(path).map_err(|error| {
                    io::Error::new(error.kind(), format!("Gradle JVM descriptor {}: {error}", path.display()))
                })?;
                Some(descriptor.java)
            }
            None => None,
        };
        let release = chunk_build::publish_release(&inputs, &output)?;
        let assets = chunk_build::assets::build_revision(&inputs.project, &Store::new(&asset_store))?;
        Ok::<_, io::Error>(Built { release, java, assets, asset_store })
    })
    .await
    .map_err(io::Error::other)??;
    cancelled(&stop)?;
    progress.emit(Event::Finished(Phase::Release, started.elapsed()));
    Ok(built)
}

/// Warns about expand migrations whose removed fields have no `back`, so older deployments see them frozen.
fn warn_irreversible(contract: &std::path::Path) -> io::Result<()> {
    #[derive(serde::Deserialize)]
    struct Contract {
        #[serde(default)]
        migrations: Vec<chunk_contract::Migration>,
    }
    let contract: Contract = serde_json::from_slice(&std::fs::read(contract)?).map_err(io::Error::other)?;
    for migration in &contract.migrations {
        for (table, change) in &migration.tables {
            if migration.kind == chunk_contract::MigrationKind::Expand && !change.back && !change.removed.is_empty() {
                cliclack::log::warning(format!(
                    "Migration {} has no back for {table}; older deployments see {} frozen until it's finished",
                    migration.id,
                    change.removed.join(", ")
                ))?;
            }
        }
    }
    Ok(())
}

pub(super) fn cancelled(stop: &CancellationToken) -> io::Result<()> {
    if stop.is_cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "build cancelled"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
