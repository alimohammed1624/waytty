//! Updating on start. A release build asks GitHub for the latest release
//! (at most once an hour, with a 1 s limit), and if it is newer, downloads
//! it, checks its sha256, replaces its own binary (a rename in the same
//! directory, so it is atomic) and re-executes itself with the same
//! arguments. Every failure is silent apart from a note in the log: an
//! update must never stop waytty from starting.
//!
//! Source builds never update: only `.github/scripts/build-release.sh` sets
//! the release marker (`WAYTTY_RELEASE_TARGET`, the target of the release
//! tarball), and versions ending in `-dev` are skipped too. `--no-update`
//! and `WAYTTY_NO_UPDATE=1` turn it off. `WAYTTY_UPDATE_URL` replaces the
//! GitHub repository URL (for testing against a local server).

use std::ffi::CString;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use sha2::{Digest, Sha256};

use crate::session;

const REPO_URL: &str = "https://github.com/alimohammed1624/waytty";
const INSTALL_CMD: &str = "curl -fsSL https://raw.githubusercontent.com/alimohammed1624/waytty/main/install.sh | sh";
/// Limit for the version check, in seconds. It blocks startup (at most
/// once an hour); answers usually take 0.15-0.5 s.
const CHECK_TIMEOUT: u32 = 1;
/// Limit for each download, in seconds.
const DOWNLOAD_TIMEOUT: u32 = 60;
/// How long a check result is reused, in seconds.
const CACHE_SECS: u64 = 3600;
/// Set for the re-executed binary so it doesn't check again.
const UPDATED_ENV: &str = "WAYTTY_UPDATED";
/// The release tarball's target, set by build-release.sh; None for source builds.
const RELEASE_TARGET: Option<&str> = option_env!("WAYTTY_RELEASE_TARGET");

/// Update and re-execute if a newer release exists. Returns a note for the
/// log (which isn't open yet), if there is anything to say. Must run while
/// waytty is still single-threaded.
pub fn maybe_update(no_update: bool) -> Option<String> {
    if std::env::var_os(UPDATED_ENV).is_some() {
        // Single-threaded here; children must not inherit it.
        unsafe { std::env::remove_var(UPDATED_ENV) };
        return None;
    }
    let target = RELEASE_TARGET?;
    let current = env!("CARGO_PKG_VERSION");
    if no_update || env_flag("WAYTTY_NO_UPDATE") || current.ends_with("-dev") {
        return None;
    }
    let base = std::env::var("WAYTTY_UPDATE_URL").unwrap_or_else(|_| REPO_URL.to_string());
    let base = base.trim_end_matches('/');
    let latest = match latest_version(base) {
        Ok(Some(v)) => v,
        Ok(None) => return None,
        Err(e) => return Some(format!("update check failed: {e:#}")),
    };
    if !is_newer(&latest, current) {
        return None;
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return Some(format!("update to {latest} skipped: {e}")),
    };
    let dir = exe.parent()?.to_path_buf();
    if !writable(&dir) {
        crate::tty::user_message(&format!(
            "waytty: {latest} is available, but {} isn't writable; re-run the installer once so waytty can update itself: {INSTALL_CMD}",
            exe.display()
        ));
        return None;
    }
    if let Err(e) = install(base, target, &latest, &exe, &dir) {
        return Some(format!("update to {latest} failed: {e:#}"));
    }
    crate::tty::user_message(&format!("waytty: updated {current} \u{2192} {latest}"));
    let err = Command::new(&exe).args(std::env::args_os().skip(1)).env(UPDATED_ENV, "1").exec();
    // The new binary is in place; carry on with this one for now.
    Some(format!("updated to {latest}, but re-executing {} failed: {err}", exe.display()))
}

fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty() && v != "0")
}

fn writable(dir: &Path) -> bool {
    let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else { return false };
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The latest release's version, from the cache if it is fresh, else from
/// the network. A failed check is cached too, so being offline costs at
/// most one timeout an hour.
fn latest_version(base: &str) -> anyhow::Result<Option<String>> {
    let cache = session::state_dir()?.join("update-check");
    if let Ok(text) = std::fs::read_to_string(&cache)
        && let Some(latest) = parse_cache(&text, base, now())
    {
        return Ok(latest);
    }
    let result = fetch_latest(base);
    let latest = result.as_ref().ok().cloned();
    let line = format!("{} {base} {}\n", now(), latest.as_deref().unwrap_or("-"));
    let tmp = cache.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, line).is_ok() {
        let _ = std::fs::rename(&tmp, &cache);
    }
    result.map(Some)
}

/// A cache line is `<unix time> <base url> <version or ->`. Returns
/// Some(latest) if it is for `base` and less than an hour old.
fn parse_cache(text: &str, base: &str, now: u64) -> Option<Option<String>> {
    let mut f = text.split_whitespace();
    let t: u64 = f.next()?.parse().ok()?;
    if f.next()? != base || now < t || now - t >= CACHE_SECS {
        return None;
    }
    let v = f.next()?;
    Some((v != "-").then(|| v.to_string()))
}

/// Ask `<base>/releases/latest` where it redirects (`.../releases/tag/vX.Y.Z`).
fn fetch_latest(base: &str) -> anyhow::Result<String> {
    let url = format!("{base}/releases/latest");
    let t = CHECK_TIMEOUT.to_string();
    let location = if session::find_in_path("curl".as_ref()).is_some() {
        let out = Command::new("curl")
            .args(["-sS", "--max-time", &t, "-o", "/dev/null", "-w", "%{redirect_url}", &url])
            .stdin(Stdio::null())
            .output()
            .context("running curl")?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else if session::find_in_path("wget".as_ref()).is_some() {
        // wget prints the response headers on stderr with -S.
        let out = Command::new("wget")
            .args(["-q", "-S", "--max-redirect=0", "-T", &t, "-t", "1", "-O", "/dev/null", &url])
            .stdin(Stdio::null())
            .output()
            .context("running wget")?;
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .find_map(|l| l.trim().strip_prefix("Location:").or_else(|| l.trim().strip_prefix("location:")))
            .unwrap_or("")
            .trim()
            .to_string()
    } else {
        bail!("neither curl nor wget is installed");
    };
    tag_version(&location).with_context(|| format!("no release tag in the redirect from {url} ({location:?})"))
}

/// `https://github.com/o/r/releases/tag/v0.1.3` -> `0.1.3`.
fn tag_version(location: &str) -> Option<String> {
    let tag = location.rsplit_once("/tag/")?.1.trim_end_matches('/');
    let v = tag.strip_prefix('v').unwrap_or(tag);
    parse_version(v)?;
    Some(v.to_string())
}

/// `X.Y.Z` or `X.Y.Z-pre`: the numbers, and whether it is a final release.
fn parse_version(v: &str) -> Option<((u64, u64, u64), bool)> {
    let (nums, pre) = match v.split_once('-') {
        Some((n, p)) => (n, !p.is_empty()),
        None => (v, false),
    };
    let mut it = nums.split('.').map(|n| n.parse::<u64>().ok());
    let n = (it.next()??, it.next()??, it.next()??);
    if it.next().is_some() {
        return None;
    }
    Some((n, !pre))
}

/// Whether `latest` is newer than `current`; a pre-release sorts before
/// its final release.
fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

fn download(url: &str, dest: &Path) -> anyhow::Result<()> {
    let t = DOWNLOAD_TIMEOUT.to_string();
    let status = if session::find_in_path("curl".as_ref()).is_some() {
        Command::new("curl").args(["-fsSL", "--max-time", &t, "-o"]).arg(dest).arg(url).stdin(Stdio::null()).stderr(Stdio::null()).status()
    } else {
        Command::new("wget").args(["-q", "-T", &t, "-t", "1", "-O"]).arg(dest).arg(url).stdin(Stdio::null()).stderr(Stdio::null()).status()
    }
    .context("running the downloader")?;
    if !status.success() {
        bail!("downloading {url} failed ({status})");
    }
    Ok(())
}

fn sha256_hex(path: &Path) -> anyhow::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Download, verify and unpack release `version`, check that it runs, then
/// rename it over `exe`. Works in a private directory next to `exe`, so
/// the final rename stays on one filesystem.
fn install(base: &str, target: &str, version: &str, exe: &Path, dir: &Path) -> anyhow::Result<()> {
    let work = dir.join(format!(".waytty-update-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&work).with_context(|| format!("creating {}", work.display()))?;
    let result = install_in(base, target, version, exe, &work);
    let _ = std::fs::remove_dir_all(&work);
    result
}

fn install_in(base: &str, target: &str, version: &str, exe: &Path, work: &Path) -> anyhow::Result<()> {
    let name = format!("waytty-{version}-{target}");
    let url = format!("{base}/releases/download/v{version}/{name}.tar.gz");
    let tarball = work.join(format!("{name}.tar.gz"));
    let sumfile = work.join(format!("{name}.tar.gz.sha256"));
    download(&url, &tarball)?;
    download(&format!("{url}.sha256"), &sumfile)?;
    let want = std::fs::read_to_string(&sumfile)?
        .split_whitespace()
        .next()
        .map(str::to_ascii_lowercase)
        .context("empty .sha256 file")?;
    let got = sha256_hex(&tarball)?;
    if got != want {
        bail!("sha256 mismatch for {name}.tar.gz: expected {want}, got {got}");
    }
    // Nothing may reach the terminal: errors only go to the log.
    let status = Command::new("tar")
        .arg("-xzf")
        .arg(&tarball)
        .arg("-C")
        .arg(work)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("running tar")?;
    if !status.success() {
        bail!("unpacking {name}.tar.gz failed ({status})");
    }
    let new: PathBuf = work.join(&name).join("waytty");
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    // Refuse a binary that doesn't run here or isn't the version expected.
    let out = Command::new(&new).arg("--version").env(UPDATED_ENV, "1").stdin(Stdio::null()).output()?;
    let said = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || said.trim() != format!("waytty {version}") {
        bail!("the downloaded binary reports {:?}", said.trim());
    }
    std::fs::rename(&new, exe).with_context(|| format!("replacing {}", exe.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("0.1.3", "0.1.2"));
        assert!(is_newer("0.1.3", "0.1.2-test"));
        assert!(is_newer("0.1.2", "0.1.2-test"));
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("1.0.0", "0.10.10"));
        assert!(!is_newer("0.1.2", "0.1.2"));
        assert!(!is_newer("0.1.2", "0.1.3"));
        assert!(!is_newer("0.1.2-test", "0.1.2"));
        assert!(!is_newer("garbage", "0.1.2"));
        assert!(!is_newer("0.1", "0.0.1"));
    }

    #[test]
    fn tags() {
        assert_eq!(tag_version("https://github.com/o/r/releases/tag/v0.1.3").as_deref(), Some("0.1.3"));
        assert_eq!(tag_version("http://127.0.0.1:8000/releases/tag/v1.2.3/").as_deref(), Some("1.2.3"));
        assert_eq!(tag_version("https://github.com/o/r/releases"), None);
        assert_eq!(tag_version(""), None);
        assert_eq!(tag_version("https://x/releases/tag/nightly"), None);
    }

    #[test]
    fn cache() {
        let b = "https://github.com/o/r";
        assert_eq!(parse_cache(&format!("1000 {b} 0.1.3\n"), b, 1000 + 60), Some(Some("0.1.3".into())));
        assert_eq!(parse_cache(&format!("1000 {b} -\n"), b, 1000 + 60), Some(None));
        assert_eq!(parse_cache(&format!("1000 {b} 0.1.3\n"), b, 1000 + CACHE_SECS), None);
        assert_eq!(parse_cache(&format!("1000 {b} 0.1.3\n"), "http://other", 1060), None);
        assert_eq!(parse_cache("garbage", b, 1060), None);
        assert_eq!(parse_cache(&format!("5000 {b} 0.1.3\n"), b, 1000), None);
    }
}
