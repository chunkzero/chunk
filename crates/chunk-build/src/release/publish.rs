use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

use chunk_contract::{Program, SessionDeclaration};

use super::{
    Manifest, Metadata, archive, content_digest, descriptor, directory, jars, launcher, read_jvm_descriptor, verify,
};
use crate::{
    BackendMetadata, MachineProfile, project,
    publication::{self, Files, insert},
    read_limited,
};

/// Separate build outputs consumed by the complete release publisher.
pub struct ReleaseInputs {
    pub project: PathBuf,
    pub backend: PathBuf,
    /// What Gradle built, if the project has JVM apps.
    pub jvm_descriptor: Option<PathBuf>,
    /// The executable of each Blood app, by app ID.
    pub executables: BTreeMap<String, PathBuf>,
    /// What those run on, as [`chunk_contract::platform`] names it.
    pub platform: String,
    /// Also publish the portable `.tar.gz`; `chunk dev` runs releases from their directory alone.
    pub archive: bool,
}

pub struct Release {
    pub id: String,
    pub directory: PathBuf,
    pub archive: Option<PathBuf>,
    pub apps: Vec<chunk_contract::AppArtifact>,
}

/// Publishes one portable release directory and, when requested, its sibling gzip-compressed tar archive.
/// Identity covers normalized metadata and payloads, excluding derived IDs and the archive wrapper.
/// Apps with a descriptor classpath run from a launcher JAR over their thin JARs; others run their bundled JAR.
/// Repeated publication verifies existing bytes and never overwrites an immutable release.
/// Nothing is published unless the release passes [`verify_release`](super::verify_release)'s checks.
/// # Errors
/// Rejects inconsistent app/JAR identities, incompatible classpaths, invalid contracts, symlinks,
/// oversized inputs, nonportable paths and modified published content.
pub fn publish_release(inputs: &ReleaseInputs, dist: &Path) -> io::Result<Release> {
    let project = project::inspect_inventory(&inputs.project)?;
    let jvm = inputs.jvm_descriptor.as_deref().map(read_jvm_descriptor).transpose()?;
    let jars = jvm.as_ref().map_or(&[][..], |jvm| &jvm.apps);
    let descriptor_apps: BTreeMap<_, _> = jars.iter().map(|app| (app.id.as_str(), app)).collect();
    let discovered: BTreeSet<_> =
        project.apps.iter().filter(|app| app.gradle_project.is_some()).map(|app| app.id.as_str()).collect();
    if descriptor_apps.len() != jars.len() || descriptor_apps.keys().copied().collect::<BTreeSet<_>>() != discovered {
        return Err(io::Error::other("JVM descriptor apps must exactly match the discovered app inventory"));
    }
    let mut files = Files::new();
    let (mut backend, assets) = assemble_backend(&inputs.backend, &mut files)?;
    if assets != project::assets::contract(&project) {
        return Err(io::Error::other("compiled asset declarations no longer match the project; recompile the backend"));
    }
    assets.validate().map_err(io::Error::other)?;
    let mut metadata = Metadata {
        version: 4,
        java_version: jvm.as_ref().map(|jvm| jvm.java.version),
        apps: Vec::new(),
        profiles: BTreeMap::new(),
        assets,
        http: backend.contracts.http.clone(),
    };
    for app in &project.apps {
        let (program, sha256) = if let Some(input) = descriptor_apps.get(app.id.as_str()) {
            validate_implementations(app, &input.sessions)?;
            let bytes = executable_jar(input, &mut files)?;
            let sha256 = content_digest(&bytes);
            let jar = format!("apps/{}/{sha256}.jar", app.id);
            insert(&mut files, jar.clone(), bytes)?;
            (Program::Jar { jar, java_version: input.java_version }, sha256)
        } else {
            let path = inputs
                .executables
                .get(&app.id)
                .ok_or_else(|| io::Error::other(format!("app {} has no executable", app.id)))?;
            let bytes = read_limited(path, 128 * 1024 * 1024)?;
            let sha256 = content_digest(&bytes);
            let executable = format!("apps/{}/{sha256}", app.id);
            insert(&mut files, executable.clone(), bytes)?;
            (Program::Native { executable, platform: inputs.platform.clone() }, sha256)
        };
        let sessions = session_declarations(app, project.local.as_ref(), &mut metadata.profiles)?;
        metadata.apps.push(chunk_contract::AppArtifact { id: app.id.clone(), program, sha256, sessions });
    }
    destination_profiles(&backend, project.local.as_ref(), &mut metadata)?;
    if let Some(compiled) = &backend.contracts.domains {
        let bindings = project.apps.iter().map(|app| (app.id.clone(), app.domain.clone())).collect();
        if compiled.apps != bindings || compiled.scopes != project.scopes || compiled.favicon != project.favicon {
            return Err(io::Error::other(
                "compiled domain manifest no longer matches the project; recompile the backend",
            ));
        }
    } else if !project.modules.is_empty() {
        return Err(io::Error::other("backend is missing the project's domain manifest; recompile the backend"));
    }
    if backend.contracts.env != project.env {
        return Err(io::Error::other("compiled variables no longer match chunk.toml; recompile the backend"));
    }
    insert(&mut files, "release.json".into(), serde_json::to_vec(&metadata).map_err(io::Error::other)?)?;
    let id = publication::digest(files.iter().map(|(name, bytes)| (name.as_str(), bytes.as_slice())));
    backend.id.clone_from(&id);
    files.insert(
        "release.json".into(),
        serde_json::to_vec(&Manifest { id: &id, metadata: &metadata }).map_err(io::Error::other)?,
    );
    insert(&mut files, "backend.json".into(), serde_json::to_vec(&backend).map_err(io::Error::other)?)?;
    let verified = verify::check(&files)?;
    let archive = if inputs.archive {
        let prepared = archive::prepare(dist, &files)?;
        let path = dist.join(format!("{id}.tar.gz"));
        archive::verify_existing(&prepared, &path)?;
        Some((prepared, path))
    } else {
        None
    };
    let directory = directory::publish(dist, &id, &files)?;
    let archive = match archive {
        Some((prepared, path)) => {
            archive::publish(prepared, &path)?;
            Some(path.canonicalize()?)
        }
        None => None,
    };
    Ok(Release { id, directory, archive, apps: verified.apps })
}

/// Declares `app`'s session types, adding the machine profiles they use to `profiles`.
fn session_declarations(
    app: &project::AppMetadata,
    local: Option<&project::LocalConfig>,
    profiles: &mut BTreeMap<String, MachineProfile>,
) -> io::Result<BTreeMap<String, SessionDeclaration>> {
    let mut sessions = BTreeMap::new();
    for id in app.implementations() {
        let requirements = app.sessions.get(&id).unwrap_or(&app.runtime);
        let machine_profile = requirements
            .machine_profile
            .as_ref()
            .or(app.runtime.machine_profile.as_ref())
            .map_or("default", String::as_str);
        let capacity = requirements.capacity.or(app.runtime.capacity).unwrap_or(16);
        if let Some(local) = local {
            let profile = local
                .profiles
                .get(machine_profile)
                .ok_or_else(|| io::Error::other(format!("unknown machine profile {machine_profile}")))?;
            profiles.insert(machine_profile.into(), profile.clone());
        }
        let reconnect = requirements.reconnect.unwrap_or(true);
        sessions.insert(
            id,
            SessionDeclaration {
                machine_profile: machine_profile.into(),
                capacity,
                reconnect,
                warm: requirements.warm.or(app.runtime.warm).unwrap_or(0),
                one_session: requirements.one_session.or(app.runtime.one_session).unwrap_or(false),
            },
        );
    }
    Ok(sessions)
}

/// Returns the JAR an app's JVM runs: the bundled JAR itself, or a launcher over the thin JAR and the classpath JARs
/// it adds to `files`.
fn executable_jar(app: &descriptor::App, files: &mut Files) -> io::Result<Vec<u8>> {
    let bytes = read_limited(&app.jar, 128 * 1024 * 1024)?;
    if app.classpath.is_empty() {
        return Ok(bytes);
    }
    let main = jars::main_class(&bytes)?;
    let mut jars = vec![bytes];
    for path in &app.classpath {
        jars.push(read_limited(path, 128 * 1024 * 1024)?);
    }
    assemble_launcher(&main, jars, files)
}

/// Publishes a thin app JAR and its runtime classpath under `libs/` and returns a launcher JAR that runs `main` with
/// them. The launcher manifest names every JAR by digest, so its own digest changes whenever any of them does.
fn assemble_launcher(main: &str, jars: impl IntoIterator<Item = Vec<u8>>, files: &mut Files) -> io::Result<Vec<u8>> {
    let mut classpath = Vec::new();
    for bytes in jars {
        let name = format!("libs/{}.jar", content_digest(&bytes));
        insert(files, name.clone(), bytes)?;
        let entry = format!("../../{name}");
        if !classpath.contains(&entry) {
            classpath.push(entry);
        }
    }
    launcher::write(main, &classpath)
}

fn validate_implementations(app: &project::AppMetadata, actual: &[String]) -> io::Result<()> {
    if app.implementations().into_iter().collect::<BTreeSet<_>>() != actual.iter().cloned().collect() {
        return Err(io::Error::other(format!(
            "app {} implementations must exactly match its packaged session providers",
            app.id
        )));
    }
    Ok(())
}

fn destination_profiles(
    backend: &chunk_contract::Deployment,
    local: Option<&project::LocalConfig>,
    metadata: &mut Metadata,
) -> io::Result<()> {
    if let (Some(destinations), Some(local)) = (&backend.contracts.destinations, local) {
        for policy in destinations.entries.values() {
            let name = &policy.destination.machine_profile;
            let profile = local
                .profiles
                .get(name)
                .ok_or_else(|| io::Error::other(format!("unknown destination machine profile {name}")))?;
            metadata.profiles.insert(name.clone(), profile.clone());
        }
    }
    Ok(())
}

/// Adds the compiled backend to `files`, returning its deployment and the asset declarations it was compiled with.
fn assemble_backend(
    directory: &Path,
    files: &mut Files,
) -> io::Result<(chunk_contract::Deployment, chunk_contract::AssetContract)> {
    let module = read_limited(&directory.join("backend.wasm"), chunk_contract::MODULE_BYTES as u64)?;
    let contract: BackendMetadata =
        serde_json::from_slice(&read_limited(&directory.join("contract.json"), 2 * 1024 * 1024)?)
            .map_err(io::Error::other)?;
    let encoded_contract = serde_json::to_vec(&contract).map_err(io::Error::other)?;
    let assets = contract.assets.clone();
    let backend = verify::deployment(module, contract);
    insert(files, "backend.wasm".into(), backend.module.clone())?;
    insert(files, "contract.json".into(), encoded_contract)?;
    Ok((backend, assets))
}
