use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    process::Stdio,
};

use chunk_build::{blood, project::AppMetadata};
use process_wrap::tokio::CommandWrap;
use tokio_util::sync::CancellationToken;

use super::BuildMode;
use super::progress::Progress;

/// Names a bloodyhell checkout to build with instead of the pinned one, for working on both.
const CHECKOUT: &str = "CHUNK_BLOODYHELL";

/// Builds each of `apps`, Blood packages of the project at `root`, and returns their executables by app ID.
pub(super) async fn run(
    root: &Path,
    backend: &Path,
    apps: &[&AppMetadata],
    mode: BuildMode,
    stop: &CancellationToken,
    progress: &Progress,
) -> io::Result<BTreeMap<String, PathBuf>> {
    let bloodyhell = match std::env::var_os(CHECKOUT) {
        Some(checkout) => PathBuf::from(checkout),
        None => fetch(stop, progress).await?,
    };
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
    let mut executables = BTreeMap::new();
    // One at a time: a build ends any other in the same workspace.
    for app in apps {
        let (entry, executable) = (blood::entry(app), output.join(&app.id));
        let kind = if mode == BuildMode::Release { "--release" } else { "--dev" };
        let arguments = ["build".as_ref(), entry.as_ref(), kind.as_ref(), "-o".as_ref(), executable.as_os_str()];
        super::process::run(&format!("blood build {entry}"), command(root, compiler(), arguments), stop, progress)
            .await?;
        executables.insert(app.id.clone(), executable);
    }
    Ok(executables)
}

/// The `blood` in PATH, or where its installer puts it. It runs the release `workspace.blood` names.
fn compiler() -> PathBuf {
    let installed = std::env::var_os("HOME").map(|home| Path::new(&home).join(".blood/bin/blood"));
    let in_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|directory| directory.join("blood").is_file()));
    installed.filter(|blood| !in_path && blood.is_file()).unwrap_or_else(|| "blood".into())
}

/// The pinned bloodyhell in the user's cache. Its generated code comes from Minecraft's own data, so it can't be
/// downloaded with the rest and is made here, once.
async fn fetch(stop: &CancellationToken, progress: &Progress) -> io::Result<PathBuf> {
    let (repository, commit) = blood::BLOODYHELL;
    let cache = dirs::cache_dir()
        .ok_or_else(|| io::Error::other("no cache directory for bloodyhell"))?
        .join("chunk/bloodyhell");
    let checkout = cache.join(commit);
    if checkout.is_dir() {
        return Ok(checkout);
    }
    std::fs::create_dir_all(&cache)?;
    let staging = tempfile::Builder::new().prefix(".fetch-").tempdir_in(&cache)?;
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
    if let Err(error) = std::fs::rename(staging.path(), &checkout)
        && !checkout.is_dir()
    {
        return Err(error);
    }
    Ok(checkout)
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
