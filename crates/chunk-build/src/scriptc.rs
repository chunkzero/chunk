//! Compiles a project's TypeScript backend into one WebAssembly module with scriptc, for chunk-wasm.

mod imports;
mod toolchain;

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::json;
pub use toolchain::Toolchain;

/// Compiles `entry`, a TypeScript module inside `project`, into a WebAssembly reactor that implements chunk-wasm's ABI.
///
/// The entry exports `invoke(): number`, which becomes `chunk_invoke`, and declares the host imports it uses:
///
/// ```ts
/// declare function call(op: string, request: string, response: Uint8Array): number;
/// declare function read(out: Uint8Array): number;
/// declare function output(body: string): number;
/// ```
///
/// Type-checking uses the same TypeScript compiler as backend compilation. Run this on a blocking thread in async
/// callers.
///
/// # Errors
///
/// Returns scriptc's diagnostics, one per line, as `path(line,column): error code: message` with project-relative
/// paths, or why scriptc couldn't run.
pub fn compile(toolchain: &Toolchain, project: &Path, entry: &Path) -> io::Result<Vec<u8>> {
    let project = project.canonicalize()?;
    let entry = project.join(entry).canonicalize()?;
    if !entry.starts_with(&project) {
        return Err(io::Error::other(format!("{} is outside the project", entry.display())));
    }
    let staging = tempfile::Builder::new().prefix("chunk-scriptc-").tempdir()?;
    let path = |name| staging.path().join(name);
    write_json(
        &path("toolchain.json"),
        &json!({
            "schema": "scriptc.native-toolchain.v1",
            "compiler_version": toolchain::VERSION,
            "target": toolchain.target,
            "ts7": crate::compiler::typescript()?,
            "llvm_package": toolchain.path("llvm"),
            "runtime_pack": toolchain.path("runtime-wasm32-wasi"),
            "declarations": toolchain.path("declarations"),
            "linker": "zig",
            "linker_args": [],
            "dsymutil": "unused",
        }),
    )?;
    write_json(
        &path("profile.json"),
        &json!({
            "profile_format": 1,
            "name": "chunk",
            "entry": entry,
            "emission": "llvm",
            "abi": {
                "prefix": "chunk_",
                "init_symbol": "chunk_init",
                "sink_register_symbol": "chunk_sink",
                "callback_register_symbol": "chunk_callback",
            },
            "callbacks": [
                { "name": "call", "params": ["string", "string", "bytes"], "returns": "f64" },
                { "name": "read", "params": ["bytes"], "returns": "f64" },
                { "name": "output", "params": ["string"], "returns": "f64" },
            ],
            "exports": [{ "export": "invoke", "symbol": "chunk_invoke", "params": [], "returns": "f64" }],
        }),
    )?;
    let cache = toolchain.path("cache");
    let mut command = Command::new(toolchain.path("scriptc"));
    command
        .args(["build", "--lib", "--profile"])
        .arg(path("profile.json"))
        .arg("-o")
        .arg(path("module.wasm"))
        .current_dir(&project)
        .env_clear()
        .env("PATH", toolchain.path("zig"))
        .env("SCRIPTC_TOOLCHAIN", path("toolchain.json"))
        .env("SCRIPTC_CHECKER", "tsgo")
        .env("SCRIPTC_TARGET", "wasm32-wasi")
        .env("SCRIPTC_RUNTIME_PACK", toolchain.path("runtime-wasm32-wasi"))
        .env("SCRIPTC_CACHE_DIR", cache.join("build"))
        .env("SCRIPTC_STATE_DIR", cache.join("state"))
        .env("SCRIPTC_CHECKER_SERVER", "0")
        .env("SCRIPTC_CODEGEN_SERVER", "0")
        .env("ZIG_GLOBAL_CACHE_DIR", cache.join("zig"))
        .env("ZIG_LOCAL_CACHE_DIR", cache.join("zig-local"));
    for name in ["HOME", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let result = command.output()?;
    if !result.status.success() {
        let text = format!("{}{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        return Err(io::Error::other(diagnostics(&text, &project)));
    }
    imports::into_chunk_namespace(&fs::read(path("module.wasm"))?)
}

fn write_json(path: &PathBuf, value: &serde_json::Value) -> io::Result<()> {
    fs::write(path, serde_json::to_vec(value).map_err(io::Error::other)?)
}

/// Rewrites scriptc's rendered diagnostics (`/abs/path:line:column - error code: message` and a code frame) as
/// TypeScript's plain `path(line,column): error code: message` lines. Other output is kept as it is.
fn diagnostics(text: &str, project: &Path) -> String {
    let headers: Vec<_> = text
        .lines()
        .filter_map(|line| {
            let (location, message) = line.split_once(" - ")?;
            let (severity, _) = message.split_once(' ')?;
            if !matches!(severity, "error" | "warning") {
                return None;
            }
            let (location, column) = location.rsplit_once(':')?;
            let (file, line) = location.rsplit_once(':')?;
            line.parse::<u32>().ok().zip(column.parse::<u32>().ok())?;
            let file = Path::new(file).strip_prefix(project).map_or_else(|_| file.into(), Path::to_string_lossy);
            Some(format!("{file}({line},{column}): {message}"))
        })
        .collect();
    if headers.is_empty() { text.trim().to_owned() } else { headers.join("\n") }
}

#[cfg(test)]
mod tests;
