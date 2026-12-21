//! Version checks against crates.io and `camu update`.
//!
//! The TUI checks at most once every 24 hours in the background (result cached in
//! `~/.config/camu-gatepass-tui/update-check.json`) and never blocks or complains when offline.
//! `camu update --check` always asks crates.io; `camu update` upgrades through Homebrew or
//! `cargo install`, whichever installed the running binary.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const CRATE_NAME: &str = "camu-tui";
pub const CRATES_IO_URL: &str = "https://crates.io/api/v1/crates/camu-tui";
pub const CHECK_FILE: &str = "update-check.json";
/// How long a cached check stays valid.
pub const CHECK_TTL_SECS: i64 = 24 * 60 * 60;
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

// ───────────────────────────── semver ─────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ident {
    Num(u64),
    Alpha(String),
}

/// `MAJOR.MINOR.PATCH[-pre][+build]` (a leading `v` is fine; missing minor/patch count as 0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<Ident>,
}

impl Version {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
        let s = s.split_once('+').map_or(s, |(core, _build)| core);
        let (core, pre) = match s.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (s, None),
        };
        let mut nums = core.split('.');
        let mut num = |required: bool| -> Option<u64> {
            match nums.next() {
                Some(n) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => n.parse().ok(),
                None if !required => Some(0),
                _ => None,
            }
        };
        let (major, minor, patch) = (num(true)?, num(false)?, num(false)?);
        if nums.next().is_some() {
            return None;
        }
        let pre = match pre {
            None => Vec::new(),
            Some("") => return None,
            Some(p) => p
                .split('.')
                .map(|id| {
                    if id.is_empty() {
                        None
                    } else if id.chars().all(|c| c.is_ascii_digit()) {
                        id.parse().ok().map(Ident::Num)
                    } else {
                        Some(Ident::Alpha(id.to_string()))
                    }
                })
                .collect::<Option<Vec<_>>>()?,
        };
        Some(Self { major, minor, patch, pre })
    }
}

impl Ord for Ident {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Ident::Num(a), Ident::Num(b)) => a.cmp(b),
            (Ident::Num(_), Ident::Alpha(_)) => Ordering::Less,
            (Ident::Alpha(_), Ident::Num(_)) => Ordering::Greater,
            (Ident::Alpha(a), Ident::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Ident {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // A release outranks its pre-releases: 1.0.0 > 1.0.0-rc.1.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Whether `latest` is a strictly newer version than `current` (unparsable → `false`).
pub fn is_newer(current: &str, latest: &str) -> bool {
    match (Version::parse(current), Version::parse(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

// ───────────────────────────── crates.io ─────────────────────────────

/// The newest stable version from a crates.io `GET /api/v1/crates/<name>` body.
pub fn parse_latest_version(body: &str) -> Result<String, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("Invalid JSON from crates.io: {e}"))?;
    let krate = v.get("crate").ok_or("crates.io response has no `crate` object")?;
    ["max_stable_version", "newest_version", "max_version"]
        .iter()
        .filter_map(|k| krate.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty() && Version::parse(s).is_some())
        .map(str::to_string)
        .ok_or_else(|| "crates.io response has no usable version".to_string())
}

/// Asks crates.io for the newest stable `camu-tui` (5 s timeout).
pub fn fetch_latest_version() -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .user_agent(format!("{CRATE_NAME}/{CURRENT_VERSION}"))
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {e}"))?;
    let resp = client
        .get(CRATES_IO_URL)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .map_err(|e| format!("Couldn't reach crates.io: {e}"))?;
    let status = resp.status();
    let body = resp.text().map_err(|e| format!("Failed reading the crates.io response: {e}"))?;
    if !status.is_success() {
        return Err(format!("crates.io answered HTTP {}", status.as_u16()));
    }
    parse_latest_version(&body)
}

// ───────────────────────────── 24h check cache ─────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckCache {
    /// Unix epoch seconds of the last successful check.
    pub checked_at: i64,
    pub latest_version: String,
}

impl CheckCache {
    /// Still fresh at `now` (a clock that went backwards counts as stale).
    pub fn is_fresh(&self, now: i64) -> bool {
        !self.latest_version.is_empty() && self.checked_at <= now && now - self.checked_at < CHECK_TTL_SECS
    }
}

pub fn load_check(dir: &Path) -> Option<CheckCache> {
    let raw = fs::read_to_string(dir.join(CHECK_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_check(dir: &Path, check: &CheckCache) -> Result<PathBuf, String> {
    let path = dir.join(CHECK_FILE);
    let json = serde_json::to_string_pretty(check).map_err(|e| format!("Serialize error: {e}"))?;
    crate::config::write_atomic(&path, json.as_bytes())?;
    Ok(path)
}

/// The latest version, from the cache when it is under 24 h old, else from `fetch` (which is
/// then cached). `None` when the check failed — callers stay quiet about that.
pub fn latest_version_cached(dir: Option<&Path>, now: i64, fetch: impl FnOnce() -> Result<String, String>) -> Option<String> {
    if let Some(cached) = dir.and_then(load_check).filter(|c| c.is_fresh(now)) {
        return Some(cached.latest_version);
    }
    let latest = fetch().ok()?;
    if let Some(dir) = dir {
        let _ = save_check(dir, &CheckCache { checked_at: now, latest_version: latest.clone() });
    }
    Some(latest)
}

/// The TUI's background check: `Some("0.6.0")` only when that is newer than this build.
/// Off with `CAMU_NO_UPDATE_CHECK=1`.
pub fn available_update(dir: Option<&Path>) -> Option<String> {
    if std::env::var("CAMU_NO_UPDATE_CHECK").is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0") {
        return None;
    }
    let latest = latest_version_cached(dir, crate::cache::now_epoch(), fetch_latest_version)?;
    is_newer(CURRENT_VERSION, &latest).then_some(latest)
}

// ───────────────────────────── camu update ─────────────────────────────

/// How the running `camu` was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    Homebrew,
    Cargo,
}

impl InstallMethod {
    pub fn command(self) -> &'static [&'static str] {
        match self {
            InstallMethod::Homebrew => &["brew", "upgrade", "camu"],
            InstallMethod::Cargo => &["cargo", "install", CRATE_NAME, "--locked"],
        }
    }

    pub fn command_line(self) -> String {
        self.command().join(" ")
    }
}

/// Homebrew prefixes (Apple Silicon, Intel, Linuxbrew); anything else upgrades with cargo.
pub fn detect_install_method(exe: &Path) -> InstallMethod {
    let p = exe.to_string_lossy();
    let brew = p.starts_with("/opt/homebrew/")
        || p.starts_with("/usr/local/Cellar/")
        || p.starts_with("/usr/local/Homebrew/")
        || p.starts_with("/home/linuxbrew/.linuxbrew/")
        || p.contains("/Cellar/camu/");
    if brew { InstallMethod::Homebrew } else { InstallMethod::Cargo }
}

/// What `camu update --check` says about `current` vs `latest`.
pub fn check_message(current: &str, latest: &str) -> String {
    if is_newer(current, latest) {
        format!("camu v{latest} is available (you have v{current}). Run `camu update` to install it.")
    } else {
        format!("camu v{current} is up to date (latest on crates.io: v{latest}).")
    }
}

pub const UPDATE_HELP: &str = "camu update — upgrade camu to the newest release

USAGE
  camu update            upgrade (brew upgrade camu, or cargo install camu-tui --locked)
  camu update --check    only check crates.io and report; changes nothing
";

/// `camu update [--check]`: returns the process exit code.
pub fn run_cli(args: &[String]) -> i32 {
    let mut check_only = false;
    for a in args {
        match a.as_str() {
            "--check" | "-c" => check_only = true,
            "-h" | "--help" => {
                print!("{UPDATE_HELP}");
                return 0;
            }
            other => {
                eprintln!("camu update: unknown option '{other}'\n\n{UPDATE_HELP}");
                return 2;
            }
        }
    }
    let latest = match fetch_latest_version() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("camu update: {e}");
            return 1;
        }
    };
    if let Ok(dir) = crate::config::config_dir() {
        let _ = save_check(&dir, &CheckCache { checked_at: crate::cache::now_epoch(), latest_version: latest.clone() });
    }
    if check_only {
        println!("{}", check_message(CURRENT_VERSION, &latest));
        return 0;
    }
    if !is_newer(CURRENT_VERSION, &latest) {
        println!("camu v{CURRENT_VERSION} is already up to date.");
        return 0;
    }
    install(&latest)
}

/// Runs the upgrade for the detected install method, streaming its output.
pub fn install(latest: &str) -> i32 {
    let exe = std::env::current_exe()
        .ok()
        .map(|p| fs::canonicalize(&p).unwrap_or(p))
        .unwrap_or_default();
    let method = detect_install_method(&exe);
    println!("Updating camu v{CURRENT_VERSION} → v{latest} with `{}`…", method.command_line());
    let cmd = method.command();
    let status = std::process::Command::new(cmd[0]).args(&cmd[1..]).status();
    match status {
        Ok(s) if s.success() => {
            println!("camu is now v{latest}.");
            0
        }
        Ok(s) => {
            eprintln!(
                "`{}` failed ({s}). Run it yourself:\n  {}",
                method.command_line(),
                fallback_hint(method)
            );
            s.code().unwrap_or(1)
        }
        Err(e) => {
            eprintln!("Couldn't run `{}`: {e}. Run it yourself:\n  {}", cmd[0], fallback_hint(method));
            1
        }
    }
}

fn fallback_hint(method: InstallMethod) -> String {
    match method {
        InstallMethod::Homebrew => "brew update && brew upgrade camu".to_string(),
        InstallMethod::Cargo => method.command_line(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::temp_dir;
    use std::cell::Cell;

    #[test]
    fn semver_comparison() {
        assert!(is_newer("0.5.0", "0.6.0"));
        assert!(is_newer("0.5.0", "0.5.1"));
        assert!(is_newer("0.9.9", "0.10.0"), "numeric, not lexical");
        assert!(!is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("0.5.0", "1.0.0"));
        assert!(is_newer("v0.5.0", "v0.5.1"), "leading v");
        assert!(!is_newer("0.5.0", "0.5.0"), "equal");
        assert!(!is_newer("0.6.0", "0.5.9"), "older");
        assert!(!is_newer("1.2.3", "1.2.3+build.7"), "build metadata is ignored");
        // Pre-releases.
        assert!(is_newer("0.6.0-rc.1", "0.6.0"), "release beats its pre-release");
        assert!(!is_newer("0.6.0", "0.6.0-rc.1"));
        assert!(is_newer("0.5.0", "0.6.0-beta.1"));
        assert!(is_newer("0.6.0-alpha", "0.6.0-alpha.1"));
        assert!(is_newer("0.6.0-alpha.1", "0.6.0-beta"));
        assert!(is_newer("0.6.0-beta.2", "0.6.0-beta.11"), "numeric identifiers compare as numbers");
        assert!(is_newer("0.6.0-rc.1", "0.6.0-rc.a"), "numeric < alphanumeric");
        // Junk never claims an update.
        assert!(is_newer("0.5.0", "0.6"), "a missing patch counts as 0");
        for bad in ["", "latest", "1.x.0", "0.6.0-", "0.6.0-a..b", "1.2.3.4"] {
            assert!(!is_newer("0.5.0", bad), "{bad:?}");
            assert!(!is_newer(bad, "0.6.0"), "{bad:?}");
        }
        assert!(!Version::parse("0.6.0-rc.1").unwrap().pre.is_empty());
    }

    #[test]
    fn parses_crates_io_responses() {
        assert_eq!(parse_latest_version(r#"{"crate":{"max_stable_version":"0.6.0"}}"#).unwrap(), "0.6.0");
        let body = r#"{"crate":{"id":"camu-tui","max_version":"0.7.0-rc.1","max_stable_version":"0.6.0",
                       "newest_version":"0.7.0-rc.1"},"versions":[]}"#;
        assert_eq!(parse_latest_version(body).unwrap(), "0.6.0", "stable wins");
        let no_stable = r#"{"crate":{"max_stable_version":null,"newest_version":"0.1.0-alpha"}}"#;
        assert_eq!(parse_latest_version(no_stable).unwrap(), "0.1.0-alpha");
        assert!(parse_latest_version(r#"{"errors":[{"detail":"Not Found"}]}"#).is_err());
        assert!(parse_latest_version(r#"{"crate":{}}"#).is_err());
        assert!(parse_latest_version("<html>").is_err());
    }

    #[test]
    fn check_cache_has_a_24h_ttl() {
        let dir = temp_dir("update-ttl");
        let now = 1_766_000_000;
        let calls = Cell::new(0);
        let fetch = |v: &'static str| {
            let calls = &calls;
            move || {
                calls.set(calls.get() + 1);
                Ok::<_, String>(v.to_string())
            }
        };
        // Nothing cached → fetch and remember.
        assert_eq!(latest_version_cached(Some(&dir), now, fetch("0.6.0")).as_deref(), Some("0.6.0"));
        assert_eq!(calls.get(), 1);
        assert_eq!(load_check(&dir).unwrap(), CheckCache { checked_at: now, latest_version: "0.6.0".into() });
        // Within 24 h → cached, no network.
        let later = now + CHECK_TTL_SECS - 1;
        assert_eq!(latest_version_cached(Some(&dir), later, fetch("0.7.0")).as_deref(), Some("0.6.0"));
        assert_eq!(calls.get(), 1);
        // After 24 h → fetch again.
        let next_day = now + CHECK_TTL_SECS;
        assert_eq!(latest_version_cached(Some(&dir), next_day, fetch("0.7.0")).as_deref(), Some("0.7.0"));
        assert_eq!(calls.get(), 2);
        // A failed check stays quiet and keeps the old cache.
        let failing = || Err::<String, String>("offline".into());
        assert_eq!(latest_version_cached(Some(&dir), next_day + 2 * CHECK_TTL_SECS, failing), None);
        assert_eq!(load_check(&dir).unwrap().latest_version, "0.7.0");
        // Clock went backwards → stale.
        assert!(!CheckCache { checked_at: now, latest_version: "0.6.0".into() }.is_fresh(now - 10));
        // Corrupt file → treated as missing.
        fs::write(dir.join(CHECK_FILE), "nope").unwrap();
        assert!(load_check(&dir).is_none());
        assert_eq!(latest_version_cached(Some(&dir), now, fetch("0.6.1")).as_deref(), Some("0.6.1"));
        // No config dir at all still works (just never caches).
        assert_eq!(latest_version_cached(None, now, fetch("0.6.2")).as_deref(), Some("0.6.2"));
    }

    #[test]
    fn install_method_follows_the_binary_path() {
        let brew = [
            "/opt/homebrew/bin/camu",
            "/opt/homebrew/Cellar/camu/0.6.0/bin/camu",
            "/usr/local/Cellar/camu/0.6.0/bin/camu",
            "/home/linuxbrew/.linuxbrew/bin/camu",
        ];
        for p in brew {
            assert_eq!(detect_install_method(Path::new(p)), InstallMethod::Homebrew, "{p}");
        }
        for p in ["/Users/me/.cargo/bin/camu", "/usr/local/bin/camu", "/home/me/bin/camu"] {
            assert_eq!(detect_install_method(Path::new(p)), InstallMethod::Cargo, "{p}");
        }
        assert_eq!(InstallMethod::Homebrew.command_line(), "brew upgrade camu");
        assert_eq!(InstallMethod::Cargo.command_line(), "cargo install camu-tui --locked");
    }

    #[test]
    fn check_messages() {
        assert_eq!(
            check_message("0.5.0", "0.6.0"),
            "camu v0.6.0 is available (you have v0.5.0). Run `camu update` to install it."
        );
        assert!(check_message("0.6.0", "0.6.0").starts_with("camu v0.6.0 is up to date"));
        assert!(check_message("0.7.0-rc.1", "0.6.0").contains("up to date"));
    }
}
