//! Offline-first local cache: the last data seen from MyCamu, so `camu` opens instantly (even
//! offline) and refreshes in the background.
//!
//! Stored at `~/.config/camu-gatepass-tui/cache.json` (`0600`, written atomically via a temp
//! file + rename, like `config.json`). One snapshot, tagged with the portal (`base_url`) and the
//! student (`stu_id`): a snapshot for another account or portal is never loaded. Every field is
//! `#[serde(default)]`, so older / newer files still load, and a corrupt file is simply ignored.

use crate::academics::{AttendanceLogEntry, AttendanceSummary, DayTimetable, WeekTimetable};
use crate::api::{GatepassRecord, GatepassType};
use crate::leave::{LeaveRecord, LeaveType};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const CACHE_FILE: &str = "cache.json";
/// Schema version written into new snapshots (informational: loading never depends on it).
pub const CACHE_VERSION: u32 = 1;
/// Day timetables kept (most recent dates win), so the file stays compact.
pub const MAX_CACHED_DAYS: usize = 14;
/// Week grids kept (most recent Mondays win).
pub const MAX_CACHED_WEEKS: usize = 4;

/// Everything the TUI shows, as last fetched, for one account on one portal.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub version: u32,
    /// Portal the data came from (normalised: no trailing `/`).
    pub base_url: String,
    /// Student the data belongs to.
    pub stu_id: String,
    /// When the data was last refreshed from MyCamu (Unix epoch seconds).
    pub updated_at: i64,
    pub pass_types: Vec<GatepassType>,
    pub leave_types: Vec<LeaveType>,
    pub passes: Vec<GatepassRecord>,
    pub leaves: Vec<LeaveRecord>,
    pub attendance: Option<AttendanceSummary>,
    /// Attendance logs keyed by subject id.
    pub attendance_logs: BTreeMap<String, Vec<AttendanceLogEntry>>,
    /// Day timetables keyed by `YYYY-MM-DD`.
    pub day_timetables: BTreeMap<String, DayTimetable>,
    /// Week grids keyed by their Monday, `YYYY-MM-DD`.
    pub week_timetables: BTreeMap<String, WeekTimetable>,
}

/// `https://Student.camu.in/` → `https://student.camu.in` (scope comparisons ignore case and `/`).
pub fn normalize_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

impl Snapshot {
    pub fn new(base_url: &str, stu_id: &str, updated_at: i64) -> Self {
        Self {
            version: CACHE_VERSION,
            base_url: normalize_url(base_url),
            stu_id: stu_id.trim().to_string(),
            updated_at,
            ..Self::default()
        }
    }

    /// Whether this snapshot belongs to `stu_id` on `base_url`.
    pub fn matches(&self, base_url: &str, stu_id: &str) -> bool {
        !self.stu_id.is_empty()
            && self.stu_id == stu_id.trim()
            && normalize_url(&self.base_url) == normalize_url(base_url)
    }

    /// Keeps only the newest `MAX_CACHED_DAYS` days and `MAX_CACHED_WEEKS` weeks.
    pub fn prune(&mut self) {
        keep_newest(&mut self.day_timetables, MAX_CACHED_DAYS);
        keep_newest(&mut self.week_timetables, MAX_CACHED_WEEKS);
    }
}

/// `YYYY-MM-DD` keys sort chronologically, so the newest are the last ones.
fn keep_newest<V>(map: &mut BTreeMap<String, V>, cap: usize) {
    while map.len() > cap {
        map.pop_first();
    }
}

pub fn cache_path(dir: &Path) -> PathBuf {
    dir.join(CACHE_FILE)
}

/// The snapshot in `dir` if it exists, parses, and belongs to `stu_id` on `base_url`.
pub fn load_from(dir: &Path, base_url: &str, stu_id: &str) -> Option<Snapshot> {
    let raw = fs::read_to_string(cache_path(dir)).ok()?;
    let snap: Snapshot = serde_json::from_str(&raw).ok()?;
    snap.matches(base_url, stu_id).then_some(snap)
}

/// Atomically writes `snap` (pruned) to `dir/cache.json` with `0600` permissions.
pub fn save_to(dir: &Path, snap: &Snapshot) -> Result<PathBuf, String> {
    let mut snap = snap.clone();
    snap.prune();
    snap.version = CACHE_VERSION;
    let path = cache_path(dir);
    let json = serde_json::to_vec(&snap).map_err(|e| format!("Serialize error: {e}"))?;
    crate::config::write_private_atomic(&path, &json)?;
    Ok(path)
}

/// Deletes `dir/cache.json` (missing is fine).
pub fn clear(dir: &Path) -> Result<(), String> {
    match fs::remove_file(cache_path(dir)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed removing {}: {e}", cache_path(dir).display())),
    }
}

/// Current Unix time in seconds.
pub fn now_epoch() -> i64 {
    chrono::Utc::now().timestamp()
}

/// `just now`, `8m ago`, `2h ago`, `3d ago` — how old `updated_at` is at `now`.
pub fn age_label(updated_at: i64, now: i64) -> String {
    let secs = now.saturating_sub(updated_at).max(0);
    match secs {
        s if s < 60 => "just now".to_string(),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::academics::{DayHoliday, Holiday, Period, SubjectAttendance, WeekClass};
    use crate::config::tests::temp_dir;
    use chrono::NaiveDate;
    use serde_json::json;

    pub fn sample_snapshot() -> Snapshot {
        let mut snap = Snapshot::new("https://student.camu.in", "S1", 1_766_000_000);
        snap.pass_types = vec![serde_json::from_value(json!({"passCd": "WEEK_END_PASS", "code": "Week End"})).unwrap()];
        snap.leave_types = vec![LeaveType { code: "OD".into(), text: "On Duty".into() }];
        snap.passes = vec![
            serde_json::from_value(json!({
                "_id": "p1", "isGatepass": true, "frdt": "2026-12-19T01:00:00Z", "todt": "2026-12-19T23:00:00Z",
                "status": "SUB", "prntAp": "SUB", "passTyNme": "Week End Gate Pass"
            }))
            .unwrap(),
        ];
        snap.leaves = vec![LeaveRecord {
            id: "L1".into(),
            leave_type: "OD".into(),
            start: "2026-12-10T00:00:00Z".into(),
            status: "Approved".into(),
            ..LeaveRecord::default()
        }];
        snap.attendance = Some(AttendanceSummary {
            overall_pct: 81.5,
            overall_present: 163,
            overall_total: 200,
            min_att_per: Some(75.0),
            subjects: vec![SubjectAttendance {
                code: "CS301".into(),
                name: "Operating Systems".into(),
                id: "SUB1".into(),
                percent: 85.0,
                pnt: 34,
                all: 40,
            }],
            ..AttendanceSummary::default()
        });
        snap.attendance_logs.insert(
            "SUB1".into(),
            vec![AttendanceLogEntry {
                for_date: "2026-12-15T00:00:00Z".into(),
                fr_time: "11:00 AM".into(),
                to_time: "11:50 AM".into(),
                present: false,
                ..AttendanceLogEntry::default()
            }],
        );
        snap.day_timetables.insert(
            "2026-12-17".into(),
            DayTimetable {
                periods: vec![Period {
                    id: "PER1".into(),
                    subject: "Operating Systems".into(),
                    start: "2026-12-17T09:00:00".into(),
                    end: "2026-12-17T09:50:00".into(),
                    location: "LH-204".into(),
                    ..Period::default()
                }],
                holidays: vec![Holiday { title: "Founders' Day".into(), ..Holiday::default() }],
            },
        );
        let monday = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        snap.week_timetables.insert(
            "2026-12-14".into(),
            WeekTimetable {
                monday,
                classes: vec![WeekClass { id: "W1".into(), title: "OS".into(), ..WeekClass::default() }],
                holidays: vec![DayHoliday { date: monday, title: "Holiday".into() }],
            },
        );
        snap
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = temp_dir("cache-roundtrip");
        let snap = sample_snapshot();
        let path = save_to(&dir, &snap).unwrap();
        assert!(path.ends_with(CACHE_FILE));
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp file is renamed away");
        let loaded = load_from(&dir, "https://student.camu.in/", "S1").expect("matching snapshot loads");
        assert_eq!(loaded, snap);
        assert_eq!(loaded.passes[0].prnt_ap, "SUB");
        assert_eq!(loaded.attendance.as_ref().unwrap().subjects[0].pnt, 34);
        assert_eq!(loaded.week_timetables["2026-12-14"].holidays[0].title, "Holiday");
    }

    #[cfg(unix)]
    #[test]
    fn cache_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("cache-perms");
        let path = save_to(&dir, &sample_snapshot()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        // Rewrites stay private too.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        save_to(&dir, &sample_snapshot()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn another_account_or_portal_never_loads() {
        let dir = temp_dir("cache-scope");
        save_to(&dir, &sample_snapshot()).unwrap();
        assert!(load_from(&dir, "https://student.camu.in", "S2").is_none(), "other student");
        assert!(load_from(&dir, "https://other.camu.in", "S1").is_none(), "other portal");
        assert!(load_from(&dir, "https://student.camu.in", "").is_none(), "no student");
        assert!(load_from(&dir, "HTTPS://Student.Camu.in/", "S1").is_some(), "case and trailing / ignored");
        let unscoped = Snapshot { stu_id: String::new(), ..sample_snapshot() };
        save_to(&dir, &unscoped).unwrap();
        assert!(load_from(&dir, "https://student.camu.in", "").is_none(), "a snapshot without a student never matches");
    }

    #[test]
    fn corrupt_missing_or_odd_files_fall_back_cleanly() {
        let dir = temp_dir("cache-corrupt");
        assert!(load_from(&dir, "https://student.camu.in", "S1").is_none(), "missing");
        fs::write(cache_path(&dir), "{not json").unwrap();
        assert!(load_from(&dir, "https://student.camu.in", "S1").is_none(), "corrupt");
        fs::write(cache_path(&dir), "[1,2,3]").unwrap();
        assert!(load_from(&dir, "https://student.camu.in", "S1").is_none(), "wrong shape");
        // Older/newer schemas: missing fields default, unknown fields are ignored.
        fs::write(
            cache_path(&dir),
            r#"{"base_url":"https://student.camu.in","stu_id":"S1","updated_at":42,"future_field":{"x":1}}"#,
        )
        .unwrap();
        let snap = load_from(&dir, "https://student.camu.in", "S1").expect("partial snapshot loads");
        assert_eq!(snap.updated_at, 42);
        assert!(snap.passes.is_empty() && snap.attendance.is_none() && snap.day_timetables.is_empty());
        clear(&dir).unwrap();
        assert!(!cache_path(&dir).exists());
        clear(&dir).unwrap();
    }

    #[test]
    fn pruning_caps_days_and_weeks_keeping_the_newest() {
        let dir = temp_dir("cache-prune");
        let mut snap = sample_snapshot();
        let start = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        for i in 0..30 {
            let d = start + chrono::Duration::days(i);
            snap.day_timetables.insert(d.format("%Y-%m-%d").to_string(), DayTimetable::default());
        }
        for i in 0..5 {
            let d = start + chrono::Duration::weeks(i);
            snap.week_timetables.insert(d.format("%Y-%m-%d").to_string(), WeekTimetable::default());
        }
        save_to(&dir, &snap).unwrap();
        let loaded = load_from(&dir, "https://student.camu.in", "S1").unwrap();
        assert_eq!(loaded.day_timetables.len(), MAX_CACHED_DAYS);
        assert_eq!(loaded.week_timetables.len(), MAX_CACHED_WEEKS);
        assert_eq!(loaded.day_timetables.keys().last().unwrap(), "2026-12-17", "newest day kept");
        assert!(!loaded.day_timetables.contains_key("2026-11-01"), "oldest day dropped");
        assert_eq!(loaded.week_timetables.keys().last().unwrap(), "2026-12-14");
        assert!(!loaded.week_timetables.contains_key("2026-11-01"));
    }

    #[test]
    fn human_age_labels() {
        let now = 1_766_000_000;
        assert_eq!(age_label(now, now), "just now");
        assert_eq!(age_label(now - 59, now), "just now");
        assert_eq!(age_label(now + 30, now), "just now", "clock skew never goes negative");
        assert_eq!(age_label(now - 8 * 60, now), "8m ago");
        assert_eq!(age_label(now - 59 * 60, now), "59m ago");
        assert_eq!(age_label(now - 2 * 3600 - 5, now), "2h ago");
        assert_eq!(age_label(now - 3 * 86_400, now), "3d ago");
    }
}
