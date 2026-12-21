//! Unified, persistent user defaults shared by the TUI and the weekly cron job.
//!
//! Stored at `~/.config/camu-gatepass-tui/config.json`. Older installs kept the same
//! settings (minus a few fields) in `cron.json`; that file is read transparently and
//! migrated to `config.json` the first time it is loaded.

use crate::api::{DEFAULT_BASE_URL, parse_flexible_time};
use crate::theme::Theme;
use chrono::{Datelike, Duration, NaiveDate, NaiveTime, Timelike, Weekday};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const CONFIG_FILE: &str = "config.json";
pub const LEGACY_CONFIG_FILE: &str = "cron.json";
pub const MAX_RANGE_DAYS: i64 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DayFilter {
    #[default]
    EveryDay,
    WeekendsOnly,
    WeekdaysOnly,
}

impl DayFilter {
    pub fn matches(self, date: NaiveDate) -> bool {
        let is_weekend = matches!(date.weekday(), Weekday::Sat | Weekday::Sun);
        match self {
            DayFilter::EveryDay => true,
            DayFilter::WeekendsOnly => is_weekend,
            DayFilter::WeekdaysOnly => !is_weekend,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DayFilter::EveryDay => "Every day",
            DayFilter::WeekendsOnly => "Weekends only",
            DayFilter::WeekdaysOnly => "Weekdays only",
        }
    }

    pub fn next(self) -> Self {
        match self {
            DayFilter::EveryDay => DayFilter::WeekendsOnly,
            DayFilter::WeekendsOnly => DayFilter::WeekdaysOnly,
            DayFilter::WeekdaysOnly => DayFilter::EveryDay,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            DayFilter::EveryDay => DayFilter::WeekdaysOnly,
            DayFilter::WeekendsOnly => DayFilter::EveryDay,
            DayFilter::WeekdaysOnly => DayFilter::WeekendsOnly,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyMode {
    #[default]
    PerDay,
    SingleSpan,
}

impl ApplyMode {
    pub fn label(self) -> &'static str {
        match self {
            ApplyMode::PerDay => "One pass per day",
            ApplyMode::SingleSpan => "Single spanning pass",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            ApplyMode::PerDay => ApplyMode::SingleSpan,
            ApplyMode::SingleSpan => ApplyMode::PerDay,
        }
    }
}

/// Every user-tunable default. Missing fields (e.g. from a legacy `cron.json`)
/// fall back to [`Config::default`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub base_url: String,
    pub pass_cd: String,
    pub pass_name: String,
    /// Run view defaults to `today ..= today + default_range_days`.
    pub default_range_days: i64,
    pub from_time: String,
    pub to_time: String,
    pub reason: String,
    pub day_filter: DayFilter,
    pub apply_mode: ApplyMode,
    pub auto_approve: bool,
    pub skip_existing: bool,
    /// Minimum attendance percentage target (default 75%).
    pub min_attendance_pct: u8,
    /// Weekly cron: days after the run day to start (1 = Friday when run on Thursday).
    pub start_offset_days: i64,
    /// Weekly cron: number of consecutive days to cover (7 = Fri..Thu).
    pub num_days: i64,
    /// TUI colour theme (missing in older configs → `default`).
    pub theme: Theme,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            pass_cd: "WEEK_END_PASS".to_string(),
            pass_name: "Week End Gate Pass".to_string(),
            default_range_days: 7,
            from_time: "1:00 AM".to_string(),
            to_time: "11:00 PM".to_string(),
            reason: "outing".to_string(),
            day_filter: DayFilter::EveryDay,
            apply_mode: ApplyMode::PerDay,
            auto_approve: true,
            skip_existing: true,
            min_attendance_pct: 75,
            start_offset_days: 1,
            num_days: 7,
            theme: Theme::Default,
        }
    }
}

impl Config {
    /// Clamp numbers into safe ranges and replace blank strings with defaults.
    pub fn sanitized(mut self) -> Self {
        let d = Config::default();
        let fill = |v: &mut String, fallback: &str| {
            if v.trim().is_empty() {
                *v = fallback.to_string();
            } else {
                *v = v.trim().to_string();
            }
        };
        fill(&mut self.base_url, &d.base_url);
        fill(&mut self.pass_cd, &d.pass_cd);
        fill(&mut self.pass_name, &d.pass_name);
        fill(&mut self.from_time, &d.from_time);
        fill(&mut self.to_time, &d.to_time);
        fill(&mut self.reason, &d.reason);
        self.default_range_days = self.default_range_days.clamp(0, MAX_RANGE_DAYS);
        self.min_attendance_pct = self.min_attendance_pct.clamp(1, 100);
        self.start_offset_days = self.start_offset_days.clamp(0, 14);
        self.num_days = self.num_days.clamp(1, 31);
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        let from = parse_flexible_time(&self.from_time)?;
        let to = parse_flexible_time(&self.to_time)?;
        if self.apply_mode == ApplyMode::PerDay && from >= to {
            return Err("From time must be earlier than To time.".to_string());
        }
        if self.reason.trim().is_empty() {
            return Err("Reason cannot be empty.".to_string());
        }
        if !(0..=MAX_RANGE_DAYS).contains(&self.default_range_days) {
            return Err(format!("Default range must be 0–{MAX_RANGE_DAYS} days."));
        }
        Ok(())
    }

    /// Default Run-view range: `today ..= today + default_range_days`.
    pub fn default_dates(&self, today: NaiveDate) -> (NaiveDate, NaiveDate) {
        (today, today + Duration::days(self.default_range_days.clamp(0, MAX_RANGE_DAYS)))
    }
}

// ───────────────────────────── time selector ─────────────────────────────

const DAY_MINUTES: i64 = 24 * 60;

/// Canonical config form: `1:00 AM`, `11:30 PM` (what `parse_flexible_time` reads back).
pub fn format_time(t: NaiveTime) -> String {
    t.format("%-I:%M %p").to_string()
}

fn minutes_of(t: NaiveTime) -> i64 {
    (t.hour() * 60 + t.minute()) as i64
}

fn from_minutes(m: i64) -> NaiveTime {
    let m = m.rem_euclid(DAY_MINUTES) as u32;
    NaiveTime::from_hms_opt(m / 60, m % 60, 0).unwrap_or(NaiveTime::MIN)
}

/// Steps to the next (`dir > 0`) or previous (`dir < 0`) multiple of `step` minutes,
/// wrapping around midnight. Off-grid times snap onto the grid first (7:10 → 7:30 / 7:00).
pub fn step_time(t: NaiveTime, step: i64, dir: i64) -> NaiveTime {
    let step = step.max(1);
    let m = minutes_of(t);
    let next = if dir >= 0 {
        (m.div_euclid(step) + 1) * step
    } else {
        (m + step - 1).div_euclid(step) * step - step
    };
    from_minutes(next)
}

/// Shifts by a fixed number of minutes (keeps the minute part for whole hours), wrapping.
pub fn shift_time(t: NaiveTime, delta_minutes: i64) -> NaiveTime {
    from_minutes(minutes_of(t) + delta_minutes)
}

/// Forces AM (`Some(false)`), PM (`Some(true)`) or flips it (`None`), keeping h:mm.
pub fn set_meridiem(t: NaiveTime, pm: Option<bool>) -> NaiveTime {
    let is_pm = t.hour() >= 12;
    let want_pm = pm.unwrap_or(!is_pm);
    match (is_pm, want_pm) {
        (false, true) => shift_time(t, 12 * 60),
        (true, false) => shift_time(t, -12 * 60),
        _ => t,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSource {
    /// Loaded from `config.json`.
    File,
    /// Migrated from a legacy `cron.json`.
    Legacy,
    /// Nothing on disk yet — built-in defaults.
    Defaults,
}

pub fn config_dir() -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME environment variable is not set".to_string())?;
    Ok(PathBuf::from(home).join(".config").join("camu-gatepass-tui"))
}

fn read_json(path: &Path) -> Option<Config> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Config>(&raw).ok()
}

/// Loads `config.json` from `dir`, falling back to legacy `cron.json`, then defaults.
pub fn load_from(dir: &Path) -> (Config, ConfigSource) {
    if let Some(cfg) = read_json(&dir.join(CONFIG_FILE)) {
        return (cfg.sanitized(), ConfigSource::File);
    }
    if let Some(cfg) = read_json(&dir.join(LEGACY_CONFIG_FILE)) {
        return (cfg.sanitized(), ConfigSource::Legacy);
    }
    (Config::default(), ConfigSource::Defaults)
}

/// Atomically writes `bytes` to `path` via a unique same-directory temp file + rename.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic_impl(path, bytes, false)
}

/// Atomically writes `bytes` to `path` readable only by the owner (`0600` on Unix from creation).
pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic_impl(path, bytes, true)
}

fn write_atomic_impl(path: &Path, bytes: &[u8], private: bool) -> Result<(), String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|e| format!("Failed creating {}: {e}", dir.display()))?;

    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let pid = std::process::id();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{pid}.{seq}.tmp"));

    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut f = opts.open(&tmp).map_err(|e| format!("Failed writing {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = f.set_permissions(fs::Permissions::from_mode(0o600)) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(format!("Failed chmod 600 on {}: {e}", tmp.display()));
        }
    }
    if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed writing {}: {e}", tmp.display()));
    }
    drop(f);

    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed writing {}: {e}", path.display())
    })
}

/// Atomically writes `config.json` into `dir` (temp file + rename).
pub fn save_to(dir: &Path, cfg: &Config) -> Result<PathBuf, String> {
    let path = dir.join(CONFIG_FILE);
    let json = serde_json::to_string_pretty(cfg).map_err(|e| format!("Serialize error: {e}"))?;
    write_atomic(&path, json.as_bytes())?;
    Ok(path)
}

/// Loads `dir`'s config and, when it came from legacy `cron.json`, writes `config.json`.
pub fn load_and_migrate(dir: &Path) -> Config {
    let (cfg, source) = load_from(dir);
    if source == ConfigSource::Legacy {
        let _ = save_to(dir, &cfg);
    }
    cfg
}

/// Loads the user's config from `~/.config/camu-gatepass-tui`, migrating `cron.json` if needed.
pub fn load() -> Config {
    match config_dir() {
        Ok(dir) => load_and_migrate(&dir),
        Err(_) => Config::default(),
    }
}

pub fn save(cfg: &Config) -> Result<PathBuf, String> {
    save_to(&config_dir()?, cfg)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Unique, empty temp dir per test (no shared HOME mutation).
    pub fn temp_dir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "camu-tui-test-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn defaults_match_spec() {
        let c = Config::default();
        assert_eq!(c.base_url, "https://student.camu.in");
        assert_eq!(c.pass_cd, "WEEK_END_PASS");
        assert_eq!(c.pass_name, "Week End Gate Pass");
        assert_eq!(c.default_range_days, 7);
        assert_eq!(c.from_time, "1:00 AM");
        assert_eq!(c.to_time, "11:00 PM");
        assert_eq!(c.reason, "outing");
        assert_eq!(c.day_filter, DayFilter::EveryDay);
        assert_eq!(c.apply_mode, ApplyMode::PerDay);
        assert!(c.auto_approve && c.skip_existing);
        assert_eq!((c.start_offset_days, c.num_days), (1, 7));
        assert!(c.validate().is_ok());
    }

    #[test]
    fn missing_dir_yields_defaults() {
        let dir = temp_dir("missing").join("nope");
        let (cfg, src) = load_from(&dir);
        assert_eq!(src, ConfigSource::Defaults);
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = temp_dir("roundtrip");
        let cfg = Config {
            reason: "home visit".into(),
            default_range_days: 3,
            day_filter: DayFilter::WeekendsOnly,
            apply_mode: ApplyMode::SingleSpan,
            auto_approve: false,
            ..Config::default()
        };
        let path = save_to(&dir, &cfg).unwrap();
        assert!(path.ends_with(CONFIG_FILE));
        assert!(!dir.join("config.json.tmp").exists());
        let (loaded, src) = load_from(&dir);
        assert_eq!(src, ConfigSource::File);
        assert_eq!(loaded, cfg);
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"weekends_only\""));
        assert!(raw.contains("\"single_span\""));
    }

    #[test]
    fn migrates_legacy_cron_json() {
        let dir = temp_dir("legacy");
        // Exact shape written by v0.1.x (no default_range_days / apply_mode).
        let legacy = r#"{
          "base_url": "https://student.camu.in",
          "pass_cd": "NIGHT_OUT",
          "pass_name": "Night Out",
          "from_time": "6:00 PM",
          "to_time": "11:30 PM",
          "reason": "dinner",
          "day_filter": "weekdays_only",
          "auto_approve": false,
          "skip_existing": true,
          "start_offset_days": 1,
          "num_days": 7
        }"#;
        fs::write(dir.join(LEGACY_CONFIG_FILE), legacy).unwrap();
        let (cfg, src) = load_from(&dir);
        assert_eq!(src, ConfigSource::Legacy);
        assert_eq!(cfg.pass_cd, "NIGHT_OUT");
        assert_eq!(cfg.reason, "dinner");
        assert_eq!(cfg.day_filter, DayFilter::WeekdaysOnly);
        assert!(!cfg.auto_approve);
        assert_eq!(cfg.default_range_days, 7);
        assert_eq!(cfg.apply_mode, ApplyMode::PerDay);

        let migrated = load_and_migrate(&dir);
        assert_eq!(migrated, cfg);
        assert!(dir.join(CONFIG_FILE).is_file());
        assert!(dir.join(LEGACY_CONFIG_FILE).is_file(), "legacy file is left untouched");
        assert_eq!(load_from(&dir).1, ConfigSource::File);
    }

    #[test]
    fn theme_persists_and_old_or_odd_configs_still_load() {
        use crate::theme::Theme;
        let dir = temp_dir("theme");
        // A v0.4 config.json has no "theme" key.
        fs::write(dir.join(CONFIG_FILE), r#"{"reason":"dinner","min_attendance_pct":80}"#).unwrap();
        let (cfg, src) = load_from(&dir);
        assert_eq!((src, cfg.theme, cfg.reason.as_str()), (ConfigSource::File, Theme::Default, "dinner"));
        for t in Theme::ALL {
            save_to(&dir, &Config { theme: t, ..cfg.clone() }).unwrap();
            assert_eq!(load_from(&dir).0.theme, t);
        }
        // An unknown theme name only resets the theme, not the rest of the config.
        fs::write(dir.join(CONFIG_FILE), r#"{"reason":"dinner","theme":"solarized"}"#).unwrap();
        let (cfg, src) = load_from(&dir);
        assert_eq!((src, cfg.theme, cfg.reason.as_str()), (ConfigSource::File, Theme::Default, "dinner"));
        fs::write(dir.join(CONFIG_FILE), r#"{"theme":"Catppuccin Mocha"}"#).unwrap();
        assert_eq!(load_from(&dir).0.theme, Theme::CatppuccinMocha);
    }

    #[test]
    fn config_json_wins_over_legacy() {
        let dir = temp_dir("precedence");
        fs::write(dir.join(LEGACY_CONFIG_FILE), r#"{"reason":"old"}"#).unwrap();
        save_to(&dir, &Config { reason: "new".into(), ..Config::default() }).unwrap();
        assert_eq!(load_from(&dir).0.reason, "new");
    }

    #[test]
    fn partial_and_out_of_range_values_are_sanitized() {
        let dir = temp_dir("sanitize");
        fs::write(
            dir.join(CONFIG_FILE),
            r#"{"reason":"  ","default_range_days":500,"num_days":0,"from_time":""}"#,
        )
        .unwrap();
        let (cfg, _) = load_from(&dir);
        assert_eq!(cfg.reason, "outing");
        assert_eq!(cfg.default_range_days, MAX_RANGE_DAYS);
        assert_eq!(cfg.num_days, 1);
        assert_eq!(cfg.from_time, "1:00 AM");
        assert_eq!(cfg.to_time, "11:00 PM");
    }

    #[test]
    fn corrupt_config_falls_back() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join(CONFIG_FILE), "{not json").unwrap();
        assert_eq!(load_from(&dir), (Config::default(), ConfigSource::Defaults));
    }

    #[test]
    fn validation_rejects_bad_values() {
        let bad_time = Config { from_time: "25:99".into(), ..Config::default() };
        assert!(bad_time.validate().is_err());
        let inverted = Config { from_time: "11:00 PM".into(), to_time: "1:00 AM".into(), ..Config::default() };
        assert!(inverted.validate().is_err());
        let span_ok = Config { apply_mode: ApplyMode::SingleSpan, ..inverted };
        assert!(span_ok.validate().is_ok());
    }

    #[test]
    fn default_dates_use_range() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let cfg = Config { default_range_days: 3, ..Config::default() };
        assert_eq!(cfg.default_dates(today), (today, NaiveDate::from_ymd_opt(2026, 12, 20).unwrap()));
    }

    #[test]
    fn time_selector_steps_snap_and_wrap() {
        let t = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        // ±30 min on the grid.
        assert_eq!(step_time(t(1, 0), 30, 1), t(1, 30));
        assert_eq!(step_time(t(1, 0), 30, -1), t(0, 30));
        // Off-grid values snap first.
        assert_eq!(step_time(t(7, 10), 30, 1), t(7, 30));
        assert_eq!(step_time(t(7, 10), 30, -1), t(7, 0));
        assert_eq!(step_time(t(7, 10), 15, 1), t(7, 15));
        assert_eq!(step_time(t(7, 45), 15, -1), t(7, 30));
        // Wraparound in both directions.
        assert_eq!(step_time(t(23, 30), 30, 1), t(0, 0));
        assert_eq!(step_time(t(0, 0), 30, -1), t(23, 30));
        assert_eq!(step_time(t(23, 45), 15, 1), t(0, 0));
        assert_eq!(step_time(t(0, 0), 15, -1), t(23, 45));
        // Whole hours keep the minutes.
        assert_eq!(shift_time(t(7, 10), 60), t(8, 10));
        assert_eq!(shift_time(t(0, 20), -60), t(23, 20));
        // AM/PM.
        assert_eq!(set_meridiem(t(1, 0), None), t(13, 0));
        assert_eq!(set_meridiem(t(13, 0), None), t(1, 0));
        assert_eq!(set_meridiem(t(12, 0), None), t(0, 0), "noon ↔ midnight");
        assert_eq!(set_meridiem(t(9, 30), Some(false)), t(9, 30));
        assert_eq!(set_meridiem(t(9, 30), Some(true)), t(21, 30));
        assert_eq!(set_meridiem(t(21, 30), Some(false)), t(9, 30));
        // Canonical format round-trips through parse_flexible_time.
        for m in (0..DAY_MINUTES).step_by(15) {
            let tm = from_minutes(m);
            let s = format_time(tm);
            assert_eq!(parse_flexible_time(&s).unwrap(), tm, "{s}");
        }
        assert_eq!(format_time(t(0, 0)), "12:00 AM");
        assert_eq!(format_time(t(23, 0)), "11:00 PM");
    }

    #[test]
    fn day_filter_cycles_and_matches() {
        let sat = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
        let mon = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        assert!(DayFilter::WeekendsOnly.matches(sat) && !DayFilter::WeekendsOnly.matches(mon));
        assert!(DayFilter::WeekdaysOnly.matches(mon) && !DayFilter::WeekdaysOnly.matches(sat));
        let f = DayFilter::EveryDay;
        assert_eq!(f.next().next().next(), f);
        assert_eq!(f.next().prev(), f);
    }

    #[test]
    fn write_private_atomic_round_trips_and_handles_concurrency() {
        let dir = temp_dir("atomic-private");
        let target = dir.join("secret.json");

        write_private_atomic(&target, br#"{"v":1}"#).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), r#"{"v":1}"#);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o600);
            fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
            write_private_atomic(&target, br#"{"v":2}"#).unwrap();
            assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o600);
        }

        let handles: Vec<_> = (0..8)
            .map(|i| {
                let target = target.clone();
                std::thread::spawn(move || {
                    for j in 0..10 {
                        let body = format!(r#"{{"thread":{i},"iter":{j}}}"#);
                        write_private_atomic(&target, body.as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let final_content = fs::read_to_string(&target).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&final_content).unwrap();
        assert!(parsed.get("thread").is_some() && parsed.get("iter").is_some());

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temp files left behind");
    }
}
