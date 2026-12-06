use std::{
    fs, io,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use tsrs_core::{context::Context, tspath};
use tsrs_execute::{
    execute::command_line,
    tsc::{ExitStatus, ReadWriteCloser, System},
};
use tsrs_vfs::{FS, bundled, osvfs};

/// Type-checking recurses deeply, so it runs on a thread with a stack this large.
const STACK_SIZE: usize = 512 << 20;

/// The part of tsrs's command-line system that chunk needs: the real file system, no terminal, and the text it would
/// print collected for the caller.
struct Capture {
    fs: Arc<dyn FS>,
    library_path: String,
    directory: String,
    output: Mutex<String>,
    start: Instant,
}

impl System for Capture {
    fn fs(&self) -> Arc<dyn FS> {
        Arc::clone(&self.fs)
    }

    fn default_library_path(&self) -> &str {
        &self.library_path
    }

    fn get_current_directory(&self) -> &str {
        &self.directory
    }

    fn write(&self, text: &str) {
        self.output.lock().unwrap().push_str(text);
    }

    fn write_error(&self, text: &str) {
        self.write(text);
    }

    fn flush(&self) {}

    fn write_output_is_tty(&self) -> bool {
        false
    }

    fn get_environment_variable(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn spawn(&self, _: &[String], _: &str, _: Option<Box<dyn io::Write + Send>>) -> Result<ReadWriteCloser, String> {
        Err("tsrs content mappers are not supported".into())
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn since_start(&self) -> Duration {
        self.start.elapsed()
    }
}

fn system() -> io::Result<&'static Capture> {
    static SYSTEM: OnceLock<Capture> = OnceLock::new();
    if let Some(system) = SYSTEM.get() {
        return Ok(system);
    }
    let directory = tspath::normalize_path(&osvfs::getwd()?);
    Ok(SYSTEM.get_or_init(|| Capture {
        fs: Arc::new(bundled::wrap_fs(osvfs::fs())),
        library_path: bundled::lib_path(),
        directory,
        output: Mutex::new(String::new()),
        start: Instant::now(),
    }))
}

/// Type-checks `files`, resolving `#chunk` to `chunk` instead of through `package.json`.
pub(super) fn check(files: &[&Path], chunk: &Path, output: &Path) -> io::Result<()> {
    let config = output.join("tsconfig.json");
    fs::write(
        &config,
        serde_json::to_vec(&serde_json::json!({
            "compilerOptions": {
                "target": "ES2023", "module": "ESNext", "moduleResolution": "Bundler",
                "strict": true, "exactOptionalPropertyTypes": true, "noEmit": true, "allowImportingTsExtensions": true,
                "types": [], "lib": ["ES2023"], "paths": { "#chunk": [chunk] }
            },
            "files": files
        }))
        .map_err(io::Error::other)?,
    )?;
    check_project(&config)
}

/// Type-checks the project at `config`, returning the diagnostics as the error.
pub(super) fn check_project(config: &Path) -> io::Result<()> {
    // tsrs keeps process-wide state, so checks run one at a time and share one system.
    static RUN: Mutex<()> = Mutex::new(());
    let _run = RUN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let system = system()?;
    system.output.lock().unwrap().clear();
    let arguments = [
        "--pretty",
        "false",
        "--noEmit",
        "--project",
        config.to_str().ok_or_else(|| io::Error::other("tsconfig path is not UTF-8"))?,
    ]
    .map(String::from)
    .to_vec();
    let status = std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(move || command_line(&Context::background(), system, arguments).status)?
        .join()
        .map_err(|_| io::Error::other("the TypeScript type checker panicked"))?;
    let output = std::mem::take(&mut *system.output.lock().unwrap());
    if status == ExitStatus::Success { Ok(()) } else { Err(io::Error::other(output)) }
}
