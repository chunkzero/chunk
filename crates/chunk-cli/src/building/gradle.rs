use std::{ffi::OsString, fs, io, path::Path, process::Stdio};

use process_wrap::tokio::CommandWrap;
use tokio_util::sync::CancellationToken;

use super::BuildMode;
use super::progress::Progress;

/// Captures `chunkArtifacts` output, forwarding it to an optional progress observer.
pub(super) async fn run(
    project: &Path,
    executable: &Path,
    mode: BuildMode,
    frozen: bool,
    stop: &CancellationToken,
    progress: &Progress,
) -> io::Result<()> {
    super::cancelled(stop)?;
    let wrapper = project.join(if cfg!(windows) { "gradlew.bat" } else { "gradlew" });
    if !fs::metadata(&wrapper).is_ok_and(|metadata| metadata.is_file()) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("project Gradle wrapper missing: {}", wrapper.display()),
        ));
    }
    let mut property = OsString::from("-Pchunk.executable=");
    property.push(executable);
    let command = CommandWrap::with_new(&wrapper, |command| {
        chunk_service::withhold_platform_env(command.as_std_mut());
        if frozen {
            command.env("CHUNK_FROZEN", "true");
        }
        command
            .current_dir(project)
            .arg("chunkArtifacts")
            .args(match mode {
                BuildMode::Release => &["--no-daemon"][..],
                BuildMode::Dev => &["-Dorg.gradle.daemon.idletimeout=900000"],
            })
            .arg("--console=plain")
            .arg(property)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    });
    super::process::run("Gradle chunkArtifacts", command, stop, progress).await
}
