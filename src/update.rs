//! Release checks and installation. Only release builds opt into replacing
//! themselves. The UI starts its first check after presenting the first frame.
use anyhow::{Context, Result, bail, ensure};
use flate2::bufread::GzDecoder;
use nix::fcntl::{Flock, FlockArg};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, Permissions},
    io::{Read, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;
use tokio::{
    io::AsyncReadExt,
    process::Command,
    time::{sleep, timeout},
};

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
pub const INSTALL: &str =
    "curl -fsSL https://raw.githubusercontent.com/alimohammed1624/corral-tui/main/install.sh | sh";
pub const CARGO: &str =
    "cargo install --git https://github.com/alimohammed1624/corral-tui --locked";
const BASE: &str = "https://github.com/alimohammed1624/corral-tui/releases";
const API: &str = "https://api.github.com/repos/alimohammed1624/corral-tui/releases/latest";
const CHECK: Duration = Duration::from_secs(3);
const CACHE: &str = "update-check.json";

#[derive(clap::Subcommand)]
pub enum Action {
    /// Check GitHub for a stable release (exit 100 when newer)
    CheckUpdate,
    /// Install the latest stable release (release builds only)
    Update,
}

pub fn enabled(no_flag: bool, config: bool) -> bool {
    let set = |name| {
        env::var_os(name)
            .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
    };
    config && !no_flag && !set("CORRAL_NO_UPDATE_CHECK") && !set("CI")
}

pub fn release() -> bool {
    option_env!("CORRAL_RELEASE") == Some("1") && target().is_some()
}

fn target() -> Option<(&'static str, u16)> {
    match (env::consts::OS, env::consts::ARCH) {
        ("linux", "x86_64") => Some(("x86_64-unknown-linux-musl", 62)),
        ("linux", "aarch64") => Some(("aarch64-unknown-linux-musl", 183)),
        _ => None,
    }
}

pub fn newer(v: &Version) -> bool {
    v.pre.is_empty() && v.cmp_precedence(&Version::parse(CURRENT).unwrap()).is_gt()
}

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(default)]
pub(crate) struct Cache {
    checked_at: u64,
    pub latest: Option<Version>,
    pub skipped: Option<Version>,
}

impl Cache {
    pub fn load(dir: &Path) -> Self {
        fs::read(dir.join(CACHE))
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default()
    }

    // Lock the containing directory, which survives atomic file replacement.
    // Merge with the last write so a slow check cannot undo a concurrent skip.
    fn edit(dir: &Path, change: impl FnOnce(&mut Self)) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let _lock =
            Flock::lock(File::open(dir)?, FlockArg::LockExclusiveNonblock).map_err(|(_, e)| e)?;
        let mut cache = Self::load(dir);
        change(&mut cache);
        let mut tmp = NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut tmp, &cache)?;
        tmp.persist(dir.join(CACHE))?;
        Ok(cache)
    }

    pub fn skip(dir: &Path, version: Version) -> Result<()> {
        Self::edit(dir, |cache| cache.skipped = Some(version))?;
        Ok(())
    }
}

fn base() -> String {
    // The test server can only be selected in a debug build on loopback.
    #[cfg(debug_assertions)]
    if let Ok(port) = env::var("CORRAL_TEST_UPDATE_PORT")
        .unwrap_or_default()
        .parse::<u16>()
    {
        return format!("http://127.0.0.1:{port}");
    }
    BASE.to_owned()
}

// Use the same TLS client as install.sh. Disable curlrc (including credentials,
// proxies set in that file and extra headers). No shell or user-provided args.
async fn get(url: &str, limit: u64, download: bool) -> Result<Vec<u8>> {
    let mut cmd = Command::new("curl");
    cmd.args([
        "-q",
        "-fs",
        "--proto",
        if cfg!(debug_assertions) && url.starts_with("http://127.0.0.1:") {
            "=http"
        } else {
            "=https"
        },
        "--proto-redir",
        "=https",
        "-H",
        "Accept:",
        "-A",
        concat!("corral/", env!("CARGO_PKG_VERSION")),
    ]);
    if download {
        cmd.args(["-L", "--max-time", "120", "--connect-timeout", "10"]);
    } else {
        cmd.args(["--max-time", "3", "-w", "\n%{redirect_url}"]);
    }
    let mut child = cmd
        .arg(url)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("cannot start curl")?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(bytes.len() as u64 <= limit, "download exceeds size limit");
    ensure!(
        child.wait().await?.success(),
        "curl could not fetch the release"
    );
    Ok(bytes)
}

async fn ask(url: &str) -> Result<Version> {
    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
    }
    let bytes = get(url, 512 * 1024, false).await?;
    let (body, location) = std::str::from_utf8(&bytes)?
        .rsplit_once('\n')
        .context("bad response")?;
    let tag = if location.is_empty() {
        serde_json::from_str::<Release>(body)?.tag_name
    } else {
        location
            .split_once("/releases/tag/")
            .context("no release found")?
            .1
            .split(['?', '#', '/'])
            .next()
            .unwrap_or_default()
            .to_owned()
    };
    Version::parse(tag.strip_prefix('v').unwrap_or(&tag)).context("invalid release tag")
}

pub(crate) async fn check(dir: Option<&Path>) -> Result<Cache> {
    let version = timeout(CHECK, async {
        let base = base();
        match ask(&format!("{base}/latest")).await {
            Err(_) if base == BASE => ask(API).await,
            other => other,
        }
    })
    .await
    .context("no answer within 3 seconds")??;
    let mut cache = dir.map(Cache::load).unwrap_or_default();
    if version.pre.is_empty() {
        let record = |c: &mut Cache| {
            c.checked_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            c.latest = Some(version.clone());
        };
        if let Some(dir) = dir
            && let Ok(saved) = Cache::edit(dir, record)
        {
            return Ok(saved);
        }
        record(&mut cache);
    } else {
        cache.latest = None;
    }
    Ok(cache)
}

fn verify(sums: &[u8], asset: &str, archive: &[u8]) -> Result<()> {
    let mut entries = std::str::from_utf8(sums)?.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        let hash = fields.next()?;
        let name = fields.next()?;
        (name.strip_prefix('*').unwrap_or(name) == asset && fields.next().is_none()).then_some(hash)
    });
    let hash = entries.next().context("missing checksum")?;
    ensure!(
        entries.next().is_none()
            && hash.eq_ignore_ascii_case(&format!("{:x}", Sha256::digest(archive))),
        "checksum mismatch"
    );
    Ok(())
}

fn extract(archive: &[u8], target: &str, cpu: u16) -> Result<Vec<u8>> {
    const MAX: u64 = 64 * 1024 * 1024;
    // Read through the gzip trailer, even if the binary is the first entry.
    let mut gz = GzDecoder::new(archive);
    let mut tar = Vec::new();
    Read::by_ref(&mut gz).take(MAX + 1).read_to_end(&mut tar)?;
    ensure!(
        tar.len() as u64 <= MAX
            && gz.into_inner().is_empty()
            && tar.len().is_multiple_of(512)
            && tar.ends_with(&[0; 1024]),
        "invalid tar archive"
    );
    let mut entries = tar::Archive::new(tar.as_slice());
    let path = PathBuf::from(format!("corral-{target}/corral"));
    let mut bin = Vec::new();
    for item in entries.entries()? {
        let mut item = item?;
        if item.path()? == path {
            ensure!(
                item.header().entry_type().is_file()
                    && bin.is_empty()
                    && (64..=MAX).contains(&item.size()),
                "invalid corral entry"
            );
            item.read_to_end(&mut bin)?;
            ensure!(bin.len() as u64 == item.size(), "truncated corral");
        }
    }
    ensure!(
        bin.len() >= 64
            && bin.starts_with(b"\x7fELF\x02\x01\x01")
            && matches!(u16::from_le_bytes([bin[16], bin[17]]), 2 | 3)
            && bin[18..20] == cpu.to_le_bytes(),
        "expected a native Linux executable"
    );
    Ok(bin)
}

async fn version_at(path: &Path) -> Result<Version> {
    let out = timeout(
        CHECK,
        Command::new(path)
            .arg("--version")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("--version timed out")??;
    ensure!(out.status.success(), "--version failed");
    Ok(Version::parse(
        std::str::from_utf8(&out.stdout)?
            .trim()
            .strip_prefix("corral ")
            .context("unexpected --version")?,
    )?)
}

pub(crate) fn executable() -> Result<PathBuf> {
    ensure!(release(), "only release binaries can self-update");
    Ok(env::current_exe()?.canonicalize()?)
}

pub(crate) async fn install(exe: &Path, version: &Version) -> Result<Version> {
    ensure!(release() && newer(version), "not an eligible update");
    let (target, cpu) = target().context("unsupported platform")?;
    let dir = exe.parent().context("missing install directory")?;
    // A directory lock is independent of the old and new executable inodes.
    let _lock = loop {
        match Flock::lock(File::open(dir)?, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => break lock,
            Err((_, nix::errno::Errno::EAGAIN)) => sleep(Duration::from_millis(100)).await,
            Err((_, e)) => return Err(e.into()),
        }
    };
    let running = fs::metadata("/proc/self/exe")?;
    let unchanged = || -> Result<bool> {
        let disk = exe.symlink_metadata()?;
        Ok(disk.ino() == running.ino() && disk.dev() == running.dev())
    };
    if !unchanged()? {
        let disk = version_at(exe).await?;
        ensure!(
            disk.pre.is_empty() && !disk.cmp_precedence(version).is_lt(),
            "executable changed, restart corral first"
        );
        return Ok(disk);
    }
    let mut tmp = NamedTempFile::new_in(dir).context("cannot write to the install directory")?;
    let url = format!("{}/download/v{version}", base());
    let asset = format!("corral-{target}.tar.gz");
    let sums = get(&format!("{url}/SHA256SUMS"), 65536, true).await?;
    let data = get(&format!("{url}/{asset}"), 32 * 1024 * 1024, true).await?;
    let staged = tokio::task::spawn_blocking(move || -> Result<_> {
        verify(&sums, &asset, &data)?;
        tmp.write_all(&extract(&data, target, cpu).context("invalid release archive")?)?;
        tmp.as_file()
            .set_permissions(Permissions::from_mode(0o755))?;
        tmp.as_file().sync_all()?;
        Ok(tmp.into_temp_path())
    })
    .await??;
    ensure!(
        version_at(&staged).await? == *version,
        "downloaded version does not match release"
    );
    ensure!(unchanged()?, "executable changed during download");
    staged.persist(exe).context("cannot replace corral")?;
    Ok(version.clone())
}

pub fn restart(exe: &Path) -> Result<()> {
    let run = |exe: &Path| {
        let mut args = env::args_os();
        let mut cmd = std::process::Command::new(exe);
        if let Some(name) = args.next() {
            cmd.arg0(name);
        }
        cmd.args(args).exec()
    };
    let error = run(exe);
    // During an upgrade the file can be missing, incomplete or still open for
    // writing. This process has a working copy, whatever the reason was.
    run(Path::new("/proc/self/exe"));
    Err(error).context("cannot restart corral")
}

impl Action {
    pub async fn run(self, dir: Option<PathBuf>) -> Result<()> {
        let installing = matches!(self, Self::Update);
        if installing && !release() {
            bail!("Only release binaries can self-update. Run\n{CARGO}\nor\n{INSTALL}");
        }
        let result: Result<()> = async {
            let exe = installing.then(executable).transpose()?;
            let cache = check(dir.as_deref()).await?;
            if let Some(v) = cache.latest.filter(newer) {
                if let Some(exe) = exe {
                    let installed = install(&exe, &v).await?;
                    println!("Installed corral {installed}");
                } else {
                    println!("corral {v} is available (you have {CURRENT})");
                    std::process::exit(100);
                }
            } else {
                println!("corral {CURRENT} is up to date");
            }
            Ok(())
        }
        .await;
        if installing {
            result.with_context(|| format!("Update failed. Install by hand with\n{INSTALL}"))
        } else {
            result.context("could not check for updates")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    #[test]
    fn only_stable_and_strictly_newer() {
        let current = Version::parse(CURRENT).unwrap();
        let next = format!("{}.0.0", current.major + 1);
        assert!(newer(&Version::parse(&next).unwrap()));
        assert!(!newer(&Version::parse(&format!("{next}-rc.1")).unwrap()));
        assert!(!newer(
            &Version::parse(&format!("{CURRENT}+local")).unwrap()
        ));
        assert!(!newer(&current));
        assert!(!newer(&Version::new(0, 0, 0)));
    }

    #[test]
    fn unique_checksum_for_exact_filename() {
        let sum = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let data = format!("{sum}  other\n{} *release\n", sum.to_uppercase());
        assert!(verify(data.as_bytes(), "release", b"abc").is_ok());
        assert!(verify(data.as_bytes(), "release", b"xyz").is_err());
        assert!(verify(data.as_bytes(), "releas", b"abc").is_err());
        assert!(verify(data.repeat(2).as_bytes(), "release", b"abc").is_err());
        assert!(verify(b"bad  release", "release", b"abc").is_err());
    }

    fn archive(data: &[u8], kind: tar::EntryType) -> Vec<u8> {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(data.len() as u64);
        header.set_cksum();
        tar.append_data(&mut header, "corral-test/corral", data)
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn require_native_elf_in_complete_regular_entry() {
        let mut elf = [0u8; 64];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[16] = 3;
        elf[18] = 62;
        let mut data = archive(&elf, tar::EntryType::Regular);
        assert_eq!(extract(&data, "test", 62).unwrap(), elf);
        assert!(extract(&data, "wrong", 62).is_err());
        assert!(extract(&data, "test", 183).is_err());
        data.pop();
        assert!(extract(&data, "test", 62).is_err());
        assert!(extract(&archive(&elf, tar::EntryType::Symlink), "test", 62).is_err());
        elf[4] = 1;
        assert!(extract(&archive(&elf, tar::EntryType::Regular), "test", 62).is_err());
        assert!(extract(&archive(b"#!/bin/sh", tar::EntryType::Regular), "test", 62).is_err());
        assert!(extract(b"invalid", "test", 62).is_err());
    }

    #[test]
    fn skipping_survives_cache_refresh() {
        let root = tempfile::tempdir().unwrap();
        let v = Version::new(1, 2, 3);
        Cache::skip(root.path(), v.clone()).unwrap();
        Cache::edit(root.path(), |c| c.latest = Some(v.clone())).unwrap();
        let cache = Cache::load(root.path());
        assert_eq!(cache.latest, Some(v));
        assert_eq!(cache.skipped, cache.latest);
        assert_eq!(
            root.path()
                .join(CACHE)
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}
