//! `camu bar`: a one-shot status line for menu bars and status lines (SwiftBar / xbar,
//! SketchyBar, tmux, Waybar …).
//!
//! Status bars poll every few seconds, so MyCamu is never asked directly: the day's timetable,
//! attendance and pending-pass count live in `~/.config/camu-gatepass-tui/bar-cache.json`
//! (`0600`) and are refreshed at most once per `--ttl` (default 5 minutes). The line itself is
//! recomputed from the cache on every call, so "in 14m" keeps counting down between fetches.
//! A failed refresh backs off for at least a minute and keeps showing the old data marked `~`;
//! every failure is a normal one-line output with exit code 0, so a bar never breaks.

use crate::academics::{AttendanceSummary, DayTimetable, Margin, attendance_margin, fmt_minutes, parse_clock};
use crate::api;
use crate::config::{self, Config};
use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveTime, SecondsFormat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

pub const CACHE_FILE: &str = "bar-cache.json";
pub const LOCK_FILE: &str = "bar-cache.lock";
pub const DEFAULT_TTL: u64 = 300;
/// A failed refresh is not retried sooner than this, whatever `--ttl` says (HTTP 429 guard).
pub const MIN_RETRY_SECS: i64 = 60;
/// A lock older than this belongs to a crashed / hung process and is taken over.
const LOCK_STALE_SECS: u64 = 60;
const CACHE_VERSION: u32 = 1;

pub const USAGE: &str = "USAGE
  camu bar [--json | --swiftbar] [--ttl SECS] [--no-cache]

  (no flag)       one line: `Next: Operating Systems in 14m · LH-204 | Att: 81.4%`
  --json          structured JSON (text, state, class, attendance, pending_passes, cached, updated_at)
  --swiftbar      SwiftBar / xbar plugin output (title, then a dropdown)
  --ttl SECS      refresh MyCamu at most once per SECS (default 300); polling is served from
                  ~/.config/camu-gatepass-tui/bar-cache.json
  --no-cache      refresh now (still reuses the saved session; never signs in from scratch
                  unless CAMU_EMAIL / CAMU_PASSWORD are set and the session has expired)
";

// ───────────────────────────── options ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Plain,
    Json,
    SwiftBar,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opts {
    pub format: Format,
    pub ttl: u64,
    pub no_cache: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self { format: Format::Plain, ttl: DEFAULT_TTL, no_cache: false }
    }
}

/// `camu bar …` or `camu --bar …`.
pub fn is_invocation(args: &[String]) -> bool {
    args.get(1).is_some_and(|a| a == "bar") || args.iter().skip(1).any(|a| a == "--bar")
}

pub enum Parsed {
    Run(Opts),
    Help,
}

/// Parses everything after the program name (`bar` / `--bar` themselves are skipped).
pub fn parse_args(args: &[String]) -> Result<Parsed, String> {
    let mut opts = Opts::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "bar" | "--bar" => {}
            "--json" => opts.format = Format::Json,
            "--swiftbar" | "--xbar" => opts.format = Format::SwiftBar,
            "--plain" => opts.format = Format::Plain,
            "--no-cache" => opts.no_cache = true,
            "-h" | "--help" => return Ok(Parsed::Help),
            "--ttl" => {
                let v = it.next().ok_or("--ttl needs a number of seconds")?;
                opts.ttl = parse_ttl(v)?;
            }
            other => match other.strip_prefix("--ttl=") {
                Some(v) => opts.ttl = parse_ttl(v)?,
                None => return Err(format!("unknown option '{other}'")),
            },
        }
    }
    Ok(Parsed::Run(opts))
}

fn parse_ttl(v: &str) -> Result<u64, String> {
    v.trim()
        .trim_end_matches('s')
        .parse::<u64>()
        .map_err(|_| format!("--ttl expects seconds, got '{v}'"))
}

// ───────────────────────────── cache ─────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BarPeriod {
    pub subject: String,
    #[serde(default)]
    pub room: String,
    /// `HH:MM` (24h), empty when unknown.
    #[serde(default)]
    pub start: String,
    #[serde(default)]
    pub end: String,
    #[serde(default)]
    pub cancelled: bool,
}

impl BarPeriod {
    pub fn start_time(&self) -> Option<NaiveTime> {
        parse_clock(&self.start)
    }

    pub fn end_time(&self) -> Option<NaiveTime> {
        parse_clock(&self.end)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BarSubject {
    pub name: String,
    pub present: u32,
    pub total: u32,
    pub pct: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BarAttendance {
    pub overall_pct: f64,
    pub present: u32,
    pub total: u32,
    #[serde(default)]
    pub subjects: Vec<BarSubject>,
}

/// Everything the bar needs from one refresh.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// `YYYY-MM-DD` the timetable is for.
    pub date: String,
    #[serde(default)]
    pub student: String,
    #[serde(default)]
    pub periods: Vec<BarPeriod>,
    #[serde(default)]
    pub holidays: Vec<String>,
    #[serde(default)]
    pub attendance: Option<BarAttendance>,
    #[serde(default)]
    pub pending_passes: usize,
}

impl Snapshot {
    pub fn build(
        date: NaiveDate,
        student: &str,
        day: &DayTimetable,
        att: Option<&AttendanceSummary>,
        pending_passes: usize,
    ) -> Self {
        let hhmm = |t: Option<NaiveTime>| t.map(|t| t.format("%H:%M").to_string()).unwrap_or_default();
        let periods = day
            .periods
            .iter()
            .map(|p| {
                let (s, e) = p.slot();
                BarPeriod {
                    subject: p.title().to_string(),
                    room: p.location.trim().to_string(),
                    start: hhmm(s),
                    end: hhmm(e),
                    cancelled: p.is_cancelled(),
                }
            })
            .collect();
        let holidays = day
            .holidays
            .iter()
            .map(|h| if h.title.is_empty() { h.event_type.clone() } else { h.title.clone() })
            .collect();
        let attendance = att.map(|a| BarAttendance {
            overall_pct: a.overall(),
            present: a.overall_present,
            total: a.overall_total,
            subjects: a
                .subjects
                .iter()
                .map(|s| BarSubject { name: s.label().to_string(), present: s.pnt, total: s.all, pct: s.pct() })
                .collect(),
        });
        Self {
            date: date.format("%Y-%m-%d").to_string(),
            student: student.to_string(),
            periods,
            holidays,
            attendance,
            pending_passes,
        }
    }

    pub fn day(&self) -> Option<NaiveDate> {
        NaiveDate::parse_from_str(&self.date, "%Y-%m-%d").ok()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarCache {
    pub version: u32,
    /// Unix seconds of the last successful refresh.
    pub fetched_at: Option<i64>,
    pub snapshot: Option<Snapshot>,
    /// Unix seconds of the last failed refresh (cleared by a successful one).
    pub failed_at: Option<i64>,
    pub last_error: Option<String>,
}

pub fn cache_path(dir: &Path) -> PathBuf {
    dir.join(CACHE_FILE)
}

pub fn load_cache(dir: &Path) -> Option<BarCache> {
    let raw = fs::read_to_string(cache_path(dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Atomic, `0600` write (temp file + rename).
pub fn save_cache(dir: &Path, cache: &BarCache) -> Result<(), String> {
    let path = cache_path(dir);
    let json = serde_json::to_string_pretty(cache).map_err(|e| format!("Serialize error: {e}"))?;
    config::write_private_atomic(&path, json.as_bytes())
}

/// Held while one process refreshes, so bars polling in parallel don't all hit MyCamu.
struct RefreshLock(PathBuf);

impl RefreshLock {
    fn acquire(dir: &Path) -> Option<Self> {
        let path = dir.join(LOCK_FILE);
        let _ = fs::create_dir_all(dir);
        let try_create = || fs::OpenOptions::new().write(true).create_new(true).open(&path).is_ok();
        if try_create() {
            return Some(Self(path));
        }
        let stale = fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_none_or(|age| age.as_secs() >= LOCK_STALE_SECS);
        if stale {
            let _ = fs::remove_file(&path);
            if try_create() {
                return Some(Self(path));
            }
        }
        None
    }
}

impl Drop for RefreshLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Refreshed from MyCamu during this call.
    Live,
    /// Served from a cache younger than the TTL (or another process is refreshing it).
    Cached,
    /// The last refresh failed; showing whatever the cache still has.
    Stale,
}

#[derive(Debug, Clone)]
pub struct Obtained {
    pub cache: BarCache,
    pub freshness: Freshness,
    pub error: Option<String>,
}

/// Returns the cached snapshot when it is for today and younger than `ttl`; otherwise calls
/// `fetch` (at most one process at a time, and not again within [`MIN_RETRY_SECS`] of a
/// failure) and stores the result. `--no-cache` skips the TTL and the retry back-off.
pub fn obtain(
    dir: &Path,
    opts: &Opts,
    now: DateTime<FixedOffset>,
    fetch: impl FnOnce() -> Result<Snapshot, String>,
) -> Obtained {
    let ts = now.timestamp();
    let today = now.date_naive();
    let mut cache = load_cache(dir).unwrap_or_default();
    let for_today = cache.snapshot.as_ref().and_then(Snapshot::day) == Some(today);

    if !opts.no_cache {
        let age = cache.fetched_at.map(|t| ts - t);
        if for_today && age.is_some_and(|a| (0..opts.ttl as i64).contains(&a)) {
            let freshness = if cache.failed_at.is_some() { Freshness::Stale } else { Freshness::Cached };
            let error = cache.last_error.clone();
            return Obtained { cache, freshness, error };
        }
        let backoff = (opts.ttl as i64).max(MIN_RETRY_SECS);
        if cache.failed_at.is_some_and(|f| (0..backoff).contains(&(ts - f))) {
            let error = cache.last_error.clone();
            return Obtained { cache, freshness: Freshness::Stale, error };
        }
    }

    let lock = RefreshLock::acquire(dir);
    if lock.is_none() && !opts.no_cache {
        // Someone else is refreshing right now: show what we have.
        let (freshness, error) = if cache.snapshot.is_some() {
            (Freshness::Cached, None)
        } else {
            (Freshness::Stale, Some("refresh in progress".to_string()))
        };
        return Obtained { cache, freshness, error };
    }

    let result = fetch();
    let obtained = match result {
        Ok(snapshot) => {
            cache = BarCache {
                version: CACHE_VERSION,
                fetched_at: Some(ts),
                snapshot: Some(snapshot),
                failed_at: None,
                last_error: None,
            };
            Obtained { cache: cache.clone(), freshness: Freshness::Live, error: None }
        }
        Err(e) => {
            cache.version = CACHE_VERSION;
            cache.failed_at = Some(ts);
            cache.last_error = Some(e.clone());
            Obtained { cache: cache.clone(), freshness: Freshness::Stale, error: Some(e) }
        }
    };
    let _ = save_cache(dir, &cache);
    drop(lock);
    obtained
}

// ───────────────────────────── status ─────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Now,
    Next,
    Done,
    Holiday,
    Free,
    Offline,
}

impl State {
    pub fn key(self) -> &'static str {
        match self {
            State::Now => "now",
            State::Next => "next",
            State::Done => "done",
            State::Holiday => "holiday",
            State::Free => "free",
            State::Offline => "offline",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClassInfo {
    pub subject: String,
    pub room: String,
    pub start: NaiveTime,
    pub end: Option<NaiveTime>,
    /// Minutes until it starts (0 once running).
    pub in_minutes: i64,
    /// Minutes until it ends, while running.
    pub left_minutes: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubjectMargin {
    pub name: String,
    pub pct: f64,
    pub margin: Margin,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AttInfo {
    pub overall_pct: f64,
    pub present: u32,
    pub total: u32,
    pub min_pct: u8,
    pub subjects: Vec<SubjectMargin>,
}

impl AttInfo {
    pub fn below(&self) -> impl Iterator<Item = &SubjectMargin> {
        self.subjects
            .iter()
            .filter(|s| matches!(s.margin, Margin::Attend(_) | Margin::Unreachable))
    }

    pub fn below_target(&self) -> usize {
        self.below().count()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub state: State,
    pub date: NaiveDate,
    pub now: NaiveTime,
    pub class: Option<ClassInfo>,
    pub holiday: Option<String>,
    /// Today's periods (empty when offline).
    pub periods: Vec<BarPeriod>,
    pub attendance: Option<AttInfo>,
    pub pending_passes: Option<usize>,
    pub cached: bool,
    /// The last refresh failed (or the data is from another day): text is marked `~`.
    pub stale: bool,
    pub updated_at: Option<DateTime<FixedOffset>>,
    pub error: Option<String>,
}

/// Minutes from `a` to `b`, rounded up (13m 20s → 14m).
fn minutes_until(a: NaiveTime, b: NaiveTime) -> i64 {
    let secs = (b - a).num_seconds();
    (secs + 59).div_euclid(60)
}

pub fn status(obtained: &Obtained, now: DateTime<FixedOffset>, min_pct: u8) -> Status {
    let today = now.date_naive();
    let clock = now.time();
    let cache = &obtained.cache;
    let snap = cache.snapshot.as_ref();
    let attendance = snap.and_then(|s| s.attendance.as_ref()).map(|a| AttInfo {
        overall_pct: a.overall_pct,
        present: a.present,
        total: a.total,
        min_pct,
        subjects: a
            .subjects
            .iter()
            .map(|s| SubjectMargin {
                name: s.name.clone(),
                pct: s.pct,
                margin: attendance_margin(s.present, s.total, f64::from(min_pct)),
            })
            .collect(),
    });
    let for_today = snap.filter(|s| s.day() == Some(today));
    let mut st = Status {
        state: State::Offline,
        date: today,
        now: clock,
        class: None,
        holiday: None,
        periods: Vec::new(),
        attendance,
        pending_passes: snap.map(|s| s.pending_passes),
        // Served from bar-cache.json rather than refreshed during this call.
        cached: obtained.freshness == Freshness::Cached || (obtained.freshness == Freshness::Stale && snap.is_some()),
        stale: obtained.freshness == Freshness::Stale && snap.is_some(),
        updated_at: cache
            .fetched_at
            .and_then(|t| DateTime::from_timestamp(t, 0))
            .map(|t| t.with_timezone(now.offset())),
        error: obtained.error.clone(),
    };
    let Some(snap) = for_today else {
        // Yesterday's (or no) data: attendance is still worth showing, but marked stale.
        st.stale = snap.is_some();
        return st;
    };
    st.periods = snap.periods.clone();
    if let Some(h) = snap.holidays.first() {
        st.state = State::Holiday;
        st.holiday = Some(h.clone());
        return st;
    }
    let live: Vec<&BarPeriod> = snap.periods.iter().filter(|p| !p.cancelled).collect();
    if live.is_empty() {
        st.state = State::Free;
        return st;
    }
    let info = |p: &BarPeriod, start: NaiveTime| ClassInfo {
        subject: p.subject.clone(),
        room: p.room.clone(),
        start,
        end: p.end_time(),
        in_minutes: minutes_until(clock, start).max(0),
        left_minutes: p.end_time().filter(|&e| start <= clock && clock < e).map(|e| minutes_until(clock, e)),
    };
    if let Some((p, s)) = live.iter().find_map(|p| {
        let (s, e) = (p.start_time()?, p.end_time()?);
        (s <= clock && clock < e).then_some((*p, s))
    }) {
        st.state = State::Now;
        st.class = Some(info(p, s));
    } else if let Some((p, s)) = live
        .iter()
        .filter_map(|p| Some((*p, p.start_time()?)))
        .filter(|(_, s)| *s > clock)
        .min_by_key(|(_, s)| *s)
    {
        st.state = State::Next;
        st.class = Some(info(p, s));
    } else {
        st.state = State::Done;
    }
    st
}

// ───────────────────────────── formatting ─────────────────────────────

fn fmt_pct(v: f64) -> String {
    format!("{v:.1}%")
}

/// `09:00 AM` (zero-padded, as in the JSON schema).
fn fmt_json_clock(t: NaiveTime) -> String {
    t.format("%I:%M %p").to_string()
}

/// `9:00 – 9:50 AM` style range for menus.
fn fmt_period_range(p: &BarPeriod) -> String {
    match (p.start_time(), p.end_time()) {
        (Some(s), Some(e)) => crate::academics::fmt_range(s, e),
        (Some(s), None) => crate::academics::fmt_clock(s),
        _ => "—".to_string(),
    }
}

/// What a failed / missing refresh looks like when there is nothing else to show.
pub fn offline_label(error: Option<&str>) -> &'static str {
    let e = error.unwrap_or("").to_ascii_lowercase();
    if e.contains("429") || e.contains("rate") {
        "camu: rate-limited"
    } else if e.contains("in progress") {
        "camu: loading…"
    } else if e.is_empty()
        || e.contains("no cached session")
        || e.contains("rejected")
        || e.contains("401")
        || e.contains("403")
        || e.contains("sign in")
        || e.contains("cached session is for")
    {
        "camu: sign in"
    } else {
        "camu: offline"
    }
}

/// `Operating Systems` → `OS`, `Database Management Systems` → `DMS`; short names stay.
pub fn short_subject(name: &str) -> String {
    let name = name.trim();
    if name.chars().count() <= 12 {
        return name.to_string();
    }
    const SKIP: [&str; 9] = ["and", "of", "the", "&", "for", "in", "to", "with", "-"];
    let abbr: String = name
        .split_whitespace()
        .filter(|w| !SKIP.contains(&w.to_ascii_lowercase().as_str()))
        .map(|w| {
            let letters: String = w.chars().filter(|c| c.is_alphanumeric()).collect();
            if letters.len() > 1 && letters.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
                letters // keep acronyms / numerals (AI, II, DBMS)
            } else {
                letters.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default()
            }
        })
        .collect();
    if abbr.chars().count() >= 2 {
        abbr
    } else {
        crate::ui::truncate(name, 12)
    }
}

fn room_suffix(room: &str) -> String {
    if room.is_empty() { String::new() } else { format!(" · {room}") }
}

/// The one-line output (also `text` in `--json`).
pub fn plain(st: &Status) -> String {
    let mut out = String::new();
    if st.stale {
        out.push('~');
    }
    let att = st.attendance.as_ref();
    let att_sep = match st.state {
        State::Done => " · ",
        _ => " | ",
    };
    match (st.state, st.class.as_ref()) {
        (State::Now, Some(c)) => {
            let left = c.left_minutes.map(|m| format!(" ({} left)", fmt_minutes(m))).unwrap_or_default();
            out.push_str(&format!("Now: {}{left}{}", c.subject, room_suffix(&c.room)));
        }
        (State::Next, Some(c)) => {
            out.push_str(&format!("Next: {} in {}{}", c.subject, fmt_minutes(c.in_minutes), room_suffix(&c.room)));
        }
        (State::Holiday, _) => out.push_str(&format!("Holiday: {}", st.holiday.as_deref().unwrap_or("today"))),
        (State::Done, _) => out.push_str("Classes done"),
        (State::Free, _) => out.push_str("No classes today"),
        _ => out.push_str(offline_label(st.error.as_deref())),
    }
    if let Some(a) = att {
        out.push_str(&format!("{att_sep}Att: {}", fmt_pct(a.overall_pct)));
        let n = a.below_target();
        if n > 0 && matches!(st.state, State::Done | State::Holiday | State::Free | State::Offline) {
            out.push_str(&format!(" · {n} below {}%", a.min_pct));
        }
    }
    if let Some(n) = st.pending_passes.filter(|&n| n > 0) {
        out.push_str(&format!(" · {n} pending"));
    }
    out
}

pub fn json(st: &Status) -> Value {
    let class = st.class.as_ref().map(|c| {
        json!({
            "subject": c.subject,
            "room": if c.room.is_empty() { Value::Null } else { Value::from(c.room.clone()) },
            "start": fmt_json_clock(c.start),
            "end": c.end.map(fmt_json_clock),
            "in_minutes": c.in_minutes,
            "left_minutes": c.left_minutes,
        })
    });
    let attendance = st.attendance.as_ref().map(|a| {
        json!({
            "overall_pct": (a.overall_pct * 10.0).round() / 10.0,
            "present": a.present,
            "total": a.total,
            "min_pct": a.min_pct,
            "below_target": a.below_target(),
        })
    });
    json!({
        "text": plain(st),
        "state": st.state.key(),
        "class": class,
        "holiday": st.holiday,
        "attendance": attendance,
        "pending_passes": st.pending_passes,
        "cached": st.cached,
        "stale": st.stale,
        "updated_at": st.updated_at.map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, false)),
        "error": st.error,
    })
}

/// SwiftBar / xbar treat `|` as the parameter separator and newlines as items.
fn menu_text(s: &str) -> String {
    s.replace('|', "¦").replace(['\n', '\r'], " ")
}

/// Menu bar title: `OS in 14m · 81.4%`, `Now: OS (22m) · 81.4%`, `Done · 81.4%`.
pub fn swiftbar_title(st: &Status) -> String {
    let mut t = String::new();
    if st.stale {
        t.push('~');
    }
    match (st.state, st.class.as_ref()) {
        (State::Now, Some(c)) => {
            let left = c.left_minutes.map(|m| format!(" ({})", fmt_minutes(m))).unwrap_or_default();
            t.push_str(&format!("Now: {}{left}", short_subject(&c.subject)));
        }
        (State::Next, Some(c)) => t.push_str(&format!("{} in {}", short_subject(&c.subject), fmt_minutes(c.in_minutes))),
        (State::Holiday, _) => t.push_str("Holiday"),
        (State::Done, _) => t.push_str("Done"),
        (State::Free, _) => t.push_str("Free"),
        _ => t.push_str(offline_label(st.error.as_deref())),
    }
    if let Some(a) = &st.attendance {
        t.push_str(&format!(" · {}", fmt_pct(a.overall_pct)));
    }
    if let Some(n) = st.pending_passes.filter(|&n| n > 0) {
        t.push_str(&format!(" · {n} pending"));
    }
    menu_text(&t)
}

fn margin_text(m: Margin) -> String {
    match m {
        Margin::NoClasses => "no classes yet".to_string(),
        Margin::CanSkip(0) => "on the edge".to_string(),
        Margin::CanSkip(k) => format!("can skip {k}"),
        Margin::Attend(k) => format!("attend {k} more"),
        Margin::Unreachable => "can't recover".to_string(),
    }
}

/// The full SwiftBar / xbar plugin output. `exe` is what "Open Camu TUI" runs.
pub fn swiftbar(st: &Status, exe: &str) -> String {
    let mut out = vec![swiftbar_title(st), "---".to_string()];
    out.push(format!("Today · {} | size=12", st.date.format("%a %d %b")));
    if let Some(h) = &st.holiday {
        out.push(menu_text(&format!("Holiday: {h}")));
    } else if st.state == State::Offline {
        out.push(format!("{} | color=gray", offline_label(st.error.as_deref())));
    } else if st.periods.is_empty() {
        out.push("No classes today | color=gray".to_string());
    }
    for p in &st.periods {
        let (s, e) = (p.start_time(), p.end_time());
        let running = !p.cancelled && matches!((s, e), (Some(s), Some(e)) if s <= st.now && st.now < e);
        let over = e.is_some_and(|e| e <= st.now);
        let mark = if p.cancelled {
            "✕"
        } else if running {
            "●"
        } else if over {
            "✓"
        } else {
            "○"
        };
        let mut line = format!("{mark} {}  {}{}", fmt_period_range(p), p.subject, room_suffix(&p.room));
        if p.cancelled {
            line.push_str(" (cancelled)");
        }
        let params = if p.cancelled || over { " | color=gray" } else { "" };
        out.push(format!("{}{params}", menu_text(&line)));
    }
    out.push("---".to_string());
    match &st.attendance {
        Some(a) => {
            out.push(format!(
                "Attendance {} ({}/{}) · min {}%",
                fmt_pct(a.overall_pct),
                a.present,
                a.total,
                a.min_pct
            ));
            let below: Vec<&SubjectMargin> = a.below().collect();
            if below.is_empty() {
                out.push(format!("✓ Every subject at or above {}% | color=green", a.min_pct));
            }
            for s in below {
                out.push(format!(
                    "{} | color=red",
                    menu_text(&format!("⚠ {} {} · {}", s.name, fmt_pct(s.pct), margin_text(s.margin)))
                ));
            }
            if !a.subjects.is_empty() {
                out.push("All subjects".to_string());
                for s in &a.subjects {
                    out.push(format!(
                        "--{}",
                        menu_text(&format!("{} {} · {}", s.name, fmt_pct(s.pct), margin_text(s.margin)))
                    ));
                }
            }
        }
        None => out.push("Attendance unavailable | color=gray".to_string()),
    }
    if let Some(n) = st.pending_passes.filter(|&n| n > 0) {
        out.push(format!("{n} gate pass{} awaiting approval", if n == 1 { "" } else { "es" }));
    }
    if let Some(t) = st.updated_at {
        let mut note = format!("Updated {}", t.format("%-I:%M %p"));
        if st.stale {
            note.push_str(&format!(" · {}", offline_label(st.error.as_deref()).trim_start_matches("camu: ")));
        }
        out.push(format!("{note} | color=gray size=11"));
    }
    out.push("---".to_string());
    out.push(format!("Open Camu TUI | bash={} terminal=true", menu_text(exe).replace(' ', "\\ ")));
    out.push("Refresh | refresh=true".to_string());
    out.join("\n")
}

pub fn render(st: &Status, format: Format, exe: &str) -> String {
    match format {
        Format::Plain => plain(st),
        Format::Json => json(st).to_string(),
        Format::SwiftBar => swiftbar(st, exe),
    }
}

// ───────────────────────────── live refresh ─────────────────────────────

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// One refresh from MyCamu, reusing `session.json` (never `/login/validate` while it works).
fn live_fetch(cfg: &Config, today: NaiveDate) -> Result<Snapshot, String> {
    let base_url = env_nonempty("CAMU_BASE_URL").unwrap_or_else(|| cfg.base_url.clone());
    let email = env_nonempty("CAMU_EMAIL").or_else(|| env_nonempty("CAMU_PARENT_EMAIL"));
    let password = env_nonempty("CAMU_PASSWORD").or_else(|| env_nonempty("CAMU_PARENT_PASSWORD"));
    let (client, ctx, book) = match (email, password) {
        (Some(e), Some(p)) => {
            let (c, ctx, book, _reused) = api::login_or_restore_book(&base_url, &e, &p)?;
            (c, ctx, book)
        }
        _ => {
            let (c, ctx, book, _email) = api::restore_saved_session_book(Some(&base_url))?;
            (c, ctx, book)
        }
    };
    if !ctx.has_program_meta() {
        return Err("Session lacks program details — sign in once in camu.".to_string());
    }
    let (day_res, att) = std::thread::scope(|s| {
        let att_handle = s.spawn(|| client.get_attendance(&ctx).ok());
        let day_res = client.get_timetable(&ctx, today);
        let att = att_handle.join().ok().flatten();
        (day_res, att)
    });
    let day = day_res?;
    let pending = book.passes.iter().filter(|r| r.needs_parent_approval()).count();
    Ok(Snapshot::build(today, &ctx.student_name, &day, att.as_ref(), pending))
}

/// `camu bar …`: returns what to print on stdout and the exit code. Never fails on network
/// or session problems (those become the output line); only bad flags exit non-zero.
pub fn run(args: &[String]) -> (String, i32) {
    let opts = match parse_args(args) {
        Ok(Parsed::Run(o)) => o,
        Ok(Parsed::Help) => return (USAGE.to_string(), 0),
        Err(e) => return (format!("camu bar: {e}\n\n{USAGE}"), 2),
    };
    let cfg = config::load();
    let now = Local::now().fixed_offset();
    let obtained = match config::config_dir() {
        Ok(dir) => {
            let fetch = || {
                std::panic::catch_unwind(|| live_fetch(&cfg, now.date_naive()))
                    .unwrap_or_else(|_| Err("refresh crashed".to_string()))
            };
            obtain(&dir, &opts, now, fetch)
        }
        Err(e) => Obtained { cache: BarCache::default(), freshness: Freshness::Stale, error: Some(e) },
    };
    let st = status(&obtained, now, cfg.min_attendance_pct);
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "camu".to_string());
    (render(&st, opts.format, &exe), 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::tests::temp_dir;
    use chrono::TimeZone;
    use std::cell::Cell;

    fn ist() -> FixedOffset {
        FixedOffset::east_opt(5 * 3600 + 1800).unwrap()
    }

    fn at(h: u32, m: u32) -> DateTime<FixedOffset> {
        ist().with_ymd_and_hms(2026, 12, 17, h, m, 0).unwrap()
    }

    fn period(subject: &str, room: &str, start: &str, end: &str) -> BarPeriod {
        BarPeriod { subject: subject.into(), room: room.into(), start: start.into(), end: end.into(), cancelled: false }
    }

    fn attendance() -> BarAttendance {
        BarAttendance {
            overall_pct: 81.4,
            present: 128,
            total: 157,
            subjects: vec![
                BarSubject { name: "Operating Systems".into(), present: 34, total: 40, pct: 85.0 },
                BarSubject { name: "Compiler Design".into(), present: 25, total: 36, pct: 69.4 },
            ],
        }
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            date: "2026-12-17".into(),
            student: "Jane Doe".into(),
            periods: vec![
                period("Operating Systems", "LH-204", "09:00", "09:50"),
                BarPeriod { cancelled: true, ..period("Cancelled Lab", "LAB-1", "10:00", "10:50") },
                period("Compiler Design", "", "11:00", "11:50"),
            ],
            holidays: vec![],
            attendance: Some(attendance()),
            pending_passes: 0,
        }
    }

    fn obtained(snap: Snapshot, freshness: Freshness) -> Obtained {
        Obtained {
            cache: BarCache {
                version: CACHE_VERSION,
                fetched_at: Some(at(8, 40).timestamp()),
                snapshot: Some(snap),
                failed_at: None,
                last_error: None,
            },
            freshness,
            error: None,
        }
    }

    fn line(snap: Snapshot, now: DateTime<FixedOffset>) -> String {
        plain(&status(&obtained(snap, Freshness::Cached), now, 75))
    }

    #[test]
    fn now_class_shows_time_left_and_room() {
        let st = status(&obtained(snapshot(), Freshness::Cached), at(9, 28), 75);
        assert_eq!(st.state, State::Now);
        assert_eq!(plain(&st), "Now: Operating Systems (22m left) · LH-204 | Att: 81.4%");
        assert_eq!(swiftbar_title(&st), "Now: OS (22m) · 81.4%");
    }

    #[test]
    fn next_class_with_and_without_room_minutes_and_hours() {
        assert_eq!(line(snapshot(), at(8, 46)), "Next: Operating Systems in 14m · LH-204 | Att: 81.4%");
        // 9:50 → the cancelled 10:00 lab is skipped; 11:00 has no room: 1h 10m.
        assert_eq!(line(snapshot(), at(9, 50)), "Next: Compiler Design in 1h 10m | Att: 81.4%");
        assert_eq!(line(snapshot(), at(7, 0)), "Next: Operating Systems in 2h · LH-204 | Att: 81.4%");
        // Seconds round up: 8:45:30 → 15m.
        let st = status(&obtained(snapshot(), Freshness::Cached), at(8, 45) + chrono::Duration::seconds(30), 75);
        assert_eq!(st.class.as_ref().unwrap().in_minutes, 15);
        assert_eq!(swiftbar_title(&status(&obtained(snapshot(), Freshness::Cached), at(8, 46), 75)), "OS in 14m · 81.4%");
    }

    #[test]
    fn done_for_the_day_with_below_target_and_pending() {
        assert_eq!(line(snapshot(), at(17, 0)), "Classes done · Att: 81.4% · 1 below 75%");
        let mut snap = snapshot();
        snap.attendance.as_mut().unwrap().subjects.pop();
        assert_eq!(line(snap.clone(), at(17, 0)), "Classes done · Att: 81.4%");
        snap.pending_passes = 1;
        assert_eq!(line(snap.clone(), at(17, 0)), "Classes done · Att: 81.4% · 1 pending");
        assert_eq!(line(snap, at(8, 46)), "Next: Operating Systems in 14m · LH-204 | Att: 81.4% · 1 pending");
        let st = status(&obtained(snapshot(), Freshness::Cached), at(17, 0), 75);
        assert_eq!((st.state, swiftbar_title(&st).as_str()), (State::Done, "Done · 81.4%"));
    }

    #[test]
    fn holiday_and_free_days() {
        let mut snap = snapshot();
        snap.holidays = vec!["Republic Day".into()];
        assert_eq!(line(snap.clone(), at(9, 28)), "Holiday: Republic Day | Att: 81.4% · 1 below 75%");
        snap.attendance.as_mut().unwrap().subjects.pop();
        assert_eq!(line(snap, at(9, 28)), "Holiday: Republic Day | Att: 81.4%");

        let mut free = snapshot();
        free.periods.retain(|p| p.cancelled);
        let st = status(&obtained(free, Freshness::Cached), at(9, 0), 75);
        assert_eq!(st.state, State::Free, "only cancelled periods = free day");
        assert_eq!(plain(&st), "No classes today | Att: 81.4% · 1 below 75%");
        assert_eq!(swiftbar_title(&st), "Free · 81.4%");
    }

    #[test]
    fn min_target_comes_from_config() {
        // At 65% Compiler Design (69.4%) is fine.
        let st = status(&obtained(snapshot(), Freshness::Cached), at(17, 0), 65);
        assert_eq!(plain(&st), "Classes done · Att: 81.4%");
        let st = status(&obtained(snapshot(), Freshness::Cached), at(17, 0), 90);
        assert_eq!(plain(&st), "Classes done · Att: 81.4% · 2 below 90%");
    }

    #[test]
    fn json_matches_the_schema() {
        let mut snap = snapshot();
        snap.pending_passes = 2;
        let st = status(&obtained(snap, Freshness::Cached), at(8, 46), 75);
        let v: Value = serde_json::from_str(&render(&st, Format::Json, "camu")).unwrap();
        assert_eq!(v["text"], "Next: Operating Systems in 14m · LH-204 | Att: 81.4% · 2 pending");
        assert_eq!(v["state"], "next");
        assert_eq!(v["class"]["subject"], "Operating Systems");
        assert_eq!(v["class"]["room"], "LH-204");
        assert_eq!(v["class"]["start"], "09:00 AM");
        assert_eq!(v["class"]["end"], "09:50 AM");
        assert_eq!(v["class"]["in_minutes"], 14);
        assert!(v["class"]["left_minutes"].is_null());
        assert_eq!(v["attendance"]["overall_pct"], 81.4);
        assert_eq!(v["attendance"]["present"], 128);
        assert_eq!(v["attendance"]["total"], 157);
        assert_eq!(v["attendance"]["min_pct"], 75);
        assert_eq!(v["attendance"]["below_target"], 1);
        assert_eq!(v["pending_passes"], 2);
        assert_eq!(v["cached"], true);
        assert_eq!(v["stale"], false);
        assert_eq!(v["updated_at"], "2026-12-17T08:40:00+05:30");
        assert!(v["error"].is_null());

        let now = status(&obtained(snapshot(), Freshness::Live), at(9, 28), 75);
        let v = json(&now);
        assert_eq!((v["state"].as_str(), v["cached"].as_bool()), (Some("now"), Some(false)));
        assert_eq!((v["class"]["in_minutes"].as_i64(), v["class"]["left_minutes"].as_i64()), (Some(0), Some(22)));

        let off = Obtained { cache: BarCache::default(), freshness: Freshness::Stale, error: Some("No cached session found.".into()) };
        let v = json(&status(&off, at(9, 0), 75));
        assert_eq!(v["state"], "offline");
        assert_eq!(v["text"], "camu: sign in");
        assert!(v["class"].is_null() && v["attendance"].is_null() && v["updated_at"].is_null());
        assert_eq!(v["cached"], false, "nothing was served from the cache");
    }

    #[test]
    fn swiftbar_has_title_separators_and_actions() {
        let mut snap = snapshot();
        snap.periods[0].subject = "Pipes | and filters".into();
        let st = status(&obtained(snap, Freshness::Cached), at(9, 55), 75);
        let out = swiftbar(&st, "/usr/local/bin/camu");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "CD in 1h 5m · 81.4%");
        assert_eq!(lines[1], "---");
        assert_eq!(lines.iter().filter(|l| **l == "---").count(), 3);
        assert!(lines.contains(&"Today · Thu 17 Dec | size=12"));
        assert!(lines.contains(&"✓ 9:00 – 9:50 AM  Pipes ¦ and filters · LH-204 | color=gray"), "{out}");
        assert!(lines.contains(&"✕ 10:00 – 10:50 AM  Cancelled Lab · LAB-1 (cancelled) | color=gray"), "{out}");
        assert!(lines.contains(&"○ 11:00 – 11:50 AM  Compiler Design"), "{out}");
        assert!(lines.contains(&"Attendance 81.4% (128/157) · min 75%"));
        assert!(lines.contains(&"⚠ Compiler Design 69.4% · attend 8 more | color=red"), "{out}");
        assert!(lines.contains(&"--Operating Systems 85.0% · can skip 5"), "{out}");
        assert!(lines.contains(&"Updated 8:40 AM | color=gray size=11"), "{out}");
        assert_eq!(lines[lines.len() - 2], "Open Camu TUI | bash=/usr/local/bin/camu terminal=true");
        assert_eq!(lines[lines.len() - 1], "Refresh | refresh=true");
        // Only the title line precedes the first separator; no stray pipes in item text.
        for l in &lines[2..] {
            assert!(l.matches(" | ").count() <= 1, "{l}");
        }
        let running = swiftbar(&status(&obtained(snapshot(), Freshness::Cached), at(9, 10), 75), "camu");
        assert!(running.contains("● 9:00 – 9:50 AM  Operating Systems · LH-204\n"), "{running}");
        let spaced = swiftbar(&st, "/Applications/My Tools/camu");
        assert!(spaced.contains("bash=/Applications/My\\ Tools/camu terminal=true"));
    }

    #[test]
    fn short_subject_abbreviates_long_names() {
        assert_eq!(short_subject("Operating Systems"), "OS");
        assert_eq!(short_subject("Database Management Systems"), "DMS");
        assert_eq!(short_subject("Theory of Computation"), "TC");
        assert_eq!(short_subject("Mathematics II"), "MII");
        assert_eq!(short_subject("Intro to AI and ML"), "IAIML");
        assert_eq!(short_subject("Physics"), "Physics");
    }

    #[test]
    fn offline_labels() {
        assert_eq!(offline_label(None), "camu: sign in");
        assert_eq!(offline_label(Some("No cached session found.")), "camu: sign in");
        assert_eq!(offline_label(Some("Session cookie was rejected: HTTP 401")), "camu: sign in");
        assert_eq!(offline_label(Some("Session cookie was rejected: HTTP 429 Too Many Requests")), "camu: rate-limited");
        assert_eq!(offline_label(Some("error sending request: dns error")), "camu: offline");
        assert_eq!(offline_label(Some("refresh in progress")), "camu: loading…");
    }

    #[test]
    fn parses_flags() {
        let a = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert!(is_invocation(&a("camu bar")) && is_invocation(&a("camu --json --bar")));
        assert!(!is_invocation(&a("camu --login")) && !is_invocation(&a("camu")));
        let opts = |s: &str| match parse_args(&a(s)).unwrap() {
            Parsed::Run(o) => o,
            Parsed::Help => panic!("help"),
        };
        assert_eq!(opts("bar"), Opts::default());
        assert_eq!(opts("bar --json").format, Format::Json);
        assert_eq!(opts("--bar --swiftbar").format, Format::SwiftBar);
        assert_eq!(opts("bar --ttl 60").ttl, 60);
        assert_eq!(opts("bar --ttl=90s").ttl, 90);
        assert!(opts("bar --no-cache").no_cache);
        assert!(matches!(parse_args(&a("bar --help")), Ok(Parsed::Help)));
        assert!(parse_args(&a("bar --ttl")).is_err());
        assert!(parse_args(&a("bar --ttl soon")).is_err());
        assert!(parse_args(&a("bar --wat")).is_err());
    }

    #[test]
    fn cache_ttl_hit_expiry_and_no_cache() {
        let dir = temp_dir("bar-ttl");
        let calls = Cell::new(0);
        let fetch = || {
            calls.set(calls.get() + 1);
            Ok(snapshot())
        };
        let opts = Opts::default();
        let first = obtain(&dir, &opts, at(9, 0), fetch);
        assert_eq!((first.freshness, calls.get()), (Freshness::Live, 1));
        assert!(!dir.join(LOCK_FILE).exists(), "lock released");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(cache_path(&dir)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Polling every 30 s inside the TTL never fetches.
        for m in [0, 1, 2, 3, 4] {
            let o = obtain(&dir, &opts, at(9, m) + chrono::Duration::seconds(30), fetch);
            assert_eq!(o.freshness, Freshness::Cached);
        }
        assert_eq!(calls.get(), 1);
        // Expired (5 min) → one refresh.
        assert_eq!(obtain(&dir, &opts, at(9, 5), fetch).freshness, Freshness::Live);
        assert_eq!(calls.get(), 2);
        // --no-cache always refreshes.
        let forced = Opts { no_cache: true, ..Opts::default() };
        assert_eq!(obtain(&dir, &forced, at(9, 6), fetch).freshness, Freshness::Live);
        assert_eq!(calls.get(), 3);
        // A new day invalidates the timetable even inside the TTL.
        let tomorrow = ist().with_ymd_and_hms(2026, 12, 18, 0, 0, 30).unwrap();
        let o = obtain(&dir, &Opts { ttl: 86_400, ..Opts::default() }, tomorrow, || {
            calls.set(calls.get() + 1);
            Ok(Snapshot { date: "2026-12-18".into(), ..snapshot() })
        });
        assert_eq!((o.freshness, calls.get()), (Freshness::Live, 4));
    }

    #[test]
    fn failed_refresh_serves_stale_cache_and_backs_off() {
        let dir = temp_dir("bar-stale");
        let calls = Cell::new(0);
        obtain(&dir, &Opts::default(), at(9, 0), || Ok(snapshot()));
        let fail = || {
            calls.set(calls.get() + 1);
            Err("Session cookie was rejected: HTTP 429".to_string())
        };
        let ttl30 = Opts { ttl: 30, ..Opts::default() };
        let o = obtain(&dir, &ttl30, at(9, 20), fail);
        assert_eq!((o.freshness, calls.get()), (Freshness::Stale, 1));
        let st = status(&o, at(9, 20), 75);
        assert!(st.stale && st.cached);
        assert_eq!(plain(&st), "~Now: Operating Systems (30m left) · LH-204 | Att: 81.4%");
        assert!(swiftbar_title(&st).starts_with("~Now: OS"));
        assert!(swiftbar(&st, "camu").contains("Updated 9:00 AM · rate-limited | color=gray"));
        // Within the 60 s back-off nothing is fetched, even with a 30 s TTL.
        let o = obtain(&dir, &ttl30, at(9, 20) + chrono::Duration::seconds(45), fail);
        assert_eq!((o.freshness, calls.get()), (Freshness::Stale, 1));
        assert_eq!(o.error.as_deref(), Some("Session cookie was rejected: HTTP 429"));
        // After it, one more try; a success clears the error.
        let o = obtain(&dir, &ttl30, at(9, 22), || Ok(snapshot()));
        assert_eq!(o.freshness, Freshness::Live);
        assert_eq!(load_cache(&dir).unwrap().failed_at, None);
        assert!(!plain(&status(&o, at(9, 22), 75)).starts_with('~'));
    }

    #[test]
    fn stale_data_from_yesterday_and_no_cache_at_all() {
        let dir = temp_dir("bar-yesterday");
        let yesterday = ist().with_ymd_and_hms(2026, 12, 16, 18, 0, 0).unwrap();
        obtain(&dir, &Opts::default(), yesterday, || Ok(Snapshot { date: "2026-12-16".into(), ..snapshot() }));
        let o = obtain(&dir, &Opts::default(), at(9, 0), || Err("dns error".into()));
        let st = status(&o, at(9, 0), 75);
        assert_eq!(st.state, State::Offline);
        assert_eq!(plain(&st), "~camu: offline | Att: 81.4% · 1 below 75%");
        assert!(st.periods.is_empty(), "yesterday's periods are not today's");

        let empty = temp_dir("bar-empty");
        let o = obtain(&empty, &Opts::default(), at(9, 0), || Err("No cached session found.".into()));
        let st = status(&o, at(9, 0), 75);
        assert_eq!(plain(&st), "camu: sign in");
        assert_eq!(swiftbar_title(&st), "camu: sign in");
        let out = swiftbar(&st, "camu");
        assert!(out.contains("Attendance unavailable") && out.ends_with("Refresh | refresh=true"));
        // The failure is remembered, so the next poll doesn't retry straight away.
        let o = obtain(&empty, &Opts::default(), at(9, 0) + chrono::Duration::seconds(30), || panic!("no fetch"));
        assert_eq!(plain(&status(&o, at(9, 0), 75)), "camu: sign in");
        // A corrupt cache is ignored, not fatal.
        fs::write(cache_path(&empty), "{nope").unwrap();
        let o = obtain(&empty, &Opts::default(), at(9, 5), || Ok(snapshot()));
        assert_eq!(o.freshness, Freshness::Live);
    }

    #[test]
    fn concurrent_refresh_is_skipped_while_locked() {
        let dir = temp_dir("bar-lock");
        obtain(&dir, &Opts::default(), at(9, 0), || Ok(snapshot()));
        fs::write(dir.join(LOCK_FILE), "").unwrap();
        let o = obtain(&dir, &Opts::default(), at(9, 10), || panic!("another process holds the lock"));
        assert_eq!(o.freshness, Freshness::Cached);
        assert!(dir.join(LOCK_FILE).exists(), "someone else's lock is left alone");
        let empty = temp_dir("bar-lock-empty");
        fs::write(empty.join(LOCK_FILE), "").unwrap();
        let o = obtain(&empty, &Opts::default(), at(9, 10), || panic!("locked"));
        assert_eq!(plain(&status(&o, at(9, 10), 75)), "camu: loading…");
    }

    #[test]
    fn snapshot_builds_from_api_types() {
        use crate::academics::tests::{sample_attendance_output, sample_timetable_output};
        let day = DayTimetable::from_output(&sample_timetable_output()).unwrap();
        let att = AttendanceSummary::from_output(&sample_attendance_output()).unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let snap = Snapshot::build(d, "Jane", &day, Some(&att), 3);
        assert_eq!(snap.date, "2026-12-17");
        assert_eq!(snap.periods.len(), day.periods.len());
        assert!(snap.periods.iter().all(|p| p.start.len() == 5 || p.start.is_empty()));
        let a = snap.attendance.as_ref().unwrap();
        assert_eq!((a.present, a.total), (att.overall_present, att.overall_total));
        assert_eq!(a.subjects.len(), att.subjects.len());
        // Round-trips through the cache file.
        let cache = BarCache { version: 1, fetched_at: Some(1), snapshot: Some(snap.clone()), ..BarCache::default() };
        let back: BarCache = serde_json::from_str(&serde_json::to_string(&cache).unwrap()).unwrap();
        assert_eq!(back, cache);
    }
}
