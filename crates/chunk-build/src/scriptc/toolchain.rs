use std::{
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use sha2::{Digest, Sha256, Sha512};
use tokio::{io::AsyncWriteExt, task::JoinSet};

pub(super) const VERSION: &str = "0.5.1";

/// A host the pinned toolchain runs on, with the SHA-512 of its npm packages and the SHA-256 of its Zig wheel.
struct Platform {
    /// The suffix of its npm packages.
    name: &'static str,
    /// scriptc's ID for it in a toolchain manifest.
    target: &'static str,
    cli: &'static str,
    llvm: &'static str,
    zig: (&'static str, &'static str),
}

const PLATFORMS: [Platform; 4] = [
    Platform {
        name: "linux-x64-gnu",
        target: "linux-x64-gnu",
        cli: "eee645b7998a2a6fda59c2c8340df067612b4cdd3b6a2b1dcb0606bacc97d1758c3c075572356456ecb4712fdfba1a0b41ed7f60dd746460c9705056d1a47f0d",
        llvm: "e7a7a015d4452720b4e68875cf7171076560aa6bcc1ea2a84677e88c0679e67fce7d2fe4e7c4de91795afe46c0a72be7fd49916523fc60a6ff3dd8b90e526965",
        zig: (
            "db/81/f9f5c7fd68d80b8edff2a641a1c95ac4125356387d298374227040b8e1e8/ziglang-0.15.2-py3-none-manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64.whl",
            "806316453d1ede7174ed3fefb8e5348154629089c3bb5fe812dfd0e172fac130",
        ),
    },
    Platform {
        name: "linux-arm64-gnu",
        target: "linux-arm64-gnu",
        cli: "8846650827d6e74caef65b1e2e84829e98959648e120365e938e4da257bd9daa50f2b94a7a0bf0d776f896daed62b88f4b9d43db73dcb69817945029d42cf98a",
        llvm: "7925eeffb5cbb4937eb8a274cd5e28a4882d16f68bbdbdcb131f3d6b9f3a76363845be06464ac2e43fa0e0d2daca219c6d8a26f9b0ecae3467328107206450e5",
        zig: (
            "53/7d/8c277208250ffa72f12a10f52dfc1d45850f08244093065b40c5f4628260/ziglang-0.15.2-py3-none-manylinux_2_17_aarch64.manylinux2014_aarch64.musllinux_1_1_aarch64.whl",
            "edc0aa60ec964a4cf462d40f68d7de242ddf37fd9a80f2afaee6397059463230",
        ),
    },
    Platform {
        name: "darwin-x64",
        target: "macos-x64",
        cli: "f7a30a4091fca7411aa70c9c5b8c0aab3ab7ab49651a9422de7013b515358f9ffc77c6f46612e8fd3f9427b0c761e678c71593bcae01d20d3e258844b699f601",
        llvm: "31cf90893c2ac308e1fa752ccfe98b503095251d8647675f2cc1ecc9195ce13acc665855b94e90362b3aed19e89be31fbe303bd839048bd59c91957c62037490",
        zig: (
            "c4/c7/151df628321266a38da133d481c5e929bd36d9d0424e8c2b7a9c4964c172/ziglang-0.15.2-py3-none-macosx_12_0_x86_64.whl",
            "47af4f85e3e59bd672126cc026d3a01b516cad24b9a9ea075abfe8532f4c6bc1",
        ),
    },
    Platform {
        name: "darwin-arm64",
        target: "macos-arm64",
        cli: "d9ca91e88b0daf777e9a8c089792460dc3b6afb3f85fe071edebf3e4a3fd2d27900bcf2cf04e8b724756e5a08b1fb0fd052eb5b39527418c22b82076974bc601",
        llvm: "e266cbf8021f48bee31599f31f66d24a956078e72d07b32026e9788dca456beedb8d6f52e6a2c9860126628f3eef78a097c324cfccf6bd697f3a466b77408e65",
        zig: (
            "d7/2e/42c49a5b539a595ff5f2293de0bd339636875e44b4c69f51470bdf1d599d/ziglang-0.15.2-py3-none-macosx_12_0_arm64.whl",
            "acae2a9ce67ed249ad68d42c21bc73b5f9d51a33ba5ea42f609f78683e8d9bb7",
        ),
    },
];

const RUNTIME: &str = "03e1b2fafe3061468d0550b5a154f5b20ae7707db2b20e372a5e1af63aa06720f35040aeca02633579cb16b9871da58fb9c0b29cd7d2b717182f069b6b32808a";

/// Parts of Zig that only serve other targets; WebAssembly links never read them.
const ZIG_SKIPPED: [&str; 5] = [
    "lib/libc/include/any-windows-any",
    "lib/libc/include/generic-freebsd",
    "lib/libc/include/generic-netbsd",
    "lib/libc/mingw",
    "lib/libtsan",
];

/// The pinned scriptc compiler with everything it needs to build WebAssembly reactors, unpacked in the user's cache.
pub struct Toolchain {
    root: PathBuf,
    pub(super) target: &'static str,
}

impl Toolchain {
    /// The toolchain if it is already unpacked. Never uses the network.
    ///
    /// # Errors
    ///
    /// Fails on hosts without a pinned toolchain or without a cache directory.
    pub fn cached() -> io::Result<Option<Self>> {
        let (root, platform) = location()?;
        Ok(root.is_dir().then_some(Self { root, target: platform.target }))
    }

    /// The cached toolchain, downloading, verifying and unpacking it first when it isn't cached.
    ///
    /// The first call downloads about 220 MB. Run it on a blocking thread in async callers.
    ///
    /// # Errors
    ///
    /// Fails when the toolchain isn't cached and can't be downloaded, or a download doesn't match its pinned hash.
    pub fn install() -> io::Result<Self> {
        if let Some(toolchain) = Self::cached()? {
            return Ok(toolchain);
        }
        let (root, platform) = location()?;
        let parent = root.parent().ok_or_else(|| io::Error::other("toolchain directory has no parent"))?;
        fs::create_dir_all(parent)?;
        let staging = tempfile::Builder::new().prefix(".install-").tempdir_in(parent)?;
        let executor = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
        executor.block_on(download(platform, staging.path())).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "scriptc {VERSION} isn't cached in {} and couldn't be downloaded: {error}. Compiling backend \
                     code to WebAssembly downloads this toolchain once; connect to the network and try again.",
                    root.display()
                ),
            )
        })?;
        drop(executor);
        for executable in ["scriptc", "llvm/bin/scriptc-llvm-codegen", "llvm/bin/scriptc-comptime", "zig/zig"] {
            make_executable(&staging.path().join(executable))?;
        }
        // Another process may have installed it meanwhile; either copy is complete.
        if let Err(error) = fs::rename(staging.path(), &root)
            && !root.is_dir()
        {
            return Err(error);
        }
        Ok(Self { root, target: platform.target })
    }

    pub(crate) fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }
}

fn location() -> io::Result<(PathBuf, &'static Platform)> {
    let platform = platform(std::env::consts::OS, std::env::consts::ARCH)?;
    let cache = dirs::cache_dir().ok_or_else(|| io::Error::other("no cache directory for the scriptc toolchain"))?;
    Ok((cache.join("chunk/scriptc").join(format!("{VERSION}-{}", platform.name)), platform))
}

fn platform(os: &str, arch: &str) -> io::Result<&'static Platform> {
    let name = match (os, arch) {
        ("linux", "x86_64") => "linux-x64-gnu",
        ("linux", "aarch64") => "linux-arm64-gnu",
        ("macos", "x86_64") => "darwin-x64",
        ("macos", "aarch64") => "darwin-arm64",
        ("windows", _) => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "backend builds need Linux or macOS; on Windows, run chunk in WSL",
            ));
        }
        (os, arch) => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("backend builds need Linux or macOS on x86_64 or aarch64, not {os} on {arch}"),
            ));
        }
    };
    Ok(PLATFORMS.iter().find(|platform| platform.name == name).expect("every host name is pinned"))
}

/// Where an artifact comes from, what it must hash to, and which of its files are kept.
struct Artifact {
    url: String,
    hash: Hash,
    unpack: Unpack,
}

#[derive(Clone, Copy)]
enum Hash {
    Sha256(&'static str),
    Sha512(&'static str),
}

enum Unpack {
    /// An npm tarball: files under `<from>` in its top directory go to `<to>`.
    Npm(&'static [(&'static str, &'static str)]),
    /// A Python wheel of Zig: files under `ziglang/` go to `zig/`.
    Zig,
}

fn npm(package: &str, hash: &'static str, unpack: &'static [(&'static str, &'static str)]) -> Artifact {
    Artifact {
        url: format!("https://registry.npmjs.org/@scriptc/{package}/-/{package}-{VERSION}.tgz"),
        hash: Hash::Sha512(hash),
        unpack: Unpack::Npm(unpack),
    }
}

async fn download(platform: &Platform, staging: &Path) -> io::Result<()> {
    let artifacts = [
        npm(
            &format!("cli-{}", platform.name),
            platform.cli,
            &[("dist/bin/scriptc", "scriptc"), ("dist/lib/declarations", "declarations")],
        ),
        npm(&format!("llvm-{}", platform.name), platform.llvm, &[("", "llvm")]),
        npm("runtime-wasm32-wasi", RUNTIME, &[("", "runtime-wasm32-wasi")]),
        Artifact {
            url: format!("https://files.pythonhosted.org/packages/{}", platform.zig.0),
            hash: Hash::Sha256(platform.zig.1),
            unpack: Unpack::Zig,
        },
    ];
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(io::Error::other)?;
    let downloads = tempfile::Builder::new().prefix(".downloads-").tempdir_in(staging)?;
    let mut tasks = JoinSet::new();
    for (index, artifact) in artifacts.into_iter().enumerate() {
        let client = client.clone();
        let archive = downloads.path().join(index.to_string());
        let staging = staging.to_owned();
        tasks.spawn(async move {
            fetch(&client, &artifact, &archive).await?;
            tokio::task::spawn_blocking(move || unpack(&artifact.unpack, &archive, &staging)).await?
        });
    }
    while let Some(task) = tasks.join_next().await {
        task??;
    }
    Ok(())
}

async fn fetch(client: &reqwest::Client, artifact: &Artifact, path: &Path) -> io::Result<()> {
    let failed = |error: reqwest::Error| {
        let mut message = error.to_string();
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            message = format!("{message}: {cause}");
            source = cause.source();
        }
        io::Error::other(message)
    };
    let mut response =
        client.get(&artifact.url).send().await.and_then(reqwest::Response::error_for_status).map_err(failed)?;
    let mut file = tokio::fs::File::create(path).await?;
    let mut hasher = Hasher::new(artifact.hash);
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    hasher.verify(&artifact.url)
}

enum Hasher {
    Sha256(Sha256, &'static str),
    Sha512(Sha512, &'static str),
}

impl Hasher {
    fn new(hash: Hash) -> Self {
        match hash {
            Hash::Sha256(expected) => Self::Sha256(Sha256::new(), expected),
            Hash::Sha512(expected) => Self::Sha512(Sha512::new(), expected),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha256(hasher, _) => hasher.update(bytes),
            Self::Sha512(hasher, _) => hasher.update(bytes),
        }
    }

    fn verify(self, url: &str) -> io::Result<()> {
        let (actual, expected) = match self {
            Self::Sha256(hasher, expected) => (format!("{:x}", hasher.finalize()), expected),
            Self::Sha512(hasher, expected) => (format!("{:x}", hasher.finalize()), expected),
        };
        if actual == expected {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidData, format!("{url} doesn't match its pinned hash")))
        }
    }
}

fn unpack(unpack: &Unpack, archive: &Path, staging: &Path) -> io::Result<()> {
    match unpack {
        Unpack::Npm(paths) => {
            let mut tarball = tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(archive)?));
            for entry in tarball.entries()? {
                let mut entry = entry?;
                let path = entry.path()?.components().skip(1).collect::<PathBuf>();
                let Some(destination) = paths.iter().find_map(|(from, to)| {
                    let rest = path.strip_prefix(from).ok()?;
                    Some(if rest.as_os_str().is_empty() { PathBuf::from(to) } else { Path::new(to).join(rest) })
                }) else {
                    continue;
                };
                if entry.header().entry_type().is_file() {
                    write(staging, &destination, &mut entry)?;
                }
            }
        }
        Unpack::Zig => {
            let mut wheel = zip::ZipArchive::new(fs::File::open(archive)?).map_err(io::Error::other)?;
            for index in 0..wheel.len() {
                let mut file = wheel.by_index(index).map_err(io::Error::other)?;
                let Some(path) = file.enclosed_name() else { continue };
                let Ok(path) = path.strip_prefix("ziglang") else { continue };
                if file.is_file() && !ZIG_SKIPPED.iter().any(|skipped| path.starts_with(skipped)) {
                    write(staging, &Path::new("zig").join(path), &mut file)?;
                }
            }
        }
    }
    fs::remove_file(archive)
}

/// Writes one archived file below `root`, refusing paths that would leave it.
fn write(root: &Path, relative: &Path, contents: &mut impl Read) -> io::Result<()> {
    if !relative.components().all(|component| matches!(component, Component::Normal(_))) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unsafe archive path {}", relative.display())));
    }
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    io::copy(contents, &mut fs::File::create(path)?)?;
    Ok(())
}

#[cfg(unix)]
fn make_executable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Hash, Hasher, platform};

    #[test]
    fn downloads_must_match_their_pinned_hash() {
        let expected = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let mut hasher = Hasher::new(Hash::Sha256(expected));
        hasher.update(b"hello");
        hasher.verify("hello").unwrap();

        let mut hasher = Hasher::new(Hash::Sha256(expected));
        hasher.update(b"hellO");
        assert_eq!(hasher.verify("hellO").unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn windows_hosts_are_pointed_at_wsl() {
        assert_eq!(platform("macos", "aarch64").unwrap().target, "macos-arm64");
        let error = platform("windows", "x86_64").err().unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("WSL"));
    }
}
