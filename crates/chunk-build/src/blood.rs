//! The Blood side of a project: its apps are packages of a Blood workspace at the project's root, and everything of
//! Chunk's and bloodyhell's they depend on is written to `.chunk/blood`.

use std::{collections::BTreeMap, ffi::OsString, fs, io, path::Path};

use crate::{
    codegen,
    project::{AppMetadata, inspect_inventory},
    publication::{Files, collect},
    scriptc::Toolchain,
    sdk::write_changed,
};

/// The Blood release that Chunk's packages and bloodyhell are written for.
pub const TOOLCHAIN: &str = "0.0.25";
/// Where bloodyhell comes from, and the commit Chunk is tested with.
pub const BLOODYHELL: (&str, &str) =
    ("https://github.com/chunkzero/bloodyhell.git", "8ba9517b0fc686910a9363242500130de43cb74c");

const PACKAGES: &[(&str, &str)] = &[
    ("chunk/package.blood", include_str!("../../../blood/chunk/package.blood")),
    ("chunk/calls.blood", include_str!("../../../blood/chunk/calls.blood")),
    ("chunk/game.blood", include_str!("../../../blood/chunk/game.blood")),
    ("chunk/launch.blood", include_str!("../../../blood/chunk/launch.blood")),
    ("chunk/link.blood", include_str!("../../../blood/chunk/link.blood")),
    ("chunk/methods.blood", include_str!("../../../blood/chunk/methods.blood")),
    ("chunk/rooms.blood", include_str!("../../../blood/chunk/rooms.blood")),
    ("chunk/route.blood", include_str!("../../../blood/chunk/route.blood")),
    ("chunk/run.blood", include_str!("../../../blood/chunk/run.blood")),
    ("chunk/watches.blood", include_str!("../../../blood/chunk/watches.blood")),
    ("chunk/wire.blood", include_str!("../../../blood/chunk/wire.blood")),
    ("sync/package.blood", include_str!("../../../blood/sync/package.blood")),
    (
        "sync/chunk/minecraft/v1/gateway.pb.blood",
        include_str!("../../../blood/sync/chunk/minecraft/v1/gateway.pb.blood"),
    ),
    ("sync/chunk/sync/v1/core.grpc.blood", include_str!("../../../blood/sync/chunk/sync/v1/core.grpc.blood")),
    ("sync/chunk/sync/v1/core.pb.blood", include_str!("../../../blood/sync/chunk/sync/v1/core.pb.blood")),
    ("sync/chunk/sync/v1/gateway.pb.blood", include_str!("../../../blood/sync/chunk/sync/v1/gateway.pb.blood")),
    ("sync/chunk/sync/v1/jvm.pb.blood", include_str!("../../../blood/sync/chunk/sync/v1/jvm.pb.blood")),
];

/// The entry `blood build` compiles for `app`.
#[must_use]
pub fn entry(app: &AppMetadata) -> String {
    format!("chunk_{}.main", app.id)
}

/// Writes `.chunk/blood` of the project at `root` for the backend `contract` describes, with the packages of the
/// `bloodyhell` checkout, and `workspace.blood` if there is none.
/// # Errors
/// Rejects a checkout whose generated code is missing, a workspace for another Blood release, contracts without Blood
/// bindings and filesystem failures.
pub fn materialize(root: &Path, contract: &Path, bloodyhell: &Path) -> io::Result<()> {
    let inventory = inspect_inventory(root)?;
    workspace(&root.join("workspace.blood"))?;
    let mut files = Files::new();
    let packages = bloodyhell.join("pkg");
    if !packages.join("java/wire/generated").is_dir() {
        return Err(io::Error::other(format!(
            "{} lacks its generated code; run `just gen` there",
            bloodyhell.display()
        )));
    }
    collect(&packages, "bloodyhell", &mut files)?;
    files.extend(PACKAGES.iter().map(|(name, source)| ((*name).to_owned(), source.as_bytes().to_vec())));
    for (name, source) in codegen::blood::generate(contract, &inventory)? {
        files.insert(format!("backend/{name}"), source.into_bytes());
    }
    for app in inventory.apps.iter().filter(|app| app.gradle_project.is_none()) {
        for (name, source) in launcher(&app.id) {
            files.insert(format!("apps/{}/{name}", app.id), source.into_bytes());
        }
    }
    let directory = root.join(".chunk/blood");
    remove_others(&directory, "", &files)?;
    for (name, bytes) in &files {
        write_changed(&directory.join(name), bytes)?;
    }
    Ok(())
}

/// The environment in which `blood build --target` can link for other platforms than this one, with `clang` as the
/// compiler and the Zig that `toolchain` has for backend code as the linker.
/// # Errors
/// Fails when the script that picks between them can't be written to the project at `root`.
pub fn release_compiler(
    root: &Path,
    toolchain: &Toolchain,
    clang: OsString,
) -> io::Result<[(&'static str, OsString); 5]> {
    let script = root.join(".chunk/build/blood-cc.sh");
    write_changed(&script, include_bytes!("blood/cc.sh"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    }
    Ok([
        ("BLOOD_CC", script.into()),
        ("CHUNK_CLANG", clang),
        ("CHUNK_ZIG", toolchain.path("zig/zig").into()),
        ("ZIG_GLOBAL_CACHE_DIR", toolchain.path("cache/zig").into()),
        ("ZIG_LOCAL_CACHE_DIR", toolchain.path("cache/zig-local").into()),
    ])
}

fn workspace(path: &Path) -> io::Result<()> {
    let source = include_str!("blood/workspace.blood").replace("TOOLCHAIN", TOOLCHAIN);
    match fs::read_to_string(path) {
        Ok(existing) if existing.contains(&format!("\"{TOOLCHAIN}\"")) => Ok(()),
        Ok(_) => Err(io::Error::other(format!(
            "{} has to name the Blood release this chunk uses: toolchain: \"{TOOLCHAIN}\"",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => write_changed(path, source.as_bytes()),
        Err(error) => Err(error),
    }
}

/// The package whose `main` runs the sessions of the app `id`.
fn launcher(id: &str) -> [(&'static str, String); 2] {
    [
        ("package.blood", include_str!("blood/launcher.package.blood").replace("APP", id)),
        (
            "main.blood",
            include_str!("blood/launcher.blood")
                .replace("APP", id)
                .replace("BINDINGS", &codegen::blood::namespace_name(&format!("apps/{id}"))),
        ),
    ]
}

/// Removes what an earlier build wrote and this one doesn't, because Blood compiles every file it finds.
fn remove_others(directory: &Path, prefix: &str, files: &BTreeMap<String, Vec<u8>>) -> io::Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if !entry.file_type()?.is_dir() {
            if !files.contains_key(&name) {
                fs::remove_file(entry.path())?;
            }
        } else if files
            .range(format!("{name}/")..)
            .next()
            .is_some_and(|(file, _)| file.starts_with(&format!("{name}/")))
        {
            remove_others(&entry.path(), &format!("{name}/"), files)?;
        } else {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}
