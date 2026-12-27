use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Instant,
};

use chunk_build::{blood, project::AppMetadata, scriptc::Toolchain};
use process_wrap::tokio::CommandWrap;
use tokio_util::sync::CancellationToken;

use super::progress::{Event, Phase, Progress};

/// Names a bloodyhell checkout to build with instead of the pinned one, for working on both.
const CHECKOUT: &str = "CHUNK_BLOODYHELL";

/// Builds each of `apps`, Blood packages of the project at `root`, and returns their executables by app ID: optimized
/// for `target`, or quickly for this machine.
pub(super) async fn run(
    root: &Path,
    backend: &Path,
    bloodyhell: PathBuf,
    apps: &[&AppMetadata],
    target: Option<&str>,
    stop: &CancellationToken,
    progress: &Progress,
) -> io::Result<BTreeMap<String, PathBuf>> {
    let (project, contract) = (root.to_owned(), backend.join("contract.json"));
    tokio::task::spawn_blocking(move || blood::materialize(&project, &contract, &bloodyhell))
        .await
        .map_err(io::Error::other)??;
    if !root.join("package.lock").exists() {
        let lock = command(root, compiler(), ["pkg", "lock"]);
        super::process::run("blood pkg lock", lock, stop, progress).await?;
    }
    super::process::run("blood pkg fetch", command(root, compiler(), ["pkg", "fetch"]), stop, progress).await?;
    let output = root.join(".chunk/build/blood");
    std::fs::create_dir_all(&output)?;
    let linking = match target {
        Some(_) => {
            let toolchain = Toolchain::cached()?.ok_or_else(|| io::Error::other("scriptc's toolchain is missing"))?;
            let clang = std::env::var_os("BLOOD_CC").unwrap_or_else(|| "clang".into());
            Vec::from(blood::release_compiler(root, &toolchain, clang)?)
        }
        None => Vec::new(),
    };
    let mut executables = BTreeMap::new();
    // One at a time: a build ends any other in the same workspace.
    for app in apps {
        let entry = if target.is_some() { blood::entry(app) } else { blood::dev_entry(app) };
        let executable = output.join(&app.id);
        let mut arguments: Vec<&OsStr> = vec!["build".as_ref(), entry.as_ref(), "-o".as_ref(), executable.as_ref()];
        match target {
            Some(target) => arguments.extend(["--release", "--target", target].map(OsStr::new)),
            // What the libraries of `swap` need to work on the same state.
            None => arguments.extend(["--dev", "--export-rt"].map(OsStr::new)),
        }
        let mut build = command(root, compiler(), arguments);
        build.command_mut().envs(linking.iter().map(|(name, value)| (name, value)));
        super::process::run(&format!("blood build {entry}"), build, stop, progress).await?;
        executables.insert(app.id.clone(), executable);
    }
    Ok(executables)
}

/// Builds the changed code of `apps` as libraries, which their running processes of `deployment` switch to. Nothing but
/// the apps' own code may have changed since `run`.
pub(crate) async fn swap(
    root: &Path,
    deployment: &str,
    apps: &[&AppMetadata],
    stop: &CancellationToken,
    progress: &Progress,
) -> io::Result<()> {
    let number = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(io::Error::other)?;
    for app in apps {
        let libraries = blood::libraries(root, deployment).join(&app.id);
        std::fs::create_dir_all(&libraries)?;
        // Processes look for numbers, so they only see a finished one.
        let (entry, staged) = (blood::library_entry(app), libraries.join("next"));
        let arguments = ["build", &entry, "--dev", "--emit", "dylib", "-o"].map(OsStr::new);
        let build = command(root, compiler(), arguments.into_iter().chain([staged.as_os_str()]));
        super::process::run(&format!("blood build {entry}"), build, stop, progress).await?;
        std::fs::rename(&staged, libraries.join(number.as_millis().to_string()))?;
    }
    Ok(())
}

/// The `blood` in PATH, or where its installer puts it. It runs the release `workspace.blood` names.
fn compiler() -> PathBuf {
    let installed = std::env::var_os("HOME").map(|home| Path::new(&home).join(".blood/bin/blood"));
    let in_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|directory| directory.join("blood").is_file()));
    installed.filter(|blood| !in_path && blood.is_file()).unwrap_or_else(|| "blood".into())
}

/// The bloodyhell to build with.
pub(super) async fn bloodyhell(stop: &CancellationToken, progress: &Progress) -> io::Result<PathBuf> {
    if let Some(checkout) = std::env::var_os(CHECKOUT) {
        return Ok(checkout.into());
    }
    let cache = dirs::cache_dir()
        .ok_or_else(|| io::Error::other("no cache directory for bloodyhell"))?
        .join("chunk/bloodyhell");
    let checkout = cache.join(blood::BLOODYHELL.1);
    if !checkout.is_dir() {
        let started = Instant::now();
        progress.emit(Event::Started(Phase::Bloodyhell));
        fetch(&cache, &checkout, stop, progress).await?;
        progress.emit(Event::Finished(Phase::Bloodyhell, started.elapsed()));
    }
    Ok(checkout)
}

/// Makes the pinned bloodyhell in the user's cache. Its generated code comes from Minecraft's own data, so it can't be
/// downloaded with the rest and is made here, once.
async fn fetch(cache: &Path, checkout: &Path, stop: &CancellationToken, progress: &Progress) -> io::Result<()> {
    let (repository, commit) = blood::BLOODYHELL;
    std::fs::create_dir_all(cache)?;
    let staging = tempfile::Builder::new().prefix(".fetch-").tempdir_in(cache)?;
    let git = OsStr::new("git");
    for arguments in [
        &["init", "--quiet"][..],
        &["fetch", "--quiet", "--depth", "1", repository, commit],
        &["checkout", "--quiet", "FETCH_HEAD"],
    ] {
        super::process::run("fetching bloodyhell", command(staging.path(), git, arguments), stop, progress).await?;
    }
    let generate = command(staging.path(), OsStr::new("just"), ["gen"]);
    super::process::run("bloodyhell's `just gen`, which needs just and Java,", generate, stop, progress).await?;
    // Another process may have made it meanwhile; either is complete.
    if let Err(error) = std::fs::rename(staging.path(), checkout)
        && !checkout.is_dir()
    {
        return Err(error);
    }
    Ok(())
}

fn command(
    directory: &Path,
    program: impl AsRef<OsStr>,
    arguments: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> CommandWrap {
    CommandWrap::with_new(program, |command| {
        chunk_service::withhold_platform_env(command.as_std_mut());
        command
            .current_dir(directory)
            .env("BLOOD", compiler())
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    })
}
