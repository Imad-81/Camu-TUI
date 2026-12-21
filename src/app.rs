use crate::academics::{
    AttendanceLogEntry, AttendanceSummary, DayTimetable, Highlight, LogFilter, Period, SubjectAttendance,
    WeekTimetable, week_monday,
};
use crate::cache::{self, Snapshot};
use crate::clipboard;
use crate::hitmap::{HitMap, ScrollZone, Target};
use crate::palette::{self, CommandId, CommandPalette, PaletteItem};
use crate::leave::{
    LeaveApplyPayload, LeaveRecord, LeaveScope, LeaveSpan, LeaveType, MatchHow, Session, build_leave_payload,
    default_leave_index, match_periods, try_leave_payload,
};
use crate::api::{
    self, CamuClient, GatepassRecord, GatepassType, LeaveBook, SessionContext, build_payload, format_camu_iso,
    login_or_restore, parse_flexible_date, parse_flexible_time,
};
use crate::config::{self, ApplyMode, Config, MAX_RANGE_DAYS};
use crate::cron::{self, CronStatus};
use chrono::{Duration, Local, NaiveDate, NaiveDateTime, NaiveTime};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Instant;
use tui_input::backend::crossterm::EventHandler;
use tui_input::{Input, InputRequest};

const DATE_FMT: &str = "%Y-%m-%d";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Login,
    Main,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Run,
    Passes,
    Leave,
    Timetable,
    Attendance,
    Defaults,
}

impl View {
    pub const ALL: [View; 6] =
        [View::Run, View::Passes, View::Leave, View::Timetable, View::Attendance, View::Defaults];

    pub fn title(self) -> &'static str {
        match self {
            View::Run => "Run",
            View::Passes => "Passes",
            View::Leave => "Leave",
            View::Timetable => "Timetable",
            View::Attendance => "Attendance",
            View::Defaults => "Defaults",
        }
    }

    /// Tab label for narrow terminals.
    pub fn short_title(self) -> &'static str {
        match self {
            View::Run => "Run",
            View::Passes => "Pass",
            View::Leave => "Leave",
            View::Timetable => "Time",
            View::Attendance => "Att",
            View::Defaults => "Def",
        }
    }

    /// `1`–`6` / `F1`–`F6`.
    pub fn number(self) -> usize {
        self.index() + 1
    }

    fn from_number(n: usize) -> Option<Self> {
        n.checked_sub(1).and_then(|i| Self::ALL.get(i).copied())
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|&v| v == self).unwrap_or(0)
    }

    fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginField {
    BaseUrl,
    Email,
    Password,
    Remember,
    Cookie,
    Submit,
}

impl LoginField {
    pub fn fields(cookie_mode: bool) -> &'static [LoginField] {
        if cookie_mode {
            &[LoginField::BaseUrl, LoginField::Cookie, LoginField::Submit]
        } else {
            &[
                LoginField::BaseUrl,
                LoginField::Email,
                LoginField::Password,
                LoginField::Remember,
                LoginField::Submit,
            ]
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunField {
    Start,
    End,
    Run,
}

impl RunField {
    const ALL: [RunField; 3] = [RunField::Start, RunField::End, RunField::Run];
}

/// A row of the Leave / OD form (plus the Recent list beside it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveField {
    Type,
    Scope,
    Start,
    End,
    /// Half day: the partial day (`PtAb`).
    Partial,
    /// Half day: `AM` / `PM` (`Sson`).
    Session,
    /// Period-wise: the period checklist.
    Periods,
    Reason,
    Submit,
    /// The Recent Leaves & ODs list.
    Recent,
}

impl LeaveField {
    /// The form's rows, top to bottom, for a scope.
    pub fn form(scope: LeaveScope) -> &'static [LeaveField] {
        use LeaveField::*;
        match scope {
            LeaveScope::FullDay => &[Type, Scope, Start, End, Reason, Submit],
            LeaveScope::HalfDay => &[Type, Scope, Start, End, Partial, Session, Reason, Submit],
            LeaveScope::PeriodWise => &[Type, Scope, Start, End, Periods, Reason, Submit],
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LeaveField::Type => "Type",
            LeaveField::Scope => "Scope",
            LeaveField::Start => "Start",
            LeaveField::End => "End",
            LeaveField::Partial => "Half on",
            LeaveField::Session => "Session",
            LeaveField::Periods => "Periods",
            LeaveField::Reason => "Reason",
            LeaveField::Submit => "",
            LeaveField::Recent => "Recent",
        }
    }

    pub fn is_date(self) -> bool {
        matches!(self, LeaveField::Start | LeaveField::End | LeaveField::Partial)
    }
}

/// The Leave / OD view's form state.
#[derive(Debug, Clone)]
pub struct LeaveForm {
    pub field: LeaveField,
    /// Chosen leave type (`None` = the auto-picked OD type).
    pub type_idx: Option<usize>,
    pub scope: LeaveScope,
    pub start: NaiveDate,
    pub end: NaiveDate,
    /// Half day's `PtAb`, kept within `start..=end`.
    pub partial: NaiveDate,
    pub session: Session,
    /// Selected period ids (period-wise).
    pub selected: Vec<String>,
    /// Highlighted period in the checklist.
    pub cursor: usize,
    pub reason: Input,
    pub submitting: bool,
    pub error: Option<String>,
    /// Last date step (debounces period fetches).
    pub nav_at: Option<Instant>,
    /// Highlighted row in Recent Leaves & ODs.
    pub recent_idx: usize,
    pub cancelling: bool,
}

impl LeaveForm {
    pub fn new(today: NaiveDate) -> Self {
        Self {
            field: LeaveField::Type,
            type_idx: None,
            scope: LeaveScope::FullDay,
            start: today,
            end: today,
            partial: today,
            session: Session::Am,
            selected: Vec::new(),
            cursor: 0,
            reason: Input::default(),
            submitting: false,
            error: None,
            nav_at: None,
            recent_idx: 0,
            cancelling: false,
        }
    }

    pub fn range(&self) -> (NaiveDate, NaiveDate) {
        (self.start, self.end)
    }

    fn clamp_partial(&mut self) {
        self.partial = self.partial.clamp(self.start, self.end);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultsField {
    PassType,
    RangeDays,
    FromTime,
    ToTime,
    Reason,
    DayFilter,
    Mode,
    AutoApprove,
    SkipExisting,
    MinAttendance,
    Theme,
    Cron,
    DryRun,
    CronLog,
}

impl DefaultsField {
    pub const SETTINGS: [DefaultsField; 11] = [
        DefaultsField::PassType,
        DefaultsField::RangeDays,
        DefaultsField::FromTime,
        DefaultsField::ToTime,
        DefaultsField::Reason,
        DefaultsField::DayFilter,
        DefaultsField::Mode,
        DefaultsField::AutoApprove,
        DefaultsField::SkipExisting,
        DefaultsField::MinAttendance,
        DefaultsField::Theme,
    ];
    pub const CRON: [DefaultsField; 3] = [DefaultsField::Cron, DefaultsField::DryRun, DefaultsField::CronLog];

    pub fn all() -> impl Iterator<Item = DefaultsField> {
        Self::SETTINGS.into_iter().chain(Self::CRON)
    }

    pub fn label(self) -> &'static str {
        match self {
            DefaultsField::PassType => "Gate pass type",
            DefaultsField::RangeDays => "Default range",
            DefaultsField::FromTime => "From time",
            DefaultsField::ToTime => "To time",
            DefaultsField::Reason => "Reason",
            DefaultsField::DayFilter => "Day filter",
            DefaultsField::Mode => "Mode",
            DefaultsField::AutoApprove => "Auto-approve",
            DefaultsField::SkipExisting => "Skip duplicates",
            DefaultsField::MinAttendance => "Min attendance",
            DefaultsField::Theme => "Theme",
            DefaultsField::Cron => "Cron job",
            DefaultsField::DryRun => "Dry run",
            DefaultsField::CronLog => "Recent log",
        }
    }

    pub fn is_text(self) -> bool {
        matches!(
            self,
            DefaultsField::RangeDays | DefaultsField::Reason | DefaultsField::MinAttendance
        )
    }

    /// From/To time use the stepper instead of a text box.
    pub fn is_time(self) -> bool {
        matches!(self, DefaultsField::FromTime | DefaultsField::ToTime)
    }
}

/// Load state of something fetched lazily from MyCamu.
#[derive(Debug, Clone, PartialEq)]
pub enum Fetch<'a, T> {
    NotSignedIn,
    /// Signed in, but the cached session predates program metadata.
    NeedsResignIn,
    Loading,
    Failed(&'a str),
    Ready(&'a T),
}

/// The attendance drill-down for one subject.
#[derive(Debug, Clone)]
pub struct AttendanceLogView {
    pub subject: SubjectAttendance,
    pub filter: LogFilter,
    /// First visible row (kept so `selected` stays on screen).
    pub scroll: usize,
    /// Highlighted row among the filtered entries.
    pub selected: usize,
    pub loading: bool,
    pub error: Option<String>,
}

impl AttendanceLogView {
    pub fn new(subject: SubjectAttendance) -> Self {
        Self { subject, filter: LogFilter::default(), scroll: 0, selected: 0, loading: false, error: None }
    }
}

/// Which part of the Apply OD modal takes keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OdFocus {
    Reason,
    Periods,
}

/// The Apply OD modal for one absent class.
#[derive(Debug, Clone)]
pub struct OdForm {
    pub subj_id: String,
    pub subject: String,
    pub entry: AttendanceLogEntry,
    pub date: NaiveDate,
    /// Indices into the day's periods that will be sent (sorted).
    pub selected: Vec<usize>,
    pub cursor: usize,
    /// How the class was matched to a period (`None` until the periods load).
    pub matched: Option<MatchHow>,
    /// Chosen leave type (`None` = the auto-picked OD type).
    pub leave_idx: Option<usize>,
    pub focus: OdFocus,
    pub reason: Input,
    pub submitting: bool,
    pub error: Option<String>,
}

/// `Tue, 15 Dec 2026`.
pub fn date_words(d: NaiveDate) -> String {
    d.format("%a, %d %b %Y").to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditTarget {
    StartDate,
    EndDate,
    Setting(DefaultsField),
    /// A date on the Leave / OD form (Start, End or the half day).
    Leave(LeaveField),
}

/// An inline text edit (dates, reason, range) backed by a cursor-aware `tui-input` field.
#[derive(Debug, Clone)]
pub struct Editing {
    pub target: EditTarget,
    pub input: Input,
}

/// Feeds a key to a `tui-input` field: ←/→, Home/End, ⌫/Del, ctrl+u/w/a/e/k, typing.
fn edit_input(input: &mut Input, key: KeyEvent) {
    input.handle_event(&Event::Key(key));
}

/// Pasted text as one line: line breaks (`\r\n`, `\n`, `\r`) become a single space,
/// other control characters are dropped, and trailing breaks vanish.
pub fn normalize_paste(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if c == '\n' || c == '\r' || c == '\t' {
            pending_space = true;
        } else if !c.is_control() {
            if pending_space && !out.is_empty() && !out.ends_with(' ') && c != ' ' {
                out.push(' ');
            }
            pending_space = false;
            out.push(c);
        }
    }
    out
}

/// Inserts pasted text at the cursor.
fn insert_str(input: &mut Input, text: &str) {
    for c in text.chars() {
        input.handle(InputRequest::InsertChar(c));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Success,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct Status {
    pub text: String,
    pub tone: Tone,
}

/// How long a toast stays up before it dismisses itself.
pub const TOAST_SECS: u64 = 3;

/// A short, self-dismissing confirmation (save / approve / cancel / cron toggle).
#[derive(Debug, Clone)]
pub struct Toast {
    pub tone: Tone,
    pub text: String,
    pub shown_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanAction {
    /// Will create (and auto-approve, if enabled) a new pass.
    Create,
    /// An existing pending (`SUB`) pass will be parent-approved.
    Approve,
    /// An active pass already exists and duplicates are skipped.
    Done,
    /// An active pass exists but duplicates are allowed — a second one will be created.
    Duplicate,
}

#[derive(Debug, Clone)]
pub struct PlannedPass {
    pub date: NaiveDate,
    pub end_date: NaiveDate,
    pub frdt_iso: String,
    pub todt_iso: String,
    pub already_exists: bool,
    pub pending_approval_id: Option<String>,
}

impl PlannedPass {
    pub fn action(&self, auto_approve: bool, skip_existing: bool) -> PlanAction {
        if auto_approve && self.pending_approval_id.is_some() {
            PlanAction::Approve
        } else if self.already_exists && skip_existing {
            PlanAction::Done
        } else if self.already_exists {
            PlanAction::Duplicate
        } else {
            PlanAction::Create
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlanCounts {
    pub create: usize,
    pub approve: usize,
    pub done: usize,
}

impl PlanCounts {
    pub fn actionable(&self) -> usize {
        self.create + self.approve
    }
}

pub fn count_plan(plan: &[PlannedPass], auto_approve: bool, skip_existing: bool) -> PlanCounts {
    let mut c = PlanCounts::default();
    for p in plan {
        match p.action(auto_approve, skip_existing) {
            PlanAction::Create | PlanAction::Duplicate => c.create += 1,
            PlanAction::Approve => c.approve += 1,
            PlanAction::Done => c.done += 1,
        }
    }
    c
}

/// Builds the list of passes a run would touch, purely from config + dates + known passes.
pub fn build_plan(
    cfg: &Config,
    start_date: &str,
    end_date: &str,
    passes: &[GatepassRecord],
) -> Result<Vec<PlannedPass>, String> {
    let start = parse_flexible_date(start_date)?;
    let end = parse_flexible_date(end_date)?;
    if start > end {
        return Err("Start date must be on or before End date.".to_string());
    }
    if (end - start).num_days() > MAX_RANGE_DAYS {
        return Err(format!("Date range is capped at {MAX_RANGE_DAYS} days at a time."));
    }
    let from_t = parse_flexible_time(&cfg.from_time)?;
    let to_t = parse_flexible_time(&cfg.to_time)?;

    let active_dates: HashSet<&str> = passes
        .iter()
        .filter(|r| r.is_active())
        .filter_map(|r| r.start_date_prefix())
        .collect();
    let pending_for = |date_iso: &str| -> Option<String> {
        passes
            .iter()
            .find(|r| r.needs_parent_approval() && r.start_date_prefix() == Some(date_iso))
            .map(|r| r.id.clone())
    };
    let make = |from_date: NaiveDate, to_date: NaiveDate| {
        let iso = from_date.format(DATE_FMT).to_string();
        PlannedPass {
            date: from_date,
            end_date: to_date,
            frdt_iso: format_camu_iso(from_date, from_t),
            todt_iso: format_camu_iso(to_date, to_t),
            already_exists: active_dates.contains(iso.as_str()),
            pending_approval_id: pending_for(&iso),
        }
    };

    match cfg.apply_mode {
        ApplyMode::SingleSpan => {
            if start == end && from_t >= to_t {
                return Err("From time must be earlier than To time on the same day.".to_string());
            }
            Ok(vec![make(start, end)])
        }
        ApplyMode::PerDay => {
            if from_t >= to_t {
                return Err("From time must be earlier than To time (see Defaults).".to_string());
            }
            let mut items = Vec::new();
            let mut cur = start;
            while cur <= end {
                if cfg.day_filter.matches(cur) {
                    items.push(make(cur, cur));
                }
                cur += Duration::days(1);
            }
            Ok(items)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    Info,
    Success,
    Skipped,
    Error,
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub kind: LogKind,
    pub text: String,
}

impl LogEntry {
    fn new(kind: LogKind, text: impl Into<String>) -> Self {
        Self { kind, text: text.into() }
    }
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // sent rarely, over a channel
pub enum WorkerEvent {
    LoginOk {
        client: CamuClient,
        ctx: SessionContext,
        types: Vec<GatepassType>,
        book: LeaveBook,
        email: Option<String>,
    },
    LoginErr(String),
    /// The silent background refresh behind a cached start reconnected (same payload as `LoginOk`).
    Reconnected {
        client: CamuClient,
        ctx: SessionContext,
        types: Vec<GatepassType>,
        book: LeaveBook,
        email: Option<String>,
    },
    /// The silent background refresh failed (offline / rate-limited, or the session is gone).
    ReconnectFailed(String),
    /// The daily crates.io check: `Some(version)` when a newer camu is out.
    UpdateChecked(Option<String>),
    /// `getAllleave/`: gate passes and leaves.
    RecordsLoaded(Result<LeaveBook, String>),
    BatchLog {
        done: usize,
        total: usize,
        entry: LogEntry,
    },
    BatchDone {
        created: usize,
        approved: usize,
        skipped: usize,
        failed: usize,
        refreshed: Option<LeaveBook>,
    },
    ActionDone {
        entry: LogEntry,
        refreshed: Option<LeaveBook>,
    },
    CronUpdated {
        status: CronStatus,
        entry: LogEntry,
    },
    CronDryRunDone(Result<Vec<String>, String>),
    TimetableLoaded {
        date: NaiveDate,
        result: Result<DayTimetable, String>,
    },
    /// A Monday–Sunday week for the grid, keyed by its Monday.
    WeekLoaded {
        monday: NaiveDate,
        result: Result<WeekTimetable, String>,
    },
    AttendanceLoaded(Result<AttendanceSummary, String>),
    AttendanceLogLoaded {
        subj_id: String,
        result: Result<Vec<AttendanceLogEntry>, String>,
    },
    LeaveTypesLoaded(Result<Vec<LeaveType>, String>),
    OdPeriodsLoaded {
        date: NaiveDate,
        result: Result<Vec<Period>, String>,
    },
    OdApplied {
        subj_id: String,
        date: NaiveDate,
        leave: String,
        result: Result<String, String>,
    },
    /// Periods for the Leave form's date range.
    LeavePeriodsLoaded {
        range: (NaiveDate, NaiveDate),
        result: Result<Vec<Period>, String>,
    },
    /// The Leave form's `crtLv` finished (`refreshed` = `getAllleave/` after a success).
    LeaveApplied {
        leave: String,
        when: String,
        result: Result<String, String>,
        refreshed: Option<LeaveBook>,
    },
    LeaveCancelled {
        what: String,
        result: Result<(), String>,
        refreshed: Option<LeaveBook>,
    },
}

/// Wait this long after the last day-step before fetching, so holding ←/→ doesn't spam MyCamu.
const TIMETABLE_DEBOUNCE_MS: u128 = 250;

/// Timetable layout: one day's timeline or the whole week as a grid (`w` toggles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TtMode {
    #[default]
    Day,
    Week,
}

/// Where the data on screen came from (the top bar's `cached` / `offline` tag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheState {
    /// Live data from MyCamu (or nothing yet): no tag.
    Fresh,
    /// Opened from `cache.json`; `refreshing` while the silent background refresh runs.
    Cached { updated_at: i64, refreshing: bool },
    /// The background refresh failed (offline, rate-limited, server down): cached data stays up.
    Offline { updated_at: i64, reason: String },
}

impl CacheState {
    /// When the cached data was saved (`None` once live data arrived).
    pub fn updated_at(&self) -> Option<i64> {
        match self {
            CacheState::Fresh => None,
            CacheState::Cached { updated_at, .. } | CacheState::Offline { updated_at, .. } => Some(*updated_at),
        }
    }

    pub fn is_offline(&self) -> bool {
        matches!(self, CacheState::Offline { .. })
    }

    pub fn is_refreshing(&self) -> bool {
        matches!(self, CacheState::Cached { refreshing: true, .. })
    }
}

/// Shown where a view has nothing cached while MyCamu is unreachable.
pub const OFFLINE_NOT_CACHED: &str = "Offline — this isn't in the local cache yet. Press r to retry.";

/// A saved session plus the matching `cache.json` snapshot: enough to open straight on Main.
#[derive(Debug, Clone)]
pub struct CachedStart {
    pub ctx: SessionContext,
    pub email: String,
    pub snapshot: Snapshot,
}

/// Everything `App` needs from the outside world; lets tests build an offline app.
pub struct AppInit {
    pub config: Config,
    pub config_dir: Option<PathBuf>,
    pub cron_status: CronStatus,
    pub base_url: String,
    pub email: String,
    pub password: String,
    pub force_login: bool,
    pub has_cached_session: bool,
    pub today: NaiveDate,
    /// Saved session + matching snapshot for an instant, offline-capable start.
    pub cached: Option<CachedStart>,
}

pub struct App {
    pub should_quit: bool,
    pub screen: Screen,
    pub view: View,
    pub busy: bool,
    pub spinner_tick: usize,
    pub show_help: bool,
    pub status: Status,
    pub toast: Option<Toast>,
    /// The `ctrl+p` command palette, when open.
    pub palette: Option<CommandPalette>,
    /// Result rows that fit in the palette (written by the renderer).
    pub palette_capacity: Cell<usize>,
    /// Clickable regions of the last frame (rebuilt by `ui::draw`).
    pub hits: RefCell<HitMap>,

    // Login (cursor-aware `tui-input` fields)
    pub base_url: Input,
    pub email: Input,
    pub password: Input,
    pub cookie: Input,
    pub cookie_mode: bool,
    pub remember_creds: bool,
    pub login_field: LoginField,
    pub login_error: Option<String>,

    // Session
    pub client: Option<CamuClient>,
    pub ctx: Option<SessionContext>,
    pub pass_types: Vec<GatepassType>,
    pub passes: Vec<GatepassRecord>,

    // Persistent defaults
    pub config: Config,
    pub config_dir: Option<PathBuf>,

    // Run view
    pub today: NaiveDate,
    pub start_date: String,
    pub end_date: String,
    pub dates_touched: bool,
    pub run_field: RunField,
    pub show_run_log: bool,
    pub progress_done: usize,
    pub progress_total: usize,
    pub run_log: Vec<LogEntry>,
    /// First visible plan row (scroll wheel).
    pub plan_scroll: usize,
    /// Plan rows that fit on screen (written by the renderer).
    pub plan_capacity: Cell<usize>,
    /// Run-log lines scrolled up from the newest (0 = pinned to the bottom).
    pub run_log_scroll: usize,
    /// Run-log lines that fit on screen (written by the renderer).
    pub run_log_capacity: Cell<usize>,

    // Passes view
    pub pass_idx: usize,
    pub confirm_cancel: Option<GatepassRecord>,

    // Defaults view
    pub defaults_field: DefaultsField,
    pub editing: Option<Editing>,
    pub show_cron_output: bool,
    pub cron_output: Vec<String>,
    pub cron_output_is_dry_run: bool,
    pub cron_status: CronStatus,

    // Timetable view
    /// Fixed "now" for tests; `None` uses the local clock.
    pub now_override: Option<NaiveDateTime>,
    pub tt_date: NaiveDate,
    pub tt_cache: HashMap<NaiveDate, DayTimetable>,
    pub tt_inflight: HashSet<NaiveDate>,
    pub tt_errors: HashMap<NaiveDate, String>,
    pub tt_nav_at: Option<Instant>,
    pub tt_scroll: usize,
    /// Periods that fit on screen (written by the renderer, used to clamp scrolling).
    pub tt_capacity: Cell<usize>,
    pub tt_mode: TtMode,
    /// Weekly grids keyed by the week's Monday.
    pub wk_cache: HashMap<NaiveDate, WeekTimetable>,
    pub wk_inflight: HashSet<NaiveDate>,
    pub wk_errors: HashMap<NaiveDate, String>,
    /// First visible time-slot row of the week grid.
    pub wk_scroll: usize,
    /// Time-slot rows that fit on screen (written by the renderer).
    pub wk_capacity: Cell<usize>,

    // Attendance view
    pub att: Option<AttendanceSummary>,
    pub att_loading: bool,
    pub att_error: Option<String>,
    pub att_idx: usize,
    pub att_log: Option<AttendanceLogView>,
    pub att_log_cache: HashMap<String, Vec<AttendanceLogEntry>>,
    /// Log rows that fit on screen (written by the renderer).
    pub att_log_capacity: Cell<usize>,

    // Period-wise OD
    pub od: Option<OdForm>,
    pub leave_types: Option<Vec<LeaveType>>,
    pub leave_types_loading: bool,
    pub leave_types_error: Option<String>,
    pub od_periods_cache: HashMap<NaiveDate, Vec<Period>>,
    pub od_periods_inflight: HashSet<NaiveDate>,
    pub od_periods_errors: HashMap<NaiveDate, String>,

    // Leave / OD view
    pub lv: LeaveForm,
    /// Leaves & ODs from `getAllleave/` (newest first).
    pub leaves: Vec<LeaveRecord>,
    pub lv_periods_cache: HashMap<(NaiveDate, NaiveDate), Vec<Period>>,
    pub lv_periods_inflight: HashSet<(NaiveDate, NaiveDate)>,
    pub lv_periods_errors: HashMap<(NaiveDate, NaiveDate), String>,
    pub confirm_leave_cancel: Option<LeaveRecord>,
    /// Recent rows that fit on screen (written by the renderer).
    pub lv_recent_capacity: Cell<usize>,

    // Offline-first cache
    pub cache_state: CacheState,
    /// Live data arrived since the last `cache.json` write (flushed on the next tick).
    pub cache_dirty: bool,
    /// Days / weeks / attendance logs shown from the cache that haven't been refetched yet.
    pub tt_stale: HashSet<NaiveDate>,
    pub wk_stale: HashSet<NaiveDate>,
    pub att_log_stale: HashSet<String>,
    /// Fixed Unix time for tests; `None` uses the clock.
    pub epoch_override: Option<i64>,

    // Updates
    /// A newer camu-tui on crates.io (from the background check).
    pub update_available: Option<String>,
    /// Set by the palette's "Update camu-tui": `main` upgrades after restoring the terminal.
    pub update_on_exit: Option<String>,

    /// Background work (sign-in, refresh) may start; off in unit tests.
    connect: bool,
    tx: Sender<WorkerEvent>,
    rx: Receiver<WorkerEvent>,
}

fn env_any(keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.trim().is_empty())
}

impl App {
    pub fn new(force_login: bool) -> Self {
        let config_dir = config::config_dir().ok();
        let config = config_dir
            .as_deref()
            .map(config::load_and_migrate)
            .unwrap_or_default();
        let base_url = env_any(&["CAMU_BASE_URL"]).unwrap_or_else(|| config.base_url.clone());
        let email = env_any(&["CAMU_EMAIL", "CAMU_PARENT_EMAIL"]).unwrap_or_default();
        let saved = api::load_saved_session();
        let has_cached_session = saved.is_some();
        // Open instantly on the last data seen, when it belongs to this portal and account.
        let cached = saved
            .filter(|_| !force_login)
            .filter(|s| cache::normalize_url(&s.base_url) == cache::normalize_url(&base_url))
            .filter(|s| email.trim().is_empty() || s.email.trim().eq_ignore_ascii_case(email.trim()))
            .and_then(|s| {
                let snapshot = cache::load_from(config_dir.as_deref()?, &s.base_url, &s.ctx.stu_id)?;
                Some(CachedStart { ctx: s.ctx, email: s.email, snapshot })
            });
        let init = AppInit {
            base_url,
            email,
            password: env_any(&["CAMU_PASSWORD", "CAMU_PARENT_PASSWORD"]).unwrap_or_default(),
            cron_status: cron::get_status(),
            config,
            config_dir,
            force_login,
            has_cached_session,
            today: Local::now().date_naive(),
            cached,
        };
        let app = Self::from_init(init, true);
        // Daily crates.io check: never blocks, silent when offline.
        let (tx, dir) = (app.tx.clone(), app.config_dir.clone());
        thread::spawn(move || {
            let _ = tx.send(WorkerEvent::UpdateChecked(crate::update::available_update(dir.as_deref())));
        });
        app
    }

    pub fn from_init(init: AppInit, connect: bool) -> Self {
        let (tx, rx) = mpsc::channel();
        let (start, end) = init.config.default_dates(init.today);
        let login_field = if init.email.is_empty() {
            LoginField::Email
        } else if init.password.is_empty() {
            LoginField::Password
        } else {
            LoginField::Submit
        };
        let mut app = Self {
            should_quit: false,
            screen: Screen::Login,
            view: View::Run,
            busy: false,
            spinner_tick: 0,
            show_help: false,
            status: Status {
                text: "Sign in with your MyCamu parent account.".to_string(),
                tone: Tone::Info,
            },
            toast: None,
            palette: None,
            palette_capacity: Cell::new(usize::MAX),
            hits: RefCell::new(HitMap::default()),
            base_url: Input::new(init.base_url),
            email: Input::new(init.email),
            password: Input::new(init.password),
            cookie: Input::default(),
            cookie_mode: false,
            remember_creds: true,
            login_field,
            login_error: None,
            client: None,
            ctx: None,
            pass_types: Vec::new(),
            passes: Vec::new(),
            config: init.config,
            config_dir: init.config_dir,
            today: init.today,
            start_date: start.format(DATE_FMT).to_string(),
            end_date: end.format(DATE_FMT).to_string(),
            dates_touched: false,
            run_field: RunField::Run,
            show_run_log: false,
            progress_done: 0,
            progress_total: 0,
            run_log: Vec::new(),
            plan_scroll: 0,
            plan_capacity: Cell::new(usize::MAX),
            run_log_scroll: 0,
            run_log_capacity: Cell::new(usize::MAX),
            pass_idx: 0,
            confirm_cancel: None,
            defaults_field: DefaultsField::PassType,
            editing: None,
            show_cron_output: false,
            cron_output: Vec::new(),
            cron_output_is_dry_run: false,
            cron_status: init.cron_status,
            now_override: None,
            tt_date: init.today,
            tt_cache: HashMap::new(),
            tt_inflight: HashSet::new(),
            tt_errors: HashMap::new(),
            tt_nav_at: None,
            tt_scroll: 0,
            tt_capacity: Cell::new(usize::MAX),
            tt_mode: TtMode::Day,
            wk_cache: HashMap::new(),
            wk_inflight: HashSet::new(),
            wk_errors: HashMap::new(),
            wk_scroll: 0,
            wk_capacity: Cell::new(usize::MAX),
            att: None,
            att_loading: false,
            att_error: None,
            att_idx: 0,
            att_log: None,
            att_log_cache: HashMap::new(),
            att_log_capacity: Cell::new(usize::MAX),
            od: None,
            leave_types: None,
            leave_types_loading: false,
            leave_types_error: None,
            od_periods_cache: HashMap::new(),
            od_periods_inflight: HashSet::new(),
            od_periods_errors: HashMap::new(),
            lv: LeaveForm::new(init.today),
            leaves: Vec::new(),
            lv_periods_cache: HashMap::new(),
            lv_periods_inflight: HashSet::new(),
            lv_periods_errors: HashMap::new(),
            confirm_leave_cancel: None,
            lv_recent_capacity: Cell::new(usize::MAX),
            cache_state: CacheState::Fresh,
            cache_dirty: false,
            tt_stale: HashSet::new(),
            wk_stale: HashSet::new(),
            att_log_stale: HashSet::new(),
            epoch_override: None,
            update_available: None,
            update_on_exit: None,
            connect,
            tx,
            rx,
        };

        if !init.force_login
            && let Some(start) = init.cached
        {
            app.hydrate(start);
        }
        if connect && !init.force_login {
            if app.cache_state != CacheState::Fresh {
                app.start_background_refresh();
            } else if app.has_password_creds() {
                app.start_login();
            } else if init.has_cached_session {
                app.start_session_restore();
            }
        }
        app
    }

    // ───────────────────────────── offline-first cache ─────────────────────────────

    /// Current Unix time (or the test override).
    pub fn epoch_now(&self) -> i64 {
        self.epoch_override.unwrap_or_else(cache::now_epoch)
    }

    /// `8m ago` for the cached data on screen (`None` once live data arrived).
    pub fn cache_age(&self) -> Option<String> {
        self.cache_state.updated_at().map(|t| cache::age_label(t, self.epoch_now()))
    }

    /// Opens straight on Main with the cached snapshot; the background refresh replaces it.
    pub fn hydrate(&mut self, start: CachedStart) {
        let snap = start.snapshot;
        if self.email.value().trim().is_empty() && !start.email.trim().is_empty() {
            self.email = Input::new(start.email);
        }
        self.ctx = Some(start.ctx);
        self.pass_types = snap.pass_types;
        self.set_passes(snap.passes);
        self.set_leaves(snap.leaves);
        if !snap.leave_types.is_empty() {
            self.leave_types = Some(snap.leave_types);
        }
        self.att = snap.attendance;
        self.att_log_stale = snap.attendance_logs.keys().cloned().collect();
        self.att_log_cache = snap.attendance_logs.into_iter().collect();
        let parse = |k: &str| NaiveDate::parse_from_str(k, DATE_FMT).ok();
        self.tt_cache = snap.day_timetables.into_iter().filter_map(|(k, v)| Some((parse(&k)?, v))).collect();
        self.wk_cache = snap.week_timetables.into_iter().filter_map(|(k, v)| Some((parse(&k)?, v))).collect();
        self.tt_stale = self.tt_cache.keys().copied().collect();
        self.wk_stale = self.wk_cache.keys().copied().collect();
        self.screen = Screen::Main;
        self.cache_state = CacheState::Cached { updated_at: snap.updated_at, refreshing: true };
        // The top bar's tag carries the (ticking) age; the status just says what's going on.
        self.set_status(Tone::Info, "Showing cached data · refreshing in the background…");
    }

    /// The data on screen as a `cache.json` snapshot (`None` before anyone is signed in).
    pub fn snapshot(&self) -> Option<Snapshot> {
        let ctx = self.ctx.as_ref().filter(|c| !c.stu_id.trim().is_empty())?;
        let mut snap = Snapshot::new(self.base_url.value(), &ctx.stu_id, self.epoch_now());
        snap.pass_types = self.pass_types.clone();
        snap.leave_types = self.leave_types.clone().unwrap_or_default();
        snap.passes = self.passes.clone();
        snap.leaves = self.leaves.clone();
        snap.attendance = self.att.clone();
        snap.attendance_logs = self.att_log_cache.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let key = |d: &NaiveDate| d.format(DATE_FMT).to_string();
        snap.day_timetables = self.tt_cache.iter().map(|(d, v)| (key(d), v.clone())).collect::<BTreeMap<_, _>>();
        snap.week_timetables = self.wk_cache.iter().map(|(d, v)| (key(d), v.clone())).collect::<BTreeMap<_, _>>();
        snap.prune();
        Some(snap)
    }

    /// Writes the current data to `cache.json` (atomic, `0600`); failures only cost the cache.
    pub fn persist_cache(&mut self) {
        self.cache_dirty = false;
        let (Some(dir), Some(snap)) = (self.config_dir.clone(), self.snapshot()) else {
            return;
        };
        let _ = cache::save_to(&dir, &snap);
    }

    /// Re-runs the silent refresh after it failed (`r` / `ctrl+r` while offline).
    pub fn retry_refresh(&mut self) {
        let updated_at = self.cache_state.updated_at().unwrap_or_else(|| self.epoch_now());
        self.cache_state = CacheState::Cached { updated_at, refreshing: true };
        self.set_status(Tone::Info, "Reconnecting to MyCamu…");
        self.start_background_refresh();
    }

    /// Reconnects behind the cached data without blocking the UI: email + password when known,
    /// else the saved session cookie. Ends in `Reconnected` or `ReconnectFailed`.
    fn start_background_refresh(&mut self) {
        if !self.connect {
            return;
        }
        let base_url = self.base_url.value().trim().to_string();
        let email = self.email.value().trim().to_string();
        let password = self.password.value().to_string();
        let use_password = self.has_password_creds();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let res = if use_password {
                login_or_restore(&base_url, &email, &password).map(|(c, ctx, t, b, _)| (c, ctx, t, b, None))
            } else {
                api::restore_saved_session(Some(&base_url)).map(|(c, ctx, t, b, e)| (c, ctx, t, b, Some(e)))
            };
            let ev = match res {
                Ok((client, ctx, types, book, email)) => WorkerEvent::Reconnected { client, ctx, types, book, email },
                Err(e) => WorkerEvent::ReconnectFailed(e),
            };
            let _ = tx.send(ev);
        });
    }

    /// Deletes `cache.json` (the data on screen stays until the app closes).
    pub fn clear_local_cache(&mut self) {
        let Some(dir) = self.config_dir.clone() else {
            self.toast(Tone::Warn, "No config directory — nothing cached.");
            return;
        };
        match cache::clear(&dir) {
            Ok(()) => {
                self.cache_dirty = false;
                self.toast(Tone::Success, "Local cache cleared");
                self.set_status(Tone::Success, "Local cache cleared · it refills as live data loads.");
            }
            Err(e) => self.set_status(Tone::Error, format!("Couldn't clear the cache: {e}")),
        }
    }

    /// Everything on screen, refetched (`ctrl+r`'s bigger sibling in the palette).
    fn refresh_all(&mut self) {
        if self.client.is_none() {
            if self.cache_state != CacheState::Fresh {
                self.retry_refresh();
            } else {
                self.toast(Tone::Warn, "Not signed in — press ctrl+l.");
            }
            return;
        }
        if !self.busy {
            self.start_refresh();
        }
        self.att_log_cache.clear();
        self.att_log_stale.clear();
        if self.att.is_some() || self.view == View::Attendance {
            self.request_attendance();
        }
        if self.att_log.is_some() {
            self.request_attendance_log(true);
        }
        self.request_leave_types(true);
        if self.view == View::Timetable {
            self.request_timetable(true);
        }
        if self.view == View::Leave {
            self.lv_refresh();
        }
        self.set_status(Tone::Info, "Refreshing all data…");
    }

    // ───────────────────────────── helpers ─────────────────────────────

    fn set_status(&mut self, tone: Tone, text: impl Into<String>) {
        self.status = Status { text: text.into(), tone };
    }

    pub fn is_parent(&self) -> bool {
        self.ctx.as_ref().is_none_or(|c| c.user_type == "parent")
    }

    /// Auto-approve as it will actually apply (needs a parent login).
    pub fn effective_auto_approve(&self) -> bool {
        self.config.auto_approve && self.is_parent()
    }

    pub fn pending_count(&self) -> usize {
        self.passes.iter().filter(|r| r.needs_parent_approval()).count()
    }

    pub fn planned_passes(&self) -> Result<Vec<PlannedPass>, String> {
        build_plan(&self.config, &self.start_date, &self.end_date, &self.passes)
    }

    pub fn plan_counts(&self) -> Option<PlanCounts> {
        self.planned_passes()
            .ok()
            .map(|p| count_plan(&p, self.effective_auto_approve(), self.config.skip_existing))
    }

    /// Pass type used for runs: the configured one if the account offers it,
    /// else Week End / the first available type.
    pub fn effective_pass_type(&self) -> (String, String) {
        if self.pass_types.is_empty() {
            return (self.config.pass_cd.clone(), self.config.pass_name.clone());
        }
        let found = self
            .pass_types
            .iter()
            .find(|t| t.pass_cd.eq_ignore_ascii_case(&self.config.pass_cd))
            .or_else(|| {
                self.pass_types.iter().find(|t| {
                    t.pass_cd.eq_ignore_ascii_case("WEEK_END_PASS") || t.code.to_lowercase().contains("week end")
                })
            })
            .unwrap_or(&self.pass_types[0]);
        (found.pass_cd.clone(), found.display_name().to_string())
    }

    /// Email and password are both filled in.
    fn has_password_creds(&self) -> bool {
        !self.email.value().trim().is_empty() && !self.password.value().is_empty()
    }

    /// Shows a toast; it replaces any current one and dismisses itself after `TOAST_SECS`.
    pub fn toast(&mut self, tone: Tone, text: impl Into<String>) {
        self.toast = Some(Toast { tone, text: text.into(), shown_at: Instant::now() });
    }

    fn persist_config(&mut self, what: &str) {
        self.config = self.config.clone().sanitized();
        self.cron_status.config = self.config.clone();
        let Some(dir) = self.config_dir.clone() else {
            self.set_status(Tone::Warn, format!("{what} updated for this session (no config dir)."));
            return;
        };
        match config::save_to(&dir, &self.config) {
            Ok(_) => {
                self.toast(Tone::Success, format!("Saved {what}"));
                match self.config.validate() {
                    Ok(()) => {
                        let suffix = if self.cron_status.enabled { " · weekly run uses it too" } else { "" };
                        self.set_status(Tone::Success, format!("Saved {what}{suffix}."));
                    }
                    Err(e) => self.set_status(Tone::Warn, format!("Saved {what}, but: {e}")),
                }
            }
            Err(e) => self.set_status(Tone::Error, format!("Could not save defaults: {e}")),
        }
    }

    fn reset_dates(&mut self) {
        let (s, e) = self.config.default_dates(self.today);
        self.start_date = s.format(DATE_FMT).to_string();
        self.end_date = e.format(DATE_FMT).to_string();
        self.dates_touched = false;
    }

    fn sort_passes(passes: &mut [GatepassRecord]) {
        passes.sort_by(|a, b| b.frdt.cmp(&a.frdt));
    }

    fn set_passes(&mut self, mut passes: Vec<GatepassRecord>) {
        Self::sort_passes(&mut passes);
        self.passes = passes;
        if self.pass_idx >= self.passes.len() {
            self.pass_idx = self.passes.len().saturating_sub(1);
        }
    }

    fn set_leaves(&mut self, mut leaves: Vec<LeaveRecord>) {
        leaves.sort_by(|a, b| b.start_date().cmp(&a.start_date()).then_with(|| b.start.cmp(&a.start)));
        self.leaves = leaves;
        if self.lv.recent_idx >= self.leaves.len() {
            self.lv.recent_idx = self.leaves.len().saturating_sub(1);
        }
        if self.leaves.is_empty() && self.lv.field == LeaveField::Recent {
            self.lv.field = LeaveField::Submit;
        }
    }

    /// Live `getAllleave/` data (also queued for `cache.json`).
    fn set_book(&mut self, book: LeaveBook) {
        self.set_passes(book.passes);
        self.set_leaves(book.leaves);
        self.cache_dirty = true;
    }

    fn switch_view(&mut self, view: View) {
        self.view = view;
        self.confirm_cancel = None;
        self.confirm_leave_cancel = None;
        match view {
            // Refresh crontab state when opening Defaults (skipped in unit tests: no `crontab` calls).
            View::Defaults if cfg!(not(test)) => {
                self.cron_status = cron::get_status();
                self.cron_status.config = self.config.clone();
            }
            View::Timetable => {
                self.tt_nav_at = None;
                self.request_timetable(false);
            }
            View::Attendance if self.att.is_none() && self.att_error.is_none() => self.request_attendance(),
            View::Leave => {
                self.lv.nav_at = None;
                self.request_leave_types(false);
            }
            _ => {}
        }
    }

    /// Local wall-clock time (or the test override).
    pub fn now(&self) -> NaiveDateTime {
        self.now_override.unwrap_or_else(|| Local::now().naive_local())
    }

    pub fn has_program_meta(&self) -> bool {
        self.ctx.as_ref().is_some_and(SessionContext::has_program_meta)
    }

    fn clear_academics(&mut self) {
        self.tt_stale.clear();
        self.wk_stale.clear();
        self.att_log_stale.clear();
        self.tt_cache.clear();
        self.tt_errors.clear();
        self.tt_inflight.clear();
        self.wk_cache.clear();
        self.wk_errors.clear();
        self.wk_inflight.clear();
        self.wk_scroll = 0;
        self.att = None;
        self.att_error = None;
        self.att_loading = false;
        self.att_log = None;
        self.att_log_cache.clear();
        self.att_idx = 0;
        self.od = None;
        self.leave_types = None;
        self.leave_types_loading = false;
        self.leave_types_error = None;
        self.od_periods_cache.clear();
        self.od_periods_inflight.clear();
        self.od_periods_errors.clear();
        self.lv_periods_cache.clear();
        self.lv_periods_inflight.clear();
        self.lv_periods_errors.clear();
        self.lv.type_idx = None;
        self.lv.selected.clear();
    }

    // ───────────────────────────── events ─────────────────────────────

    pub fn on_tick(&mut self) {
        self.spinner_tick = self.spinner_tick.wrapping_add(1);
        if self.toast.as_ref().is_some_and(|t| t.shown_at.elapsed().as_secs() >= TOAST_SECS) {
            self.toast = None;
        }
        while let Ok(ev) = self.rx.try_recv() {
            self.handle_worker_event(ev);
        }
        if self.cache_dirty {
            self.persist_cache();
        }
        if self.view == View::Timetable
            && self.screen == Screen::Main
            && self.tt_nav_at.is_none_or(|t| t.elapsed().as_millis() >= TIMETABLE_DEBOUNCE_MS)
        {
            self.request_timetable(false);
        }
        if self.view == View::Leave
            && self.screen == Screen::Main
            && self.lv.scope == LeaveScope::PeriodWise
            && self.lv.nav_at.is_none_or(|t| t.elapsed().as_millis() >= TIMETABLE_DEBOUNCE_MS)
        {
            self.request_lv_periods(false);
        }
    }

    pub(crate) fn handle_worker_event(&mut self, ev: WorkerEvent) {
        match ev {
            WorkerEvent::LoginOk {
                client,
                ctx,
                types,
                book,
                email,
            } => {
                self.busy = false;
                let passes = &book.passes;
                self.login_error = None;
                if let Some(e) = email {
                    self.email = Input::new(e);
                }
                if self.remember_creds && self.has_password_creds() {
                    let _ = cron::save_credentials(self.base_url.value(), self.email.value(), self.password.value());
                    self.cron_status.has_saved_creds = true;
                }
                let pending = passes.iter().filter(|r| r.needs_parent_approval()).count();
                let msg = if pending > 0 {
                    format!("Signed in as {} · {pending} pending approval.", ctx.student_name)
                } else {
                    format!("Signed in as {} · {} passes loaded.", ctx.student_name, passes.len())
                };
                self.client = Some(client);
                self.ctx = Some(ctx);
                self.clear_academics();
                self.pass_types = types;
                self.set_book(book);
                self.cache_state = CacheState::Fresh;
                self.screen = Screen::Main;
                self.cookie.reset();
                let base = self.base_url.value().trim().trim_end_matches('/').to_string();
                if !base.is_empty() && base != self.config.base_url {
                    self.config.base_url = base;
                    self.persist_config("portal URL");
                }
                self.set_status(Tone::Success, msg);
                if matches!(self.view, View::Timetable | View::Attendance | View::Leave) {
                    self.switch_view(self.view);
                }
            }
            // An explicit sign-in since (ctrl+l) supersedes a silent refresh still in flight.
            WorkerEvent::Reconnected { .. } | WorkerEvent::ReconnectFailed(_) if !self.cache_state.is_refreshing() => {}
            WorkerEvent::Reconnected { client, ctx, types, book, email } => {
                let same_account = self.ctx.as_ref().is_some_and(|c| c.stu_id == ctx.stu_id);
                if !same_account {
                    // A different student than the cache showed: start clean, like a sign-in.
                    return self.handle_worker_event(WorkerEvent::LoginOk { client, ctx, types, book, email });
                }
                if let Some(e) = email
                    && self.email.value().trim().is_empty()
                {
                    self.email = Input::new(e);
                }
                if self.remember_creds && self.has_password_creds() {
                    let _ = cron::save_credentials(self.base_url.value(), self.email.value(), self.password.value());
                    self.cron_status.has_saved_creds = true;
                }
                self.client = Some(client);
                self.ctx = Some(ctx);
                self.pass_types = types;
                self.set_book(book);
                self.cache_state = CacheState::Fresh;
                // Cached data stays on screen while its live copy loads.
                if self.att.is_some() || self.view == View::Attendance {
                    self.request_attendance();
                }
                if self.leave_types.is_some() || self.view == View::Leave {
                    self.request_leave_types(true);
                }
                if self.att_log.is_some() {
                    self.request_attendance_log(false);
                }
                if self.view == View::Timetable {
                    self.request_timetable(false);
                }
                let pending = self.pending_count();
                let msg = if pending > 0 {
                    format!("Up to date · {pending} pending approval.")
                } else {
                    format!("Up to date · {} passes · {} leaves.", self.passes.len(), self.leaves.len())
                };
                self.set_status(Tone::Success, msg);
            }
            WorkerEvent::ReconnectFailed(err) => {
                let updated_at = self.cache_state.updated_at().unwrap_or_else(|| self.epoch_now());
                if api::is_transient_error(&err) {
                    // Offline / rate-limited / server trouble: keep the cached data up.
                    self.set_status(Tone::Warn, format!("Offline — showing cached data · r retries ({err})"));
                    self.cache_state = CacheState::Offline { updated_at, reason: err };
                } else {
                    // The session or the credentials are genuinely no good: sign in again.
                    self.cache_state = CacheState::Fresh;
                    self.screen = Screen::Login;
                    self.login_field = if self.cookie_mode { LoginField::Cookie } else { LoginField::Password };
                    self.login_error = Some(format!("{err} Please sign in again."));
                    self.set_status(Tone::Error, "Session expired — please sign in again.");
                }
            }
            WorkerEvent::UpdateChecked(latest) => self.update_available = latest,
            WorkerEvent::LoginErr(err) => {
                self.busy = false;
                self.screen = Screen::Login;
                if err.contains("HTTP 429") && !self.cookie_mode {
                    self.login_error = Some(format!("{err} Tip: ctrl+k imports a browser session cookie."));
                } else {
                    self.login_error = Some(err.clone());
                }
                self.set_status(Tone::Error, "Sign-in failed.");
            }
            WorkerEvent::RecordsLoaded(res) => {
                self.busy = false;
                match res {
                    Ok(book) => {
                        let (n, l) = (book.passes.len(), book.leaves.len());
                        self.set_book(book);
                        self.set_status(Tone::Success, format!("Refreshed · {n} passes · {l} leaves."));
                    }
                    Err(e) => self.set_status(Tone::Error, format!("Refresh failed: {e}")),
                }
            }
            WorkerEvent::BatchLog { done, total, entry } => {
                self.progress_done = done;
                self.progress_total = total;
                self.run_log.push(entry);
            }
            WorkerEvent::BatchDone {
                created,
                approved,
                skipped,
                failed,
                refreshed,
            } => {
                self.busy = false;
                if let Some(b) = refreshed {
                    self.set_book(b);
                }
                let summary =
                    format!("Done · {created} created · {approved} approved · {skipped} skipped · {failed} failed");
                self.run_log.push(LogEntry::new(
                    if failed == 0 { LogKind::Success } else { LogKind::Error },
                    summary.clone(),
                ));
                self.set_status(if failed == 0 { Tone::Success } else { Tone::Warn }, summary);
            }
            WorkerEvent::ActionDone { entry, refreshed } => {
                self.busy = false;
                if let Some(b) = refreshed {
                    self.set_book(b);
                }
                let tone = if entry.kind == LogKind::Error { Tone::Error } else { Tone::Success };
                self.toast(tone, entry.text.clone());
                self.set_status(tone, entry.text);
            }
            WorkerEvent::CronUpdated { status, entry } => {
                self.busy = false;
                self.cron_status = status;
                self.cron_status.config = self.config.clone();
                let tone = if entry.kind == LogKind::Error { Tone::Error } else { Tone::Success };
                self.toast(tone, entry.text.clone());
                self.set_status(tone, entry.text);
            }
            WorkerEvent::CronDryRunDone(res) => {
                self.busy = false;
                self.show_cron_output = true;
                self.cron_output_is_dry_run = true;
                match res {
                    Ok(lines) => {
                        self.set_status(Tone::Success, "Dry run finished — nothing was submitted.");
                        self.cron_output = lines;
                    }
                    Err(e) => {
                        self.set_status(Tone::Error, "Dry run failed.");
                        self.cron_output = vec![format!("ERROR: {e}")];
                    }
                }
            }
            WorkerEvent::TimetableLoaded { date, result } => {
                self.tt_inflight.remove(&date);
                match result {
                    Ok(day) => {
                        self.tt_errors.remove(&date);
                        self.tt_stale.remove(&date);
                        self.tt_cache.insert(date, day);
                        self.cache_dirty = true;
                        if date == self.tt_date {
                            self.tt_autoscroll();
                        }
                    }
                    Err(e) => {
                        if date == self.tt_date && self.view == View::Timetable {
                            self.set_status(Tone::Error, "Couldn't load the timetable.");
                        }
                        self.tt_errors.insert(date, e);
                    }
                }
            }
            WorkerEvent::WeekLoaded { monday, result } => {
                self.wk_inflight.remove(&monday);
                match result {
                    Ok(week) => {
                        self.wk_errors.remove(&monday);
                        self.wk_stale.remove(&monday);
                        self.wk_cache.insert(monday, week);
                        self.cache_dirty = true;
                        if monday == week_monday(self.tt_date) {
                            self.wk_autoscroll();
                        }
                    }
                    Err(e) => {
                        if monday == week_monday(self.tt_date)
                            && self.view == View::Timetable
                            && self.tt_mode == TtMode::Week
                        {
                            self.set_status(Tone::Error, "Couldn't load the week.");
                        }
                        self.wk_errors.insert(monday, e);
                    }
                }
            }
            WorkerEvent::AttendanceLoaded(res) => {
                self.att_loading = false;
                match res {
                    Ok(summary) => {
                        self.att_error = None;
                        self.att_idx = self.att_idx.min(summary.subjects.len().saturating_sub(1));
                        self.att = Some(summary);
                        self.cache_dirty = true;
                    }
                    Err(e) => {
                        self.att_error = Some(e);
                        self.set_status(Tone::Error, "Couldn't load attendance.");
                    }
                }
            }
            WorkerEvent::AttendanceLogLoaded { subj_id, result } => {
                let open = self.att_log.as_mut().filter(|l| l.subject.id == subj_id);
                match result {
                    Ok(list) => {
                        self.att_log_stale.remove(&subj_id);
                        self.att_log_cache.insert(subj_id, list);
                        self.cache_dirty = true;
                        if let Some(log) = open {
                            log.loading = false;
                            log.error = None;
                        }
                        self.clamp_log_selection();
                    }
                    Err(e) => {
                        if let Some(log) = open {
                            log.loading = false;
                            log.error = Some(e);
                        }
                    }
                }
            }
            WorkerEvent::LeaveTypesLoaded(res) => {
                self.leave_types_loading = false;
                match res {
                    Ok(types) => {
                        self.leave_types_error = None;
                        self.cache_dirty = true;
                        // Keep the Leave form's pick if the new list has the same type.
                        let picked = self.lv.type_idx.map(|_| self.lv_leave());
                        self.leave_types = Some(types);
                        self.lv.type_idx = picked.and_then(|t| t.find_in(&self.leave_choices()));
                        // A pick made against the placeholder list would point at the wrong type.
                        if let Some(form) = self.od.as_mut() {
                            form.leave_idx = None;
                        }
                    }
                    Err(e) => self.leave_types_error = Some(e),
                }
            }
            WorkerEvent::OdPeriodsLoaded { date, result } => {
                self.od_periods_inflight.remove(&date);
                match result {
                    Ok(periods) => {
                        self.od_periods_errors.remove(&date);
                        self.od_periods_cache.insert(date, periods);
                        self.apply_od_match();
                    }
                    Err(e) => {
                        self.od_periods_errors.insert(date, e);
                    }
                }
            }
            WorkerEvent::OdApplied { subj_id, date, leave, result } => {
                let open = self.od.as_mut().filter(|f| f.date == date && f.subj_id == subj_id);
                match result {
                    Ok(_) => {
                        if open.is_some() {
                            self.od = None;
                        }
                        let msg = format!("{leave} applied for {}", date_words(date));
                        self.toast(Tone::Success, msg.clone());
                        self.set_status(Tone::Success, format!("{msg} · refreshing the log…"));
                        if self.att_log.as_ref().is_some_and(|l| l.subject.id == subj_id) {
                            self.request_attendance_log(true);
                        } else {
                            self.att_log_cache.remove(&subj_id);
                        }
                    }
                    Err(e) => {
                        if let Some(form) = open {
                            form.submitting = false;
                            form.error = Some(e.clone());
                        }
                        self.toast(Tone::Error, format!("{leave} not applied: {e}"));
                        self.set_status(Tone::Error, format!("{leave} not applied: {e}"));
                    }
                }
            }
            WorkerEvent::LeavePeriodsLoaded { range, result } => {
                self.lv_periods_inflight.remove(&range);
                match result {
                    Ok(periods) => {
                        self.lv_periods_errors.remove(&range);
                        self.lv_periods_cache.insert(range, periods);
                        if range == self.lv.range() {
                            self.clamp_lv_cursor();
                        }
                    }
                    Err(e) => {
                        self.lv_periods_errors.insert(range, e);
                    }
                }
            }
            WorkerEvent::LeaveApplied { leave, when, result, refreshed } => {
                self.lv.submitting = false;
                match result {
                    Ok(_) => {
                        let msg = format!("Applied {leave} for {when}");
                        self.toast(Tone::Success, msg.clone());
                        self.set_status(Tone::Success, msg);
                        self.lv.reason.reset();
                        self.lv.error = None;
                        self.lv.selected.clear();
                        if let Some(b) = refreshed {
                            self.set_book(b);
                        }
                        // The attendance log now has a leave on those classes.
                        let open = self.att_log.as_ref().map(|l| l.subject.id.clone());
                        self.att_log_cache.retain(|k, _| Some(k) == open.as_ref());
                        if open.is_some() {
                            self.request_attendance_log(true);
                        }
                    }
                    Err(e) => {
                        self.lv.error = Some(e.clone());
                        self.toast(Tone::Error, format!("{leave} not applied: {e}"));
                        self.set_status(Tone::Error, format!("{leave} not applied: {e}"));
                    }
                }
            }
            WorkerEvent::LeaveCancelled { what, result, refreshed } => {
                self.lv.cancelling = false;
                if let Some(b) = refreshed {
                    self.set_book(b);
                }
                match result {
                    Ok(()) => {
                        let msg = format!("Cancelled {what}");
                        self.toast(Tone::Success, msg.clone());
                        self.set_status(Tone::Success, msg);
                    }
                    Err(e) => {
                        self.toast(Tone::Error, format!("Cancel failed: {e}"));
                        self.set_status(Tone::Error, format!("Couldn't cancel {what}: {e}"));
                    }
                }
            }
        }
    }

    pub fn handle_paste(&mut self, text: &str) {
        let clean = normalize_paste(text);
        if let Some(p) = self.palette.as_mut() {
            insert_str(&mut p.input, clean.trim());
            p.selected = 0;
            p.scroll = 0;
            return;
        }
        if let Some(form) = self.od.as_mut() {
            if !form.submitting {
                form.focus = OdFocus::Reason;
                form.error = None;
                insert_str(&mut form.reason, &clean);
            }
            return;
        }
        if let Some(edit) = self.editing.as_mut() {
            insert_str(&mut edit.input, &clean);
            return;
        }
        // On the Leave view a paste always lands in Reason.
        if self.screen == Screen::Main
            && self.view == View::Leave
            && self.confirm_leave_cancel.is_none()
            && self.confirm_cancel.is_none()
        {
            if !self.lv.submitting {
                self.lv.field = LeaveField::Reason;
                self.lv.error = None;
                insert_str(&mut self.lv.reason, &clean);
            }
            return;
        }
        if self.screen == Screen::Login
            && let Some(input) = self.login_input()
        {
            insert_str(input, clean.trim());
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }
        if ctrl && key.code == KeyCode::Char('p') && self.screen == Screen::Main {
            self.toggle_palette();
            return;
        }
        if self.show_help {
            self.show_help = false;
            return;
        }
        // ctrl+v pastes the system clipboard into the focused field (for terminals that don't
        // turn it into a bracketed paste); ctrl+y copies the field's text.
        if ctrl && self.focused_input().is_some() {
            match key.code {
                KeyCode::Char('v') => return self.paste_from_clipboard(),
                KeyCode::Char('y') => return self.copy_to_clipboard(),
                _ => {}
            }
        }
        if self.palette.is_some() {
            return self.handle_palette_key(key);
        }
        match self.screen {
            Screen::Login => self.handle_login_key(key),
            Screen::Main => self.handle_main_key(key),
        }
    }

    /// The text field that has focus, and whether it holds a secret.
    fn focused_input(&self) -> Option<(&Input, bool)> {
        if let Some(p) = &self.palette {
            return Some((&p.input, false));
        }
        if self.screen == Screen::Login {
            return match self.login_field {
                LoginField::BaseUrl => Some((&self.base_url, false)),
                LoginField::Email => Some((&self.email, false)),
                LoginField::Password => Some((&self.password, true)),
                LoginField::Cookie => Some((&self.cookie, true)),
                LoginField::Remember | LoginField::Submit => None,
            };
        }
        if let Some(form) = &self.od {
            return Some((&form.reason, false));
        }
        if let Some(e) = &self.editing {
            return Some((&e.input, false));
        }
        (self.view == View::Leave && self.lv.field == LeaveField::Reason && self.confirm_leave_cancel.is_none())
            .then_some((&self.lv.reason, false))
    }

    fn paste_from_clipboard(&mut self) {
        match clipboard::paste() {
            Ok(text) => self.handle_paste(&text),
            Err(e) => self.toast(Tone::Warn, e),
        }
    }

    fn copy_to_clipboard(&mut self) {
        let Some((input, secret)) = self.focused_input() else {
            return;
        };
        if secret {
            self.toast(Tone::Warn, "Secrets are never copied.");
            return;
        }
        let text = input.value().to_string();
        if text.trim().is_empty() {
            self.toast(Tone::Info, "Nothing to copy.");
            return;
        }
        match clipboard::copy(&text) {
            Ok(()) => self.toast(Tone::Success, "Copied to clipboard"),
            Err(e) => self.toast(Tone::Warn, e),
        }
    }

    // ───────────────────────────── login ─────────────────────────────

    fn login_input(&mut self) -> Option<&mut Input> {
        match self.login_field {
            LoginField::BaseUrl => Some(&mut self.base_url),
            LoginField::Email => Some(&mut self.email),
            LoginField::Password => Some(&mut self.password),
            LoginField::Cookie => Some(&mut self.cookie),
            LoginField::Remember | LoginField::Submit => None,
        }
    }

    fn move_login_field(&mut self, delta: isize) {
        let fields = LoginField::fields(self.cookie_mode);
        let idx = fields.iter().position(|&f| f == self.login_field).unwrap_or(0) as isize;
        let len = fields.len() as isize;
        self.login_field = fields[(idx + delta).rem_euclid(len) as usize];
    }

    fn handle_login_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.busy {
            if key.code == KeyCode::Esc {
                self.should_quit = true;
            }
            return;
        }
        if ctrl && key.code == KeyCode::Char('k') {
            self.cookie_mode = !self.cookie_mode;
            self.login_error = None;
            self.login_field = if self.cookie_mode { LoginField::Cookie } else { LoginField::Email };
            return;
        }
        match key.code {
            KeyCode::Esc => {
                if self.client.is_some() {
                    self.screen = Screen::Main;
                    self.login_error = None;
                } else {
                    self.should_quit = true;
                }
            }
            KeyCode::Tab | KeyCode::Down => self.move_login_field(1),
            KeyCode::BackTab | KeyCode::Up => self.move_login_field(-1),
            KeyCode::Enter => match self.login_field {
                LoginField::Remember => self.remember_creds = !self.remember_creds,
                LoginField::Submit | LoginField::Password | LoginField::Cookie => self.submit_login(),
                _ => self.move_login_field(1),
            },
            KeyCode::Char(' ') if self.login_field == LoginField::Remember => {
                self.remember_creds = !self.remember_creds;
            }
            KeyCode::Char(' ') if self.login_field == LoginField::Submit => self.submit_login(),
            _ => {
                if let Some(input) = self.login_input() {
                    edit_input(input, key);
                }
            }
        }
    }

    fn submit_login(&mut self) {
        if self.cookie_mode {
            self.start_cookie_login();
        } else {
            self.start_login();
        }
    }

    // ───────────────────────────── main ─────────────────────────────

    fn handle_main_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        if let Some(rec) = self.confirm_leave_cancel.clone() {
            self.confirm_leave_cancel = None;
            if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                self.start_leave_cancel(rec);
            } else {
                self.set_status(Tone::Info, "Kept the leave.");
            }
            return;
        }

        if let Some(rec) = self.confirm_cancel.clone() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.confirm_cancel = None;
                    self.start_cancel(rec.id);
                }
                _ => {
                    self.confirm_cancel = None;
                    self.set_status(Tone::Info, "Kept the pass.");
                }
            }
            return;
        }

        if self.editing.is_some() {
            self.handle_edit_key(key);
            return;
        }

        if self.od.is_some() {
            self.handle_od_key(key);
            return;
        }

        if ctrl {
            match key.code {
                KeyCode::Char('l') if !self.busy => {
                    self.screen = Screen::Login;
                    self.login_error = None;
                    self.login_field = if self.cookie_mode { LoginField::Cookie } else { LoginField::Email };
                }
                KeyCode::Char('r') if self.client.is_none() && self.cache_state.is_offline() => self.retry_refresh(),
                KeyCode::Char('r') if !self.busy => self.start_refresh(),
                KeyCode::Char('s') if self.view == View::Leave => self.submit_leave_form(),
                KeyCode::Char('v') if self.view == View::Leave => self.paste_from_clipboard(),
                KeyCode::Char('s') if !self.busy => {
                    self.view = View::Run;
                    self.start_batch_apply();
                }
                _ if self.view == View::Leave && self.lv.field == LeaveField::Reason && !self.lv.submitting => {
                    self.lv.error = None;
                    edit_input(&mut self.lv.reason, key);
                }
                _ => {}
            }
            return;
        }

        // The Reason field takes every key except view switching (tab / F-keys).
        if self.view == View::Leave
            && self.lv.field == LeaveField::Reason
            && !matches!(key.code, KeyCode::Tab | KeyCode::BackTab | KeyCode::F(_))
        {
            self.handle_leave_reason_key(key);
            return;
        }
        // Esc steps out of the Recent list back to the form.
        if self.view == View::Leave && self.lv.field == LeaveField::Recent && key.code == KeyCode::Esc {
            self.lv.field = LeaveField::Submit;
            return;
        }

        // Esc / ⌫ step back out of the attendance log instead of quitting.
        if self.view == View::Attendance
            && self.att_log.is_some()
            && matches!(key.code, KeyCode::Esc | KeyCode::Backspace)
        {
            self.att_log = None;
            return;
        }

        // Offline with cached data: `r` reconnects, whichever view is open.
        if key.code == KeyCode::Char('r') && self.client.is_none() && self.cache_state.is_offline() {
            self.retry_refresh();
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.should_quit = true;
                return;
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                return;
            }
            KeyCode::Tab => {
                self.switch_view(self.view.next());
                return;
            }
            KeyCode::BackTab => {
                self.switch_view(self.view.prev());
                return;
            }
            KeyCode::F(n) if View::from_number(n as usize).is_some() => {
                if let Some(v) = View::from_number(n as usize) {
                    self.switch_view(v);
                }
                return;
            }
            KeyCode::Char(c @ '1'..='9') if View::from_number(c as usize - '0' as usize).is_some() => {
                if let Some(v) = View::from_number(c as usize - '0' as usize) {
                    self.switch_view(v);
                }
                return;
            }
            _ => {}
        }

        // Read-only views keep working while a pass action runs in the background.
        match self.view {
            View::Timetable => return self.handle_timetable_key(key),
            View::Attendance => return self.handle_attendance_key(key),
            View::Leave => return self.handle_leave_key(key),
            _ => {}
        }
        if self.busy {
            return;
        }
        match self.view {
            View::Run => self.handle_run_key(key),
            View::Passes => self.handle_passes_key(key),
            View::Defaults => self.handle_defaults_key(key),
            View::Timetable | View::Attendance | View::Leave => {}
        }
    }

    // ───────────────────────────── timetable ─────────────────────────────

    fn handle_timetable_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('w') {
            self.tt_set_mode(match self.tt_mode {
                TtMode::Day => TtMode::Week,
                TtMode::Week => TtMode::Day,
            });
            return;
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Left | KeyCode::Char('h') => self.tt_step(if shift { -7 } else { -1 }),
            KeyCode::Right | KeyCode::Char('l') => self.tt_step(if shift { 7 } else { 1 }),
            KeyCode::Char('[') => self.tt_step(-7),
            KeyCode::Char(']') => self.tt_step(7),
            KeyCode::Char('t') => self.tt_jump_today(),
            KeyCode::Char('r') => self.request_timetable(true),
            _ if self.tt_mode == TtMode::Week => self.handle_week_key(key),
            KeyCode::PageUp => self.tt_step(-7),
            KeyCode::PageDown => self.tt_step(7),
            KeyCode::Down | KeyCode::Char('j') => {
                let len = self.tt_cache.get(&self.tt_date).map_or(0, |d| d.periods.len());
                let max = len.saturating_sub(self.tt_capacity.get().max(1));
                self.tt_scroll = (self.tt_scroll + 1).min(max);
            }
            KeyCode::Up | KeyCode::Char('k') => self.tt_scroll = self.tt_scroll.saturating_sub(1),
            KeyCode::Home | KeyCode::Char('g') => self.tt_scroll = 0,
            _ => {}
        }
    }

    /// `t`: back to today (and its week).
    fn tt_jump_today(&mut self) {
        let today = self.now().date();
        if self.tt_date != today {
            let week_changed = week_monday(today) != week_monday(self.tt_date);
            self.tt_date = today;
            self.tt_nav_at = None;
            self.tt_autoscroll();
            if week_changed {
                self.wk_autoscroll();
            }
            self.request_timetable(false);
        }
    }

    /// Week-grid-only keys: vertical scrolling and ↵ to open the selected day.
    fn handle_week_key(&mut self, key: KeyEvent) {
        let rows = self.wk_cache.get(&week_monday(self.tt_date)).map_or(0, |w| w.slots().len());
        let cap = self.wk_capacity.get().clamp(1, rows.max(1));
        let max = rows.saturating_sub(cap);
        match key.code {
            KeyCode::Enter => self.tt_set_mode(TtMode::Day),
            KeyCode::Down | KeyCode::Char('j') => self.wk_scroll = (self.wk_scroll + 1).min(max),
            KeyCode::Up | KeyCode::Char('k') => self.wk_scroll = self.wk_scroll.saturating_sub(1).min(max),
            KeyCode::PageDown => self.wk_scroll = (self.wk_scroll + cap).min(max),
            KeyCode::PageUp => self.wk_scroll = self.wk_scroll.min(max).saturating_sub(cap),
            KeyCode::Home | KeyCode::Char('g') => self.wk_scroll = 0,
            KeyCode::End | KeyCode::Char('G') => self.wk_scroll = max,
            _ => {}
        }
    }

    /// Switches Day ↔ Week, keeping the selected date, and loads what the new layout needs.
    fn tt_set_mode(&mut self, mode: TtMode) {
        if self.tt_mode == mode {
            return;
        }
        self.tt_mode = mode;
        self.tt_nav_at = None;
        match mode {
            TtMode::Day => self.tt_autoscroll(),
            TtMode::Week => self.wk_autoscroll(),
        }
        self.request_timetable(false);
    }

    fn tt_step(&mut self, days: i64) {
        let before = week_monday(self.tt_date);
        self.tt_date += Duration::days(days);
        self.tt_nav_at = Some(Instant::now());
        self.tt_autoscroll();
        if week_monday(self.tt_date) != before {
            self.wk_autoscroll();
        }
    }

    /// Scrolls the week grid so the running/next class is in view when the week holds today;
    /// other weeks start at the first time slot.
    fn wk_autoscroll(&mut self) {
        self.wk_scroll = 0;
        let now = self.now();
        let Some(week) = self.wk_cache.get(&week_monday(self.tt_date)) else {
            return;
        };
        if week_monday(now.date()) != week.monday {
            return;
        }
        let slots = week.slots();
        let Some(i) = slots.iter().position(|s| s.end.or(s.start).is_some_and(|t| t > now.time())) else {
            return;
        };
        let cap = self.wk_capacity.get().max(1);
        if i >= cap {
            self.wk_scroll = (i + 1).saturating_sub(cap).min(slots.len().saturating_sub(cap));
        }
    }

    /// Scrolls today's schedule so the running/next class is in view; other days start at the top.
    fn tt_autoscroll(&mut self) {
        self.tt_scroll = 0;
        if self.tt_date != self.now().date() {
            return;
        }
        if let Some(day) = self.tt_cache.get(&self.tt_date)
            && let Some(Highlight::Now(i) | Highlight::Next(i)) = day.highlight(self.now().time())
        {
            let cap = self.tt_capacity.get().max(1);
            if i >= cap {
                self.tt_scroll = (i + 1).saturating_sub(cap).min(day.periods.len().saturating_sub(cap));
            }
        }
    }

    /// The running/next class when viewing today.
    pub fn tt_highlight(&self) -> Option<Highlight> {
        if self.tt_date != self.now().date() {
            return None;
        }
        self.tt_cache.get(&self.tt_date)?.highlight(self.now().time())
    }

    /// Load state of the selected day.
    pub fn timetable_state(&self) -> Fetch<'_, DayTimetable> {
        if let Some(day) = self.tt_cache.get(&self.tt_date) {
            return Fetch::Ready(day);
        }
        if self.ctx.is_none() {
            return Fetch::NotSignedIn;
        }
        if !self.has_program_meta() {
            return Fetch::NeedsResignIn;
        }
        if self.client.is_none() && self.cache_state.is_offline() {
            return Fetch::Failed(OFFLINE_NOT_CACHED);
        }
        match self.tt_errors.get(&self.tt_date) {
            Some(e) => Fetch::Failed(e),
            None => Fetch::Loading,
        }
    }

    /// Fetches what the current layout shows: the selected day, or its whole week.
    pub fn request_timetable(&mut self, force: bool) {
        match self.tt_mode {
            TtMode::Day => self.request_day_timetable(force),
            TtMode::Week => self.request_week_timetable(force),
        }
    }

    /// Fetches the selected day unless it's cached, loading or failed (`force` refetches).
    fn request_day_timetable(&mut self, force: bool) {
        let date = self.tt_date;
        if self.tt_inflight.contains(&date) {
            return;
        }
        let fresh = self.tt_cache.contains_key(&date) && !self.tt_stale.contains(&date);
        if !force && (fresh || self.tt_errors.contains_key(&date)) {
            return;
        }
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            return;
        };
        if !ctx.has_program_meta() {
            return;
        }
        if force {
            self.tt_errors.remove(&date);
            self.set_status(Tone::Info, format!("Refreshing {}…", date.format("%a %d %b")));
        }
        self.tt_inflight.insert(date);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerEvent::TimetableLoaded {
                date,
                result: client.get_timetable(&ctx, date),
            });
        });
    }

    /// Load state of the selected day's week.
    pub fn week_state(&self) -> Fetch<'_, WeekTimetable> {
        let monday = week_monday(self.tt_date);
        if let Some(week) = self.wk_cache.get(&monday) {
            return Fetch::Ready(week);
        }
        if self.ctx.is_none() {
            return Fetch::NotSignedIn;
        }
        if !self.has_program_meta() {
            return Fetch::NeedsResignIn;
        }
        if self.client.is_none() && self.cache_state.is_offline() {
            return Fetch::Failed(OFFLINE_NOT_CACHED);
        }
        match self.wk_errors.get(&monday) {
            Some(e) => Fetch::Failed(e),
            None => Fetch::Loading,
        }
    }

    /// Fetches the selected day's week unless it's cached, loading or failed (`force` refetches).
    fn request_week_timetable(&mut self, force: bool) {
        let monday = week_monday(self.tt_date);
        if self.wk_inflight.contains(&monday) {
            return;
        }
        let fresh = self.wk_cache.contains_key(&monday) && !self.wk_stale.contains(&monday);
        if !force && (fresh || self.wk_errors.contains_key(&monday)) {
            return;
        }
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            return;
        };
        if !ctx.has_program_meta() {
            return;
        }
        if force {
            self.wk_errors.remove(&monday);
            self.set_status(Tone::Info, format!("Refreshing the week of {}…", monday.format("%-d %b")));
        }
        self.wk_inflight.insert(monday);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerEvent::WeekLoaded {
                monday,
                result: client.get_week_timetable(&ctx, monday),
            });
        });
    }

    // ───────────────────────────── attendance ─────────────────────────────

    fn handle_attendance_key(&mut self, key: KeyEvent) {
        if self.att_log.is_some() {
            self.handle_attendance_log_key(key);
            return;
        }
        let len = self.att.as_ref().map_or(0, |a| a.subjects.len());
        match key.code {
            KeyCode::Down | KeyCode::Char('j') if len > 0 => self.att_idx = (self.att_idx + 1).min(len - 1),
            KeyCode::Up | KeyCode::Char('k') => self.att_idx = self.att_idx.saturating_sub(1),
            KeyCode::Home | KeyCode::Char('g') => self.att_idx = 0,
            KeyCode::End | KeyCode::Char('G') => self.att_idx = len.saturating_sub(1),
            KeyCode::Char('r') => {
                self.att_log_cache.clear();
                self.request_attendance();
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.open_attendance_log(),
            _ => {}
        }
    }

    fn handle_attendance_log_key(&mut self, key: KeyEvent) {
        let visible = self.visible_log().len();
        let last = visible.saturating_sub(1);
        let page = self.att_log_capacity.get().clamp(1, 1000);
        let Some(log) = self.att_log.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Left | KeyCode::Char('h') => {
                self.att_log = None;
                return;
            }
            KeyCode::Char('f') | KeyCode::Tab => {
                log.filter = log.filter.next();
                log.scroll = 0;
                log.selected = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => log.selected = (log.selected + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => log.selected = log.selected.saturating_sub(1),
            KeyCode::PageDown => log.selected = (log.selected + page).min(last),
            KeyCode::PageUp => log.selected = log.selected.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => log.selected = 0,
            KeyCode::End | KeyCode::Char('G') => log.selected = last,
            KeyCode::Enter => return self.open_od(),
            KeyCode::Char('r') => return self.request_attendance_log(true),
            _ => {}
        }
        self.clamp_log_selection();
    }

    /// Keeps the log's selected row valid and scrolled into view.
    fn clamp_log_selection(&mut self) {
        let visible = self.visible_log().len();
        let cap = self.att_log_capacity.get().max(1);
        if let Some(log) = self.att_log.as_mut() {
            log.selected = log.selected.min(visible.saturating_sub(1));
            if log.selected < log.scroll {
                log.scroll = log.selected;
            } else if log.selected >= log.scroll.saturating_add(cap) {
                log.scroll = log.selected + 1 - cap;
            }
        }
    }

    /// The highlighted attendance-log row.
    pub fn selected_log_entry(&self) -> Option<&AttendanceLogEntry> {
        let log = self.att_log.as_ref()?;
        self.visible_log().get(log.selected).copied()
    }

    /// Load state of the attendance summary.
    pub fn attendance_state(&self) -> Fetch<'_, AttendanceSummary> {
        // Stale data stays on screen while a refresh runs.
        if let Some(a) = &self.att {
            return Fetch::Ready(a);
        }
        if self.ctx.is_none() {
            return Fetch::NotSignedIn;
        }
        if !self.has_program_meta() {
            return Fetch::NeedsResignIn;
        }
        if self.client.is_none() && self.cache_state.is_offline() {
            return Fetch::Failed(OFFLINE_NOT_CACHED);
        }
        match (&self.att_error, self.att_loading) {
            (Some(e), false) => Fetch::Failed(e),
            _ => Fetch::Loading,
        }
    }

    pub fn request_attendance(&mut self) {
        if self.att_loading {
            return;
        }
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            return;
        };
        if !ctx.has_program_meta() {
            return;
        }
        self.att_loading = true;
        self.att_error = None;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerEvent::AttendanceLoaded(client.get_attendance(&ctx)));
        });
    }

    fn open_attendance_log(&mut self) {
        let Some(subject) = self.att.as_ref().and_then(|a| a.subjects.get(self.att_idx)).cloned() else {
            return;
        };
        if subject.id.is_empty() {
            self.set_status(Tone::Warn, format!("No subject id for {} — can't open its log.", subject.label()));
            return;
        }
        self.att_log = Some(AttendanceLogView::new(subject));
        self.request_attendance_log(false);
    }

    /// Loads the open subject's log; `force` refetches while the cached rows stay on screen.
    fn request_attendance_log(&mut self, force: bool) {
        let Some(log) = self.att_log.as_mut() else {
            return;
        };
        let id = log.subject.id.clone();
        let fresh = self.att_log_cache.contains_key(&id) && !self.att_log_stale.contains(&id);
        if log.loading || (!force && fresh) {
            return;
        }
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            return;
        };
        log.loading = true;
        log.error = None;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = client.get_attendance_log(&ctx, &id);
            let _ = tx.send(WorkerEvent::AttendanceLogLoaded { subj_id: id, result });
        });
    }

    /// The open log's entries after the filter.
    pub fn visible_log(&self) -> Vec<&AttendanceLogEntry> {
        let Some(log) = &self.att_log else {
            return Vec::new();
        };
        self.att_log_cache
            .get(&log.subject.id)
            .map(|list| list.iter().filter(|e| log.filter.keeps(e)).collect())
            .unwrap_or_default()
    }

    /// All cached entries for the open log (unfiltered).
    pub fn open_log_entries(&self) -> Option<&Vec<AttendanceLogEntry>> {
        self.att_log_cache.get(&self.att_log.as_ref()?.subject.id)
    }

    // ───────────────────────────── period-wise OD ─────────────────────────────

    /// `↵` on a log row: opens the Apply OD modal for an absent class, or says why not.
    fn open_od(&mut self) {
        let Some(entry) = self.selected_log_entry().cloned() else {
            return;
        };
        let Some(log) = self.att_log.as_ref() else {
            return;
        };
        let (subj_id, subject) = (log.subject.id.clone(), log.subject.label().to_string());
        let when = entry.date().map(date_words).unwrap_or_else(|| entry.for_date.clone());
        if entry.present {
            let msg = format!("Marked present on {when} — no OD needed.");
            self.toast(Tone::Info, msg.clone());
            self.set_status(Tone::Info, msg);
            return;
        }
        if entry.has_active_leave() {
            let msg = format!("Already has a leave: {} ({when}).", entry.leave_label());
            self.toast(Tone::Warn, msg.clone());
            self.set_status(Tone::Warn, msg);
            return;
        }
        let Some(date) = entry.date() else {
            self.toast(Tone::Error, "This class has no readable date.");
            return;
        };
        if self.ctx.is_none() {
            self.toast(Tone::Warn, "Sign in first (ctrl+l).");
            return;
        }
        self.od = Some(OdForm {
            subj_id,
            subject,
            entry,
            date,
            selected: Vec::new(),
            cursor: 0,
            matched: None,
            leave_idx: None,
            focus: OdFocus::Reason,
            reason: Input::default(),
            submitting: false,
            error: None,
        });
        // Cached loads are reused; ones that failed earlier are retried.
        self.request_leave_types(self.leave_types_error.is_some());
        self.request_od_periods(date, self.od_periods_errors.contains_key(&date));
        self.apply_od_match();
        self.set_status(Tone::Info, format!("OD for {when} · type a reason, ↵ applies"));
    }

    fn request_leave_types(&mut self, force: bool) {
        if self.leave_types_loading || (!force && (self.leave_types.is_some() || self.leave_types_error.is_some())) {
            return;
        }
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            return;
        };
        self.leave_types_loading = true;
        self.leave_types_error = None;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerEvent::LeaveTypesLoaded(client.get_leave_types(&ctx)));
        });
    }

    fn request_od_periods(&mut self, date: NaiveDate, force: bool) {
        if self.od_periods_inflight.contains(&date) {
            return;
        }
        if !force && (self.od_periods_cache.contains_key(&date) || self.od_periods_errors.contains_key(&date)) {
            return;
        }
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            return;
        };
        self.od_periods_errors.remove(&date);
        self.od_periods_inflight.insert(date);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerEvent::OdPeriodsLoaded { date, result: client.get_day_periods(&ctx, date) });
        });
    }

    /// Pre-selects the matched period(s) once the open form's day has loaded.
    fn apply_od_match(&mut self) {
        let Some(form) = self.od.as_mut() else {
            return;
        };
        if form.matched.is_some() {
            return;
        }
        let Some(periods) = self.od_periods_cache.get(&form.date) else {
            return;
        };
        let (selected, how) = match_periods(periods, &form.entry, &form.subject);
        form.cursor = selected.first().copied().unwrap_or(0);
        form.selected = selected;
        form.matched = Some(how);
    }

    /// The open form's periods: loading, failed, or ready.
    pub fn od_periods_state(&self) -> Fetch<'_, Vec<Period>> {
        let Some(form) = &self.od else {
            return Fetch::NotSignedIn;
        };
        if let Some(p) = self.od_periods_cache.get(&form.date) {
            return Fetch::Ready(p);
        }
        match self.od_periods_errors.get(&form.date) {
            Some(e) => Fetch::Failed(e),
            None => Fetch::Loading,
        }
    }

    /// Leave types to choose from (OD · Medical Leave · Leave until/unless MyCamu sends some).
    pub fn leave_choices(&self) -> Vec<LeaveType> {
        match &self.leave_types {
            Some(t) if !t.is_empty() => t.clone(),
            _ => LeaveType::fallback(),
        }
    }

    /// The open form's leave type.
    pub fn od_leave(&self) -> LeaveType {
        let choices = self.leave_choices();
        let idx = self.od.as_ref().and_then(|f| f.leave_idx).unwrap_or_else(|| default_leave_index(&choices));
        choices[idx.min(choices.len() - 1)].clone()
    }

    fn cycle_leave(&mut self, delta: isize) {
        let choices = self.leave_choices();
        let current = self.od.as_ref().and_then(|f| f.leave_idx).unwrap_or_else(|| default_leave_index(&choices));
        if let Some(form) = self.od.as_mut() {
            form.leave_idx = Some((current as isize + delta).rem_euclid(choices.len() as isize) as usize);
        }
    }

    fn handle_od_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let n = match self.od_periods_state() {
            Fetch::Ready(p) => p.len(),
            _ => 0,
        };
        let Some(form) = self.od.as_mut() else {
            return;
        };
        if form.submitting {
            if key.code == KeyCode::Esc {
                self.od = None;
                self.set_status(Tone::Info, "Still applying in the background — you'll get a toast.");
            }
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.od = None;
                self.set_status(Tone::Info, "Closed without applying.");
            }
            KeyCode::Enter => self.submit_od(),
            KeyCode::Tab => self.cycle_leave(1),
            KeyCode::BackTab => self.cycle_leave(-1),
            KeyCode::Char('r') if ctrl => {
                let date = form.date;
                let retry_types = self.leave_types_error.is_some();
                self.request_leave_types(retry_types);
                self.request_od_periods(date, self.od_periods_errors.contains_key(&date));
            }
            _ if form.focus == OdFocus::Periods => match key.code {
                KeyCode::Up => form.cursor = form.cursor.saturating_sub(1),
                KeyCode::Down if form.cursor + 1 >= n => form.focus = OdFocus::Reason,
                KeyCode::Down => form.cursor += 1,
                KeyCode::Char(' ') if n > 0 => {
                    let i = form.cursor.min(n - 1);
                    match form.selected.binary_search(&i) {
                        Ok(pos) => {
                            form.selected.remove(pos);
                        }
                        Err(pos) => form.selected.insert(pos, i),
                    }
                    form.error = None;
                }
                KeyCode::Left => self.cycle_leave(-1),
                KeyCode::Right => self.cycle_leave(1),
                _ => {
                    form.focus = OdFocus::Reason;
                    form.error = None;
                    edit_input(&mut form.reason, key);
                }
            },
            KeyCode::Up | KeyCode::Down if n > 0 && !ctrl => form.focus = OdFocus::Periods,
            _ => {
                form.error = None;
                edit_input(&mut form.reason, key);
            }
        }
    }

    /// Why the open form can't be submitted yet (`None` = ready).
    pub fn od_blocker(&self) -> Option<String> {
        let form = self.od.as_ref()?;
        match self.od_periods_state() {
            Fetch::Ready(p) if p.is_empty() => return Some("MyCamu lists no periods for this day.".into()),
            Fetch::Ready(_) => {}
            Fetch::Failed(_) => return Some("Couldn't load the periods — ctrl+r retries.".into()),
            _ => return Some("Still loading the day's periods…".into()),
        }
        if form.selected.is_empty() {
            return Some("Select at least one period (↑↓ then space).".into());
        }
        if self.leave_types_loading {
            return Some("Still loading leave types…".into());
        }
        if form.reason.value().trim().is_empty() {
            return Some("Type or paste a reason first.".into());
        }
        None
    }

    /// The `crtLv` body the open form would send.
    pub fn od_payload(&self) -> Option<LeaveApplyPayload> {
        let form = self.od.as_ref()?;
        let ctx = self.ctx.as_ref()?;
        let Fetch::Ready(periods) = self.od_periods_state() else {
            return None;
        };
        let ids: Vec<String> = form.selected.iter().filter_map(|&i| periods.get(i)).map(|p| p.id.clone()).collect();
        Some(build_leave_payload(ctx, &self.od_leave().code, form.date, ids, form.reason.value()))
    }

    fn submit_od(&mut self) {
        if let Some(why) = self.od_blocker() {
            if let Some(form) = self.od.as_mut() {
                form.error = Some(why.clone());
            }
            self.set_status(Tone::Warn, why);
            return;
        }
        let Some(payload) = self.od_payload() else {
            return;
        };
        if payload.periods.iter().any(String::is_empty) {
            if let Some(form) = self.od.as_mut() {
                form.error = Some("MyCamu sent a period without an id — can't apply.".into());
            }
            return;
        }
        let Some(client) = self.client.clone() else {
            if let Some(form) = self.od.as_mut() {
                form.error = Some("Not connected — sign in again (ctrl+l after esc).".into());
            }
            return;
        };
        let leave = self.od_leave().short().to_string();
        let Some(form) = self.od.as_mut() else {
            return;
        };
        form.submitting = true;
        form.error = None;
        let (subj_id, date) = (form.subj_id.clone(), form.date);
        self.set_status(Tone::Info, format!("Applying {leave} for {}…", date_words(date)));
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = client.apply_leave(&payload);
            let _ = tx.send(WorkerEvent::OdApplied { subj_id, date, leave, result });
        });
    }

    // ───────────────────────────── leave / OD view ─────────────────────────────

    /// The Leave form's leave type.
    pub fn lv_leave(&self) -> LeaveType {
        let choices = self.leave_choices();
        let idx = self.lv.type_idx.unwrap_or_else(|| default_leave_index(&choices));
        choices[idx.min(choices.len() - 1)].clone()
    }

    fn lv_cycle_type(&mut self, delta: isize) {
        let choices = self.leave_choices();
        let current = self.lv.type_idx.unwrap_or_else(|| default_leave_index(&choices));
        self.lv.type_idx = Some((current as isize + delta).rem_euclid(choices.len() as isize) as usize);
        self.lv.error = None;
    }

    fn lv_cycle_scope(&mut self, delta: isize) {
        self.lv.scope = self.lv.scope.cycle(delta);
        self.lv.error = None;
        self.lv.clamp_partial();
        if self.lv.scope == LeaveScope::PeriodWise {
            self.lv.nav_at = None;
        }
    }

    /// Moves `delta` rows through the form (no wrap).
    fn lv_move_field(&mut self, delta: isize) {
        let fields = LeaveField::form(self.lv.scope);
        let idx = fields.iter().position(|&f| f == self.lv.field).unwrap_or(0) as isize;
        self.lv.field = fields[(idx + delta).clamp(0, fields.len() as isize - 1) as usize];
    }

    fn lv_to_recent(&mut self) {
        if self.leaves.is_empty() {
            self.toast(Tone::Info, "No leaves or ODs yet.");
            return;
        }
        self.lv.recent_idx = self.lv.recent_idx.min(self.leaves.len() - 1);
        self.lv.field = LeaveField::Recent;
    }

    /// Steps a date row by `days`; End follows Start (and vice versa), the half day stays inside.
    fn lv_step_date(&mut self, field: LeaveField, days: i64) {
        let d = Duration::days(days);
        let lv = &mut self.lv;
        match field {
            LeaveField::Start => {
                lv.start += d;
                if lv.start > lv.end {
                    lv.end = lv.start;
                }
            }
            LeaveField::End => {
                lv.end += d;
                if lv.end < lv.start {
                    lv.start = lv.end;
                }
            }
            LeaveField::Partial => lv.partial += d,
            _ => return,
        }
        lv.clamp_partial();
        lv.error = None;
        lv.nav_at = Some(Instant::now());
        self.clamp_lv_cursor();
    }

    /// Sets a date typed inline.
    fn lv_set_date(&mut self, field: LeaveField, d: NaiveDate) -> Result<(), String> {
        let lv = &mut self.lv;
        match field {
            LeaveField::Start => {
                lv.start = d;
                lv.end = lv.end.max(d);
            }
            LeaveField::End => {
                lv.end = d;
                lv.start = lv.start.min(d);
            }
            LeaveField::Partial if d < lv.start || d > lv.end => {
                return Err("Half-day date must be between Start and End.".into());
            }
            LeaveField::Partial => lv.partial = d,
            _ => return Ok(()),
        }
        lv.clamp_partial();
        lv.error = None;
        lv.nav_at = Some(Instant::now());
        self.clamp_lv_cursor();
        Ok(())
    }

    fn lv_date(&self, field: LeaveField) -> NaiveDate {
        match field {
            LeaveField::End => self.lv.end,
            LeaveField::Partial => self.lv.partial,
            _ => self.lv.start,
        }
    }

    /// Load state of the periods for the form's date range.
    pub fn lv_periods_state(&self) -> Fetch<'_, Vec<Period>> {
        let range = self.lv.range();
        if let Some(p) = self.lv_periods_cache.get(&range) {
            return Fetch::Ready(p);
        }
        if self.ctx.is_none() {
            return Fetch::NotSignedIn;
        }
        if !self.has_program_meta() {
            return Fetch::NeedsResignIn;
        }
        match self.lv_periods_errors.get(&range) {
            Some(e) => Fetch::Failed(e),
            None => Fetch::Loading,
        }
    }

    fn lv_periods(&self) -> &[Period] {
        match self.lv_periods_state() {
            Fetch::Ready(p) => p,
            _ => &[],
        }
    }

    fn clamp_lv_cursor(&mut self) {
        let n = self.lv_periods().len();
        self.lv.cursor = self.lv.cursor.min(n.saturating_sub(1));
    }

    /// Fetches the range's periods unless cached, loading or failed (`force` refetches).
    pub fn request_lv_periods(&mut self, force: bool) {
        let range = self.lv.range();
        if self.lv_periods_inflight.contains(&range) {
            return;
        }
        if !force && (self.lv_periods_cache.contains_key(&range) || self.lv_periods_errors.contains_key(&range)) {
            return;
        }
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            return;
        };
        if !ctx.has_program_meta() {
            return;
        }
        self.lv_periods_errors.remove(&range);
        self.lv_periods_inflight.insert(range);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = client.get_range_periods(&ctx, range.0, range.1);
            let _ = tx.send(WorkerEvent::LeavePeriodsLoaded { range, result });
        });
    }

    /// Selected period ids that exist in the current range's list (list order).
    pub fn lv_selected_ids(&self) -> Vec<String> {
        self.lv_periods()
            .iter()
            .filter(|p| self.lv.selected.contains(&p.id))
            .map(|p| p.id.clone())
            .collect()
    }

    fn lv_toggle_period(&mut self) {
        let Some(id) = self.lv_periods().get(self.lv.cursor).map(|p| p.id.clone()) else {
            return;
        };
        match self.lv.selected.iter().position(|x| *x == id) {
            Some(i) => {
                self.lv.selected.remove(i);
            }
            None => self.lv.selected.push(id),
        }
        self.lv.error = None;
    }

    /// `a`: select every listed period, or clear them when all are already selected.
    fn lv_toggle_all_periods(&mut self) {
        let ids: Vec<String> = self.lv_periods().iter().map(|p| p.id.clone()).collect();
        if ids.is_empty() {
            return;
        }
        if ids.iter().all(|id| self.lv.selected.contains(id)) {
            self.lv.selected.retain(|id| !ids.contains(id));
        } else {
            for id in ids {
                if !self.lv.selected.contains(&id) {
                    self.lv.selected.push(id);
                }
            }
        }
        self.lv.error = None;
    }

    fn handle_leave_reason_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc | KeyCode::Enter => self.lv.field = LeaveField::Submit,
            KeyCode::Up => self.lv_move_field(-1),
            KeyCode::Down => self.lv_move_field(1),
            _ if self.lv.submitting => {}
            _ => {
                self.lv.error = None;
                edit_input(&mut self.lv.reason, key);
            }
        }
    }

    fn handle_leave_key(&mut self, key: KeyEvent) {
        if self.lv.field == LeaveField::Recent {
            return self.handle_leave_recent_key(key);
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let field = self.lv.field;
        let n = self.lv_periods().len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if field == LeaveField::Periods && self.lv.cursor > 0 => {
                self.lv.cursor -= 1;
            }
            KeyCode::Down | KeyCode::Char('j') if field == LeaveField::Periods && self.lv.cursor + 1 < n => {
                self.lv.cursor += 1;
            }
            KeyCode::Up | KeyCode::Char('k') => self.lv_move_field(-1),
            KeyCode::Down | KeyCode::Char('j') if field == LeaveField::Submit => self.lv_to_recent(),
            KeyCode::Down | KeyCode::Char('j') => self.lv_move_field(1),
            KeyCode::Char('l') => self.lv_to_recent(),
            KeyCode::Left | KeyCode::Right => {
                let dir: i64 = if key.code == KeyCode::Left { -1 } else { 1 };
                match field {
                    LeaveField::Type => self.lv_cycle_type(dir as isize),
                    LeaveField::Scope => self.lv_cycle_scope(dir as isize),
                    LeaveField::Session => self.lv.session = self.lv.session.toggle(),
                    f if f.is_date() => self.lv_step_date(f, if shift { dir * 7 } else { dir }),
                    _ => {}
                }
            }
            KeyCode::Char('[') | KeyCode::PageUp if field.is_date() => self.lv_step_date(field, -7),
            KeyCode::Char(']') | KeyCode::PageDown if field.is_date() => self.lv_step_date(field, 7),
            KeyCode::Char(' ') => match field {
                LeaveField::Type => self.lv_cycle_type(1),
                LeaveField::Scope => self.lv_cycle_scope(1),
                LeaveField::Session => self.lv.session = self.lv.session.toggle(),
                LeaveField::Periods => self.lv_toggle_period(),
                LeaveField::Submit => self.submit_leave_form(),
                _ => {}
            },
            KeyCode::Enter if field == LeaveField::Submit => self.submit_leave_form(),
            KeyCode::Enter => self.lv_move_field(1),
            KeyCode::Char('e') | KeyCode::Backspace if field.is_date() => {
                let mut input = Input::new(self.lv_date(field).format("%-d %b %Y").to_string());
                if key.code == KeyCode::Backspace {
                    input.handle(InputRequest::DeletePrevChar);
                }
                self.editing = Some(Editing { target: EditTarget::Leave(field), input });
            }
            KeyCode::Char('a') if self.lv.scope == LeaveScope::PeriodWise => self.lv_toggle_all_periods(),
            KeyCode::Char('a') if field == LeaveField::Session => self.lv.session = Session::Am,
            KeyCode::Char('p') if field == LeaveField::Session => self.lv.session = Session::Pm,
            KeyCode::Char('t') => {
                let today = self.now().date();
                let _ = self.lv_set_date(LeaveField::Start, today);
                let _ = self.lv_set_date(LeaveField::End, today);
                self.lv.partial = today;
            }
            KeyCode::Char('r') => self.lv_refresh(),
            _ => {}
        }
    }

    fn handle_leave_recent_key(&mut self, key: KeyEvent) {
        let last = self.leaves.len().saturating_sub(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if self.lv.recent_idx == 0 => self.lv.field = LeaveField::Submit,
            KeyCode::Up | KeyCode::Char('k') => self.lv.recent_idx -= 1,
            KeyCode::Down | KeyCode::Char('j') => self.lv.recent_idx = (self.lv.recent_idx + 1).min(last),
            KeyCode::Home | KeyCode::Char('g') => self.lv.recent_idx = 0,
            KeyCode::End | KeyCode::Char('G') => self.lv.recent_idx = last,
            KeyCode::Char('c') => self.lv_ask_cancel(),
            KeyCode::Char('l') | KeyCode::Char('h') | KeyCode::Left => self.lv.field = LeaveField::Submit,
            KeyCode::Char('r') => self.lv_refresh(),
            _ => {}
        }
    }

    /// `r`: reload `getAllleave/`, and retry leave types / periods that failed.
    fn lv_refresh(&mut self) {
        if !self.busy {
            self.start_refresh();
        }
        self.request_leave_types(self.leave_types_error.is_some());
        if self.lv.scope == LeaveScope::PeriodWise {
            let failed = self.lv_periods_errors.contains_key(&self.lv.range());
            self.request_lv_periods(failed);
        }
    }

    /// `Thu, 17 Dec 2026` or `Thu, 17 Dec 2026 → Sat, 19 Dec 2026`.
    pub fn lv_when(&self) -> String {
        if self.lv.start == self.lv.end {
            date_words(self.lv.start)
        } else {
            format!("{} → {}", date_words(self.lv.start), date_words(self.lv.end))
        }
    }

    /// The `crtLv` body the Leave form would send, or why it can't be sent yet.
    pub fn lv_payload(&self) -> Result<LeaveApplyPayload, String> {
        let ctx = self.ctx.as_ref().ok_or("Not signed in — press ctrl+l.")?;
        if self.leave_types_loading {
            return Err("Still loading leave types…".into());
        }
        let span = match self.lv.scope {
            LeaveScope::FullDay => LeaveSpan::FullDay,
            LeaveScope::HalfDay => LeaveSpan::HalfDay { date: self.lv.partial, session: self.lv.session },
            LeaveScope::PeriodWise => match self.lv_periods_state() {
                Fetch::Ready(p) if p.is_empty() => return Err("MyCamu lists no periods for these dates.".into()),
                Fetch::Ready(_) => LeaveSpan::Periods(self.lv_selected_ids()),
                Fetch::Failed(_) => return Err("Couldn't load the periods — r retries.".into()),
                Fetch::NeedsResignIn => return Err("Sign in again (ctrl+l) to load periods.".into()),
                _ => return Err("Still loading the periods…".into()),
            },
        };
        try_leave_payload(ctx, &self.lv_leave().code, self.lv.start, self.lv.end, &span, self.lv.reason.value())
    }

    /// `↵` on Apply / `ctrl+s`: validates, then sends `crtLv` in the background.
    fn submit_leave_form(&mut self) {
        if self.lv.submitting {
            return;
        }
        let payload = match self.lv_payload() {
            Ok(p) => p,
            Err(e) => {
                self.lv.error = Some(e.clone());
                self.set_status(Tone::Warn, e);
                return;
            }
        };
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            self.lv.error = Some("Not connected — sign in again (ctrl+l).".into());
            return;
        };
        let leave = self.lv_leave().short().to_string();
        let when = self.lv_when();
        self.lv.submitting = true;
        self.lv.error = None;
        self.set_status(Tone::Info, format!("Applying {leave} for {when}…"));
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = client.apply_leave(&payload);
            let refreshed = result.is_ok().then(|| client.list_leave_book(&ctx.stu_id).ok()).flatten();
            let _ = tx.send(WorkerEvent::LeaveApplied { leave, when, result, refreshed });
        });
    }

    /// `Medical Leave for Thu 17 Dec`.
    fn leave_what(rec: &LeaveRecord) -> String {
        let ty = if rec.leave_type.is_empty() { "leave" } else { rec.leave_type.as_str() };
        format!("{ty} for {}", rec.range_words())
    }

    /// `c` in Recent: asks before cancelling an eligible leave, or says why it can't be.
    fn lv_ask_cancel(&mut self) {
        let Some(rec) = self.leaves.get(self.lv.recent_idx).cloned() else {
            return;
        };
        if self.lv.cancelling {
            self.toast(Tone::Info, "Already cancelling — one moment.");
            return;
        }
        if rec.can_cancel() {
            self.set_status(Tone::Warn, format!("Cancel {}?  y cancel · any key keeps it", Self::leave_what(&rec)));
            self.confirm_leave_cancel = Some(rec);
            return;
        }
        let why = match rec.status_kind() {
            crate::leave::LeaveStatus::Cancelled => "That leave is already cancelled.",
            crate::leave::LeaveStatus::Approved => "Approved leaves can't be cancelled here.",
            _ => "MyCamu doesn't allow cancelling this leave.",
        };
        self.toast(Tone::Info, why);
        self.set_status(Tone::Info, why);
    }

    fn start_leave_cancel(&mut self, rec: LeaveRecord) {
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            self.set_status(Tone::Warn, "Not signed in — press ctrl+l.");
            return;
        };
        let what = Self::leave_what(&rec);
        self.lv.cancelling = true;
        self.set_status(Tone::Info, format!("Cancelling {what}…"));
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = client.cancel_leave(&rec);
            let refreshed = client.list_leave_book(&ctx.stu_id).ok();
            let _ = tx.send(WorkerEvent::LeaveCancelled { what, result, refreshed });
        });
    }

    fn handle_run_key(&mut self, key: KeyEvent) {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let idx = RunField::ALL.iter().position(|&f| f == self.run_field).unwrap_or(0);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.run_field = RunField::ALL[idx.saturating_sub(1)],
            KeyCode::Down | KeyCode::Char('j') => self.run_field = RunField::ALL[(idx + 1).min(2)],
            KeyCode::Left => self.step_date(if shift { -7 } else { -1 }),
            KeyCode::Right => self.step_date(if shift { 7 } else { 1 }),
            KeyCode::PageUp => self.step_date(-7),
            KeyCode::PageDown => self.step_date(7),
            KeyCode::Enter | KeyCode::Char('r') => self.start_batch_apply(),
            KeyCode::Char('e') | KeyCode::Backspace => {
                let (target, raw) = match self.run_field {
                    RunField::Start => (EditTarget::StartDate, self.start_date.clone()),
                    RunField::End | RunField::Run => {
                        self.run_field = RunField::End;
                        (EditTarget::EndDate, self.end_date.clone())
                    }
                };
                let value = parse_flexible_date(&raw)
                    .map(|d| d.format("%-d %b %Y").to_string())
                    .unwrap_or(raw);
                let mut input = Input::new(value);
                if key.code == KeyCode::Backspace {
                    input.handle(InputRequest::DeletePrevChar);
                }
                self.editing = Some(Editing { target, input });
            }
            KeyCode::Char('d') => {
                self.reset_dates();
                self.show_run_log = false;
                self.set_status(Tone::Info, "Dates reset to your defaults.");
            }
            KeyCode::Char('l') if !self.run_log.is_empty() => self.show_run_log = !self.show_run_log,
            _ => {}
        }
    }

    fn step_date(&mut self, delta: i64) {
        let field = match self.run_field {
            RunField::Run => {
                self.run_field = RunField::End;
                RunField::End
            }
            f => f,
        };
        let (Ok(start), Ok(end)) = (parse_flexible_date(&self.start_date), parse_flexible_date(&self.end_date)) else {
            self.set_status(Tone::Error, "Fix the date first (e.g. 17 Dec 2026) or press d to reset.");
            return;
        };
        let (mut start, mut end) = (start, end);
        if field == RunField::Start {
            start += Duration::days(delta);
            if start > end {
                end = start;
            }
        } else {
            end += Duration::days(delta);
            if end < start {
                start = end;
            }
        }
        self.start_date = start.format(DATE_FMT).to_string();
        self.end_date = end.format(DATE_FMT).to_string();
        self.dates_touched = true;
        self.show_run_log = false;
    }

    fn handle_passes_key(&mut self, key: KeyEvent) {
        let len = self.passes.len();
        match key.code {
            KeyCode::Down | KeyCode::Char('j') if len > 0 => self.pass_idx = (self.pass_idx + 1).min(len - 1),
            KeyCode::Up | KeyCode::Char('k') => self.pass_idx = self.pass_idx.saturating_sub(1),
            KeyCode::Home | KeyCode::Char('g') => self.pass_idx = 0,
            KeyCode::End | KeyCode::Char('G') => self.pass_idx = len.saturating_sub(1),
            KeyCode::Char('r') => self.start_refresh(),
            KeyCode::Char('a') => {
                if let Some(rec) = self.passes.get(self.pass_idx).cloned()
                    && rec.needs_parent_approval()
                {
                    self.start_approve_single(rec);
                } else {
                    self.start_approve_all_pending();
                }
            }
            KeyCode::Char('A') => self.start_approve_all_pending(),
            KeyCode::Char('c') => {
                if let Some(rec) = self.passes.get(self.pass_idx).cloned()
                    && rec.is_active()
                    && !rec.id.is_empty()
                {
                    self.set_status(Tone::Warn, format!("Cancel the pass for {}?  y cancel · any key keeps it", pass_date_label(&rec)));
                    self.confirm_cancel = Some(rec);
                } else {
                    self.set_status(Tone::Info, "That pass is not active.");
                }
            }
            _ => {}
        }
    }

    fn handle_defaults_key(&mut self, key: KeyEvent) {
        let fields: Vec<DefaultsField> = DefaultsField::all().collect();
        let idx = fields.iter().position(|&f| f == self.defaults_field).unwrap_or(0);
        if self.defaults_field.is_time() && self.handle_time_key(key) {
            return;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.defaults_field = fields[idx.saturating_sub(1)],
            KeyCode::Down | KeyCode::Char('j') => self.defaults_field = fields[(idx + 1).min(fields.len() - 1)],
            KeyCode::Left => self.adjust_default(-1),
            KeyCode::Right => self.adjust_default(1),
            KeyCode::Enter | KeyCode::Char(' ') => self.activate_default(),
            KeyCode::Char('x') => self.start_cron_dry_run(),
            KeyCode::Char('l') => self.toggle_cron_log(),
            KeyCode::Char('t') => self.toggle_cron(),
            _ => {}
        }
    }

    /// Time stepper keys. Returns whether the key was used.
    fn handle_time_key(&mut self, key: KeyEvent) -> bool {
        use config::{set_meridiem, shift_time, step_time};
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let change: Box<dyn Fn(NaiveTime) -> NaiveTime> = match key.code {
            KeyCode::Left => Box::new(move |t| step_time(t, if shift { 15 } else { 30 }, -1)),
            KeyCode::Right => Box::new(move |t| step_time(t, if shift { 15 } else { 30 }, 1)),
            KeyCode::Char('[') => Box::new(|t| step_time(t, 15, -1)),
            KeyCode::Char(']') => Box::new(|t| step_time(t, 15, 1)),
            KeyCode::Char('h' | '+' | '=') => Box::new(|t| shift_time(t, 60)),
            KeyCode::Char('H' | '-' | '_') => Box::new(|t| shift_time(t, -60)),
            KeyCode::Char('a' | 'A') => Box::new(|t| set_meridiem(t, Some(false))),
            KeyCode::Char('p' | 'P') => Box::new(|t| set_meridiem(t, Some(true))),
            KeyCode::Char(' ') | KeyCode::Enter => Box::new(|t| set_meridiem(t, None)),
            _ => return false,
        };
        self.adjust_time(self.defaults_field, change);
        true
    }

    /// Applies `change` to From/To time and saves `config.json` straight away.
    pub fn adjust_time(&mut self, field: DefaultsField, change: impl Fn(NaiveTime) -> NaiveTime) {
        let fallback = Config::default();
        let (current, default) = match field {
            DefaultsField::FromTime => (&self.config.from_time, &fallback.from_time),
            DefaultsField::ToTime => (&self.config.to_time, &fallback.to_time),
            _ => return,
        };
        let t = parse_flexible_time(current)
            .or_else(|_| parse_flexible_time(default))
            .unwrap_or(NaiveTime::MIN);
        let value = config::format_time(change(t));
        if field == DefaultsField::FromTime {
            self.config.from_time = value.clone();
            self.persist_config(&format!("from time · {value}"));
        } else {
            self.config.to_time = value.clone();
            self.persist_config(&format!("to time · {value}"));
        }
    }

    fn activate_default(&mut self) {
        let f = self.defaults_field;
        if f.is_text() {
            let value = match f {
                DefaultsField::RangeDays => self.config.default_range_days.to_string(),
                DefaultsField::Reason => self.config.reason.clone(),
                DefaultsField::MinAttendance => self.config.min_attendance_pct.to_string(),
                _ => String::new(),
            };
            self.editing = Some(Editing {
                target: EditTarget::Setting(f),
                input: Input::new(value),
            });
            return;
        }
        match f {
            DefaultsField::Cron => self.toggle_cron(),
            DefaultsField::DryRun => self.start_cron_dry_run(),
            DefaultsField::CronLog => self.toggle_cron_log(),
            _ => self.adjust_default(1),
        }
    }

    fn toggle_cron_log(&mut self) {
        if self.show_cron_output && self.cron_output_is_dry_run {
            self.cron_output_is_dry_run = false;
        } else {
            self.show_cron_output = !self.show_cron_output;
            self.cron_output_is_dry_run = false;
        }
        if self.show_cron_output && cfg!(not(test)) {
            self.cron_status.log_tail = cron::read_log_tail(20);
        }
    }

    fn adjust_default(&mut self, delta: i64) {
        match self.defaults_field {
            DefaultsField::PassType => {
                if self.pass_types.is_empty() {
                    self.set_status(Tone::Info, "Sign in to choose from your account's pass types.");
                    return;
                }
                let len = self.pass_types.len() as i64;
                let cur = self
                    .pass_types
                    .iter()
                    .position(|t| t.pass_cd.eq_ignore_ascii_case(&self.config.pass_cd))
                    .unwrap_or(0) as i64;
                let t = &self.pass_types[(cur + delta).rem_euclid(len) as usize];
                self.config.pass_cd = t.pass_cd.clone();
                self.config.pass_name = t.display_name().to_string();
                self.persist_config("pass type");
            }
            DefaultsField::RangeDays => {
                self.config.default_range_days = (self.config.default_range_days + delta).clamp(0, MAX_RANGE_DAYS);
                if !self.dates_touched {
                    self.reset_dates();
                }
                self.persist_config("default range");
            }
            DefaultsField::MinAttendance => {
                let next = (i64::from(self.config.min_attendance_pct) + delta).clamp(1, 100) as u8;
                self.config.min_attendance_pct = next;
                self.persist_config(&format!("min attendance · {next}%"));
            }
            DefaultsField::DayFilter => {
                self.config.day_filter = if delta >= 0 {
                    self.config.day_filter.next()
                } else {
                    self.config.day_filter.prev()
                };
                self.persist_config("day filter");
            }
            DefaultsField::Mode => {
                self.config.apply_mode = self.config.apply_mode.toggle();
                self.persist_config("mode");
            }
            DefaultsField::AutoApprove => {
                self.config.auto_approve = !self.config.auto_approve;
                self.persist_config("auto-approve");
            }
            DefaultsField::SkipExisting => {
                self.config.skip_existing = !self.config.skip_existing;
                self.persist_config("skip duplicates");
            }
            DefaultsField::Theme => {
                self.config.theme = if delta >= 0 { self.config.theme.next() } else { self.config.theme.prev() };
                let label = self.config.theme.label();
                self.persist_config(&format!("theme · {label}"));
            }
            DefaultsField::FromTime => self.adjust_time(DefaultsField::FromTime, |t| config::step_time(t, 30, delta)),
            DefaultsField::ToTime => self.adjust_time(DefaultsField::ToTime, |t| config::step_time(t, 30, delta)),
            DefaultsField::Reason => self.activate_default(),
            DefaultsField::Cron | DefaultsField::DryRun | DefaultsField::CronLog => {}
        }
    }

    fn handle_edit_key(&mut self, key: KeyEvent) {
        let Some(edit) = self.editing.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.editing = None;
                self.set_status(Tone::Info, "Edit cancelled.");
            }
            KeyCode::Enter | KeyCode::Tab => self.commit_edit(),
            _ => edit_input(&mut edit.input, key),
        }
    }

    fn commit_edit(&mut self) {
        let Some(edit) = self.editing.clone() else {
            return;
        };
        let value = edit.input.value().trim().to_string();
        let result: Result<(), String> = match edit.target {
            EditTarget::StartDate | EditTarget::EndDate => parse_flexible_date(&value).map(|d| {
                let s = d.format(DATE_FMT).to_string();
                if edit.target == EditTarget::StartDate {
                    self.start_date = s;
                    if parse_flexible_date(&self.end_date).is_ok_and(|end| end < d) {
                        self.end_date = self.start_date.clone();
                    }
                } else {
                    self.end_date = s;
                    if parse_flexible_date(&self.start_date).is_ok_and(|start| start > d) {
                        self.start_date = self.end_date.clone();
                    }
                }
                self.dates_touched = true;
                self.show_run_log = false;
                self.set_status(Tone::Info, "Dates updated.");
            }),
            EditTarget::Setting(DefaultsField::RangeDays) => match value.parse::<i64>() {
                Ok(n) if (0..=MAX_RANGE_DAYS).contains(&n) => {
                    self.config.default_range_days = n;
                    if !self.dates_touched {
                        self.reset_dates();
                    }
                    self.persist_config("default range");
                    Ok(())
                }
                _ => Err(format!("Enter a number of days between 0 and {MAX_RANGE_DAYS}.")),
            },
            EditTarget::Setting(DefaultsField::MinAttendance) => match value.trim_end_matches('%').parse::<u8>() {
                Ok(n) if (1..=100).contains(&n) => {
                    self.config.min_attendance_pct = n;
                    self.persist_config(&format!("min attendance · {n}%"));
                    Ok(())
                }
                _ => Err("Enter a percentage between 1 and 100.".to_string()),
            },
            EditTarget::Setting(DefaultsField::Reason) => {
                if value.is_empty() {
                    Err("Reason cannot be empty.".to_string())
                } else {
                    self.config.reason = value;
                    self.persist_config("reason");
                    Ok(())
                }
            }
            EditTarget::Leave(field) => parse_flexible_date(&value).and_then(|d| self.lv_set_date(field, d)),
            EditTarget::Setting(_) => Ok(()),
        };
        match result {
            Ok(()) => self.editing = None,
            Err(e) => self.set_status(Tone::Error, e),
        }
    }

    // ───────────────────────────── workers ─────────────────────────────

    pub fn start_login(&mut self) {
        if self.busy {
            return;
        }
        let base_url = self.base_url.value().trim().to_string();
        let email = self.email.value().trim().to_string();
        let password = self.password.value().to_string();
        if base_url.is_empty() || email.is_empty() || password.is_empty() {
            self.login_error = Some("Portal URL, email and password are all required.".to_string());
            return;
        }
        self.busy = true;
        self.login_error = None;
        self.set_status(Tone::Info, "Signing in…");
        let tx = self.tx.clone();
        thread::spawn(move || {
            let ev = match login_or_restore(&base_url, &email, &password) {
                Ok((client, ctx, types, book, _)) => WorkerEvent::LoginOk {
                    client,
                    ctx,
                    types,
                    book,
                    email: None,
                },
                Err(err) => WorkerEvent::LoginErr(err),
            };
            let _ = tx.send(ev);
        });
    }

    /// Reconnect from the cached `session.json` without calling `/login/validate`.
    pub fn start_session_restore(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.set_status(Tone::Info, "Restoring saved session…");
        let base_url = self.base_url.value().trim().to_string();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let ev = match api::restore_saved_session(Some(&base_url)) {
                Ok((client, ctx, types, book, email)) => WorkerEvent::LoginOk {
                    client,
                    ctx,
                    types,
                    book,
                    email: Some(email),
                },
                Err(e) => WorkerEvent::LoginErr(format!("Saved session could not be restored — please sign in. ({e})")),
            };
            let _ = tx.send(ev);
        });
    }

    pub fn start_cookie_login(&mut self) {
        if self.busy {
            return;
        }
        if let Err(e) = api::parse_cookie_input(self.cookie.value()) {
            self.login_error = Some(e);
            return;
        }
        self.busy = true;
        self.login_error = None;
        self.set_status(Tone::Info, "Importing session cookie…");
        let cookie = self.cookie.value().to_string();
        let base_url = self.base_url.value().trim().to_string();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let ev = match api::import_session_cookie(&cookie)
                .and_then(|_| api::restore_saved_session(Some(&base_url)))
            {
                Ok((client, ctx, types, book, email)) => WorkerEvent::LoginOk {
                    client,
                    ctx,
                    types,
                    book,
                    email: Some(email),
                },
                Err(e) => WorkerEvent::LoginErr(e),
            };
            let _ = tx.send(ev);
        });
    }

    pub fn start_refresh(&mut self) {
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            return;
        };
        self.busy = true;
        self.set_status(Tone::Info, "Refreshing passes & leaves…");
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerEvent::RecordsLoaded(client.list_leave_book(&ctx.stu_id)));
        });
    }

    pub fn start_batch_apply(&mut self) {
        if self.busy {
            return;
        }
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            self.set_status(Tone::Warn, "Not signed in — press ctrl+l.");
            return;
        };
        if let Err(e) = self.config.validate() {
            self.set_status(Tone::Error, format!("{e} (fix it in Defaults)"));
            return;
        }
        let plan = match self.planned_passes() {
            Ok(p) if !p.is_empty() => p,
            Ok(_) => {
                self.set_status(Tone::Warn, "No dates match this range and day filter.");
                return;
            }
            Err(e) => {
                self.set_status(Tone::Error, e);
                return;
            }
        };
        let (pass_cd, pass_name) = self.effective_pass_type();
        let reason = self.config.reason.trim().to_string();
        let skip_existing = self.config.skip_existing;
        let auto_approve = self.config.auto_approve && ctx.user_type == "parent";
        let total = plan.len();

        self.busy = true;
        self.show_run_log = true;
        self.run_log_scroll = 0;
        self.progress_done = 0;
        self.progress_total = total;
        self.run_log = vec![LogEntry::new(
            LogKind::Info,
            format!("{total} date(s) · {pass_name}{}", if auto_approve { " · auto-approve" } else { "" }),
        )];
        self.set_status(Tone::Info, format!("Running {total} date(s)…"));

        let tx = self.tx.clone();
        thread::spawn(move || {
            run_batch(client, ctx, plan, pass_cd, reason, skip_existing, auto_approve, tx);
        });
    }

    fn start_approve_single(&mut self, rec: GatepassRecord) {
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            return;
        };
        if ctx.user_type != "parent" {
            self.set_status(Tone::Warn, "Approving needs a parent login.");
            return;
        }
        self.busy = true;
        let label = pass_date_label(&rec);
        self.set_status(Tone::Info, format!("Approving {label}…"));
        let tx = self.tx.clone();
        thread::spawn(move || {
            let entry = match client.approve_gatepass(&ctx, &rec.id) {
                Ok(_) => LogEntry::new(LogKind::Success, format!("Approved {label}.")),
                Err(e) => LogEntry::new(LogKind::Error, format!("Approve failed for {label}: {e}")),
            };
            let refreshed = client.list_leave_book(&ctx.stu_id).ok();
            let _ = tx.send(WorkerEvent::ActionDone { entry, refreshed });
        });
    }

    fn start_approve_all_pending(&mut self) {
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            return;
        };
        if ctx.user_type != "parent" {
            self.set_status(Tone::Warn, "Approving needs a parent login.");
            return;
        }
        let pending: Vec<GatepassRecord> =
            self.passes.iter().filter(|r| r.needs_parent_approval()).cloned().collect();
        if pending.is_empty() {
            self.set_status(Tone::Info, "Nothing is waiting for approval.");
            return;
        }
        let count = pending.len();
        self.busy = true;
        self.set_status(Tone::Info, format!("Approving {count} pending pass(es)…"));
        let tx = self.tx.clone();
        thread::spawn(move || {
            let (mut ok, mut failed) = (0usize, 0usize);
            for (i, rec) in pending.iter().enumerate() {
                if i > 0 {
                    thread::sleep(std::time::Duration::from_millis(350));
                }
                match client.approve_gatepass(&ctx, &rec.id) {
                    Ok(_) => ok += 1,
                    Err(_) => failed += 1,
                }
            }
            let entry = if failed == 0 {
                LogEntry::new(LogKind::Success, format!("Approved {ok} pending pass(es)."))
            } else {
                LogEntry::new(LogKind::Error, format!("Approved {ok}, {failed} failed."))
            };
            let refreshed = client.list_leave_book(&ctx.stu_id).ok();
            let _ = tx.send(WorkerEvent::ActionDone { entry, refreshed });
        });
    }

    fn start_cancel(&mut self, gatepass_id: String) {
        let (Some(client), Some(ctx)) = (self.client.clone(), self.ctx.clone()) else {
            return;
        };
        self.busy = true;
        self.set_status(Tone::Info, "Cancelling…");
        let tx = self.tx.clone();
        thread::spawn(move || {
            let entry = match client.cancel_gatepass(&gatepass_id) {
                Ok(()) => LogEntry::new(LogKind::Success, "Pass cancelled."),
                Err(e) => LogEntry::new(LogKind::Error, format!("Cancel failed: {e}")),
            };
            let refreshed = client.list_leave_book(&ctx.stu_id).ok();
            let _ = tx.send(WorkerEvent::ActionDone { entry, refreshed });
        });
    }

    pub fn toggle_cron(&mut self) {
        if self.busy {
            return;
        }
        let enabling = !self.cron_status.enabled;
        let have_password = self.has_password_creds();
        if enabling && !have_password && !self.cron_status.has_saved_creds {
            self.set_status(
                Tone::Warn,
                "Weekly run needs saved credentials — sign in with email & password (Remember on) first.",
            );
            return;
        }
        let cfg = self.config.clone();
        let email = self.email.value().to_string();
        let password = self.password.value().to_string();
        let tx = self.tx.clone();
        self.busy = true;
        self.set_status(
            Tone::Info,
            if enabling { "Enabling weekly auto-run…" } else { "Disabling weekly auto-run…" },
        );
        thread::spawn(move || {
            let res = if enabling {
                let creds = (!email.trim().is_empty() && !password.is_empty()).then_some((email.as_str(), password.as_str()));
                cron::enable_cron(&cfg, creds)
                    .map(|st| (st, LogEntry::new(LogKind::Success, "Weekly auto-run ON · every Thu 2:00 PM IST.")))
            } else {
                cron::disable_cron().map(|st| (st, LogEntry::new(LogKind::Skipped, "Weekly auto-run OFF.")))
            };
            let ev = match res {
                Ok((status, entry)) => WorkerEvent::CronUpdated { status, entry },
                Err(e) => WorkerEvent::CronUpdated {
                    status: cron::get_status(),
                    entry: LogEntry::new(LogKind::Error, format!("Cron update failed: {e}")),
                },
            };
            let _ = tx.send(ev);
        });
    }

    fn start_cron_dry_run(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.set_status(Tone::Info, "Dry-running next weekly batch…");
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(WorkerEvent::CronDryRunDone(cron::run_weekly_batch(true)));
        });
    }
}

// ───────────────────────────── command palette ─────────────────────────────

impl App {
    /// `ctrl+p`: opens the palette (closing help / an inline edit), or closes it.
    fn toggle_palette(&mut self) {
        if self.palette.take().is_some() {
            return;
        }
        if self.confirm_cancel.is_some() || self.confirm_leave_cancel.is_some() || self.od.is_some() {
            self.toast(Tone::Info, "Close this dialog first (esc).");
            return;
        }
        self.show_help = false;
        self.editing = None;
        self.palette = Some(CommandPalette::default());
    }

    /// Every command the palette offers right now.
    pub fn palette_catalog(&self) -> Vec<palette::Command> {
        palette::catalog(self)
    }

    /// The palette's results for its current query, best first.
    pub fn palette_items(&self) -> Vec<PaletteItem> {
        let query = self.palette.as_ref().map(|p| p.input.value().to_string()).unwrap_or_default();
        palette::filter(self.palette_catalog(), &query)
    }

    fn clamp_palette(&mut self) {
        let len = self.palette_items().len();
        let cap = self.palette_capacity.get();
        if let Some(p) = self.palette.as_mut() {
            p.clamp(len, cap);
        }
    }

    /// Moves the highlight by `delta` rows; `wrap` cycles past either end.
    fn palette_move(&mut self, delta: isize, wrap: bool) {
        let len = self.palette_items().len();
        if let Some(p) = self.palette.as_mut()
            && len > 0
        {
            let next = p.selected as isize + delta;
            p.selected = if wrap {
                next.rem_euclid(len as isize) as usize
            } else {
                next.clamp(0, len as isize - 1) as usize
            };
        }
        self.clamp_palette();
    }

    fn handle_palette_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.palette_capacity.get().clamp(1, 100) as isize;
        match key.code {
            KeyCode::Esc => self.palette = None,
            KeyCode::Enter => {
                let selected = self.palette.as_ref().map_or(0, |p| p.selected);
                self.palette_run(selected);
            }
            KeyCode::Up | KeyCode::BackTab => self.palette_move(-1, true),
            KeyCode::Down | KeyCode::Tab => self.palette_move(1, true),
            KeyCode::Char('n') if ctrl => self.palette_move(1, true),
            KeyCode::PageUp => self.palette_move(-page, false),
            KeyCode::PageDown => self.palette_move(page, false),
            _ => {
                if let Some(p) = self.palette.as_mut() {
                    let before = p.input.value().to_string();
                    edit_input(&mut p.input, key);
                    if p.input.value() != before {
                        p.selected = 0;
                        p.scroll = 0;
                    }
                }
                self.clamp_palette();
            }
        }
    }

    /// Closes the palette and runs result `index` (nothing if there is no such row).
    fn palette_run(&mut self, index: usize) {
        let item = self.palette_items().into_iter().nth(index);
        self.palette = None;
        if let Some(item) = item {
            self.run_command(item.cmd.id);
        }
    }

    /// Runs a palette command.
    pub fn run_command(&mut self, id: CommandId) {
        match id {
            CommandId::GoTo(v) => self.switch_view(v),
            CommandId::RunBatch => {
                self.switch_view(View::Run);
                self.run_field = RunField::Run;
                self.start_batch_apply();
            }
            CommandId::ApproveAll => {
                self.switch_view(View::Passes);
                if self.client.is_none() {
                    self.toast(Tone::Warn, "Sign in first (ctrl+l).");
                } else if self.busy {
                    self.toast(Tone::Info, "Busy — try again in a moment.");
                } else {
                    self.start_approve_all_pending();
                }
            }
            CommandId::ResetDates => {
                self.switch_view(View::Run);
                self.reset_dates();
                self.show_run_log = false;
                self.plan_scroll = 0;
                self.toast(Tone::Success, "Dates reset to your defaults");
                self.set_status(Tone::Info, "Dates reset to your defaults.");
            }
            CommandId::ApplyLeave(kind) => {
                self.switch_view(View::Leave);
                match kind.index_in(&self.leave_choices()) {
                    Some(i) => {
                        self.lv.type_idx = Some(i);
                        self.lv.error = None;
                        self.lv.field = LeaveField::Reason;
                        let label = self.lv_leave().label().to_string();
                        self.set_status(Tone::Info, format!("{label} · type a reason, then ctrl+s applies"));
                    }
                    None => {
                        self.lv.field = LeaveField::Type;
                        self.toast(Tone::Warn, format!("No {} type on this account.", kind.label()));
                    }
                }
            }
            CommandId::ToggleTimetableMode => {
                self.switch_view(View::Timetable);
                self.tt_set_mode(match self.tt_mode {
                    TtMode::Day => TtMode::Week,
                    TtMode::Week => TtMode::Day,
                });
            }
            CommandId::TimetableToday => {
                self.switch_view(View::Timetable);
                self.tt_jump_today();
            }
            CommandId::ToggleCron => {
                self.switch_view(View::Defaults);
                self.defaults_field = DefaultsField::Cron;
                self.toggle_cron();
            }
            CommandId::CronDryRun => {
                self.switch_view(View::Defaults);
                self.defaults_field = DefaultsField::DryRun;
                self.start_cron_dry_run();
            }
            CommandId::SetTheme(t) => {
                self.config.theme = t;
                self.persist_config(&format!("theme · {}", t.label()));
            }
            CommandId::OpenSubject(i) => {
                self.switch_view(View::Attendance);
                let len = self.att.as_ref().map_or(0, |a| a.subjects.len());
                if i < len {
                    self.att_idx = i;
                    self.att_log = None;
                    self.open_attendance_log();
                }
            }
            CommandId::Refresh => self.refresh_all(),
            CommandId::ClearCache => self.clear_local_cache(),
            CommandId::Update => {
                if let Some(v) = self.update_available.clone() {
                    self.update_on_exit = Some(v);
                    self.should_quit = true;
                }
            }
            CommandId::SignIn => {
                if self.busy {
                    self.toast(Tone::Info, "Busy — try again in a moment.");
                    return;
                }
                self.screen = Screen::Login;
                self.login_error = None;
                self.login_field = if self.cookie_mode { LoginField::Cookie } else { LoginField::Email };
            }
            CommandId::ToggleHelp => self.show_help = !self.show_help,
            CommandId::Quit => self.should_quit = true,
        }
    }
}

// ───────────────────────────── mouse ─────────────────────────────

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

impl App {
    /// Left clicks and the scroll wheel; everything else (moves, drags, other buttons) is ignored.
    pub fn handle_mouse(&mut self, ev: MouseEvent) {
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => self.handle_click(ev.column, ev.row),
            MouseEventKind::ScrollUp => self.handle_scroll(ev.column, ev.row, -1),
            MouseEventKind::ScrollDown => self.handle_scroll(ev.column, ev.row, 1),
            _ => {}
        }
    }

    fn handle_click(&mut self, x: u16, y: u16) {
        let target = self.hits.borrow().hit(x, y);
        // Modals first, top to bottom.
        if self.palette.is_some() {
            match target {
                Some(Target::PaletteRow(i)) => self.palette_run(i),
                Some(Target::Backdrop) | None => self.palette = None,
                _ => {}
            }
            return;
        }
        if self.show_help {
            if target != Some(Target::ModalBody) {
                self.show_help = false;
            }
            return;
        }
        if self.screen == Screen::Login {
            return self.click_login(target);
        }
        if let Some(rec) = self.confirm_leave_cancel.clone() {
            match target {
                Some(Target::ConfirmYes) => {
                    self.confirm_leave_cancel = None;
                    self.start_leave_cancel(rec);
                }
                Some(Target::ModalBody) => {}
                _ => {
                    self.confirm_leave_cancel = None;
                    self.set_status(Tone::Info, "Kept the leave.");
                }
            }
            return;
        }
        if let Some(rec) = self.confirm_cancel.clone() {
            match target {
                Some(Target::ConfirmYes) => {
                    self.confirm_cancel = None;
                    self.start_cancel(rec.id);
                }
                Some(Target::ModalBody) => {}
                _ => {
                    self.confirm_cancel = None;
                    self.set_status(Tone::Info, "Kept the pass.");
                }
            }
            return;
        }
        if self.od.is_some() {
            return self.click_od(target);
        }
        let Some(target) = target else {
            return;
        };
        // Clicking anywhere but the open inline editor cancels it.
        if self.editing.is_some() {
            if target == Target::EditInput {
                return;
            }
            self.editing = None;
        }
        self.click_main(target);
    }

    fn click_login(&mut self, target: Option<Target>) {
        if self.busy {
            return;
        }
        match target {
            Some(Target::LoginField(f)) => {
                if !LoginField::fields(self.cookie_mode).contains(&f) {
                    return;
                }
                self.login_field = f;
                match f {
                    LoginField::Remember => self.remember_creds = !self.remember_creds,
                    LoginField::Submit => self.submit_login(),
                    _ => {}
                }
            }
            Some(Target::LoginCookieToggle) => {
                self.cookie_mode = !self.cookie_mode;
                self.login_error = None;
                self.login_field = if self.cookie_mode { LoginField::Cookie } else { LoginField::Email };
            }
            _ => {}
        }
    }

    fn close_od(&mut self) {
        let submitting = self.od.as_ref().is_some_and(|f| f.submitting);
        self.od = None;
        if submitting {
            self.set_status(Tone::Info, "Still applying in the background — you'll get a toast.");
        } else {
            self.set_status(Tone::Info, "Closed without applying.");
        }
    }

    fn click_od(&mut self, target: Option<Target>) {
        let submitting = self.od.as_ref().is_some_and(|f| f.submitting);
        match target {
            Some(Target::Backdrop | Target::OdClose) | None => self.close_od(),
            _ if submitting => {}
            Some(Target::OdLeaveStep(d)) => self.cycle_leave(d),
            Some(Target::OdPeriod(i)) => {
                if let Some(form) = self.od.as_mut() {
                    form.focus = OdFocus::Periods;
                    form.cursor = i;
                    match form.selected.binary_search(&i) {
                        Ok(pos) => {
                            form.selected.remove(pos);
                        }
                        Err(pos) => form.selected.insert(pos, i),
                    }
                    form.error = None;
                }
            }
            Some(Target::OdReason) => {
                if let Some(form) = self.od.as_mut() {
                    form.focus = OdFocus::Reason;
                }
            }
            Some(Target::OdApply) => self.submit_od(),
            _ => {}
        }
    }

    fn click_main(&mut self, target: Target) {
        let busy = self.busy;
        match target {
            Target::Tab(v) => self.switch_view(v),
            Target::CronPill => {
                self.switch_view(View::Defaults);
                self.defaults_field = DefaultsField::Cron;
            }
            Target::CachePill if self.client.is_none() && self.cache_state.is_offline() => self.retry_refresh(),
            Target::UpdatePill => {
                self.toggle_palette();
                if let Some(p) = self.palette.as_mut() {
                    p.input = Input::new("update camu".to_string());
                }
            }
            // 1 Run
            Target::RunField(f) => self.run_field = f,
            Target::RunStep(f, d) if !busy => {
                self.run_field = f;
                self.step_date(d);
            }
            Target::RunButton => {
                self.run_field = RunField::Run;
                self.start_batch_apply();
            }
            Target::RunEditDefaults => self.switch_view(View::Defaults),
            Target::RunBackToPlan if !busy => self.show_run_log = false,
            // 2 Passes
            Target::PassRow(i) => self.pass_idx = i.min(self.passes.len().saturating_sub(1)),
            // 3 Leave
            Target::LeaveRow(f) => self.lv.field = f,
            Target::LeaveStep(f, d) => {
                self.lv.field = f;
                match f {
                    LeaveField::Type => self.lv_cycle_type(d as isize),
                    LeaveField::Scope => self.lv_cycle_scope(d as isize),
                    LeaveField::Session => self.lv.session = self.lv.session.toggle(),
                    f if f.is_date() => self.lv_step_date(f, d),
                    _ => {}
                }
            }
            Target::LeavePeriod(i) => {
                self.lv.field = LeaveField::Periods;
                self.lv.cursor = i;
                self.lv_toggle_period();
            }
            Target::LeaveSubmit => {
                self.lv.field = LeaveField::Submit;
                self.submit_leave_form();
            }
            Target::LeaveRecent(i) if !self.leaves.is_empty() => {
                self.lv.field = LeaveField::Recent;
                self.lv.recent_idx = i.min(self.leaves.len() - 1);
            }
            // 4 Timetable
            Target::TtStep(d) => self.tt_step(if self.tt_mode == TtMode::Week { d * 7 } else { d }),
            Target::TtMode(m) if m != self.tt_mode => self.tt_set_mode(m),
            Target::TtMode(_) | Target::TtToggle => self.tt_set_mode(match self.tt_mode {
                TtMode::Day => TtMode::Week,
                TtMode::Week => TtMode::Day,
            }),
            Target::WeekDay(d) if d == self.tt_date => self.tt_set_mode(TtMode::Day),
            Target::WeekDay(d) => self.tt_step((d - self.tt_date).num_days()),
            Target::TtOpenDay => self.tt_set_mode(TtMode::Day),
            // 5 Attendance
            Target::Subject(i) if i == self.att_idx => self.open_attendance_log(),
            Target::Subject(i) => self.att_idx = i,
            Target::LogBack => self.att_log = None,
            Target::LogFilter(f) => {
                if let Some(log) = self.att_log.as_mut() {
                    log.filter = f;
                    log.scroll = 0;
                    log.selected = 0;
                }
            }
            Target::LogRow(i) => {
                if self.att_log.as_ref().is_some_and(|l| l.selected == i) {
                    self.open_od();
                } else if let Some(log) = self.att_log.as_mut() {
                    log.selected = i;
                    self.clamp_log_selection();
                }
            }
            // 6 Defaults
            Target::DefaultsRow(f) if f != self.defaults_field || busy => self.defaults_field = f,
            Target::DefaultsRow(f) if !f.is_time() => self.activate_default(),
            Target::DefaultsStep(f, d) => {
                self.defaults_field = f;
                if !busy {
                    self.adjust_default(d);
                }
            }
            Target::DefaultsToggle(f) => {
                self.defaults_field = f;
                match f {
                    DefaultsField::Cron => self.toggle_cron(),
                    _ if !busy => self.adjust_default(1),
                    _ => {}
                }
            }
            Target::DefaultsMeridiem(f) if !busy => {
                self.defaults_field = f;
                self.adjust_time(f, |t| config::set_meridiem(t, None));
            }
            _ => {}
        }
    }

    /// The pane the wheel scrolls when the pointer isn't over a specific one.
    fn default_scroll_zone(&self) -> ScrollZone {
        match self.view {
            View::Run if self.show_run_log && !self.run_log.is_empty() => ScrollZone::RunLog,
            View::Run => ScrollZone::RunPlan,
            View::Passes => ScrollZone::Passes,
            View::Leave if self.lv.field == LeaveField::Recent => ScrollZone::LeaveRecent,
            View::Leave if self.lv.field == LeaveField::Periods => ScrollZone::LeavePeriods,
            View::Leave => ScrollZone::LeaveForm,
            View::Timetable => ScrollZone::Timetable,
            View::Attendance if self.att_log.is_some() => ScrollZone::AttendanceLog,
            View::Attendance => ScrollZone::Subjects,
            View::Defaults => ScrollZone::Defaults,
        }
    }

    fn handle_scroll(&mut self, x: u16, y: u16, delta: i64) {
        let zone = self.hits.borrow().scroll_zone(x, y);
        if self.palette.is_some() {
            return self.palette_move(delta as isize, false);
        }
        if self.show_help
            || self.screen == Screen::Login
            || self.confirm_cancel.is_some()
            || self.confirm_leave_cancel.is_some()
            || self.editing.is_some()
        {
            return;
        }
        let up = delta < 0;
        let arrow = key(if up { KeyCode::Up } else { KeyCode::Down });
        if let Some(form) = self.od.as_mut() {
            if !form.submitting {
                let n = self.od_periods_cache.get(&form.date).map_or(0, Vec::len);
                if n > 0 {
                    form.focus = OdFocus::Periods;
                    form.cursor = (form.cursor as i64 + delta).clamp(0, n as i64 - 1) as usize;
                }
            }
            return;
        }
        match zone.unwrap_or_else(|| self.default_scroll_zone()) {
            ScrollZone::RunPlan => {
                let len = self.planned_passes().map_or(0, |p| p.len());
                let max = len.saturating_sub(self.plan_capacity.get().max(1));
                self.plan_scroll = (self.plan_scroll as i64 + delta).clamp(0, max as i64) as usize;
            }
            ScrollZone::RunLog => {
                let max = self.run_log.len().saturating_sub(self.run_log_capacity.get().max(1));
                self.run_log_scroll = (self.run_log_scroll as i64 - delta).clamp(0, max as i64) as usize;
            }
            ScrollZone::Passes => self.handle_passes_key(arrow),
            ScrollZone::LeaveForm => self.lv_move_field(delta as isize),
            ScrollZone::LeavePeriods => {
                let n = self.lv_periods().len();
                if n > 0 {
                    self.lv.field = LeaveField::Periods;
                    self.lv.cursor = (self.lv.cursor as i64 + delta).clamp(0, n as i64 - 1) as usize;
                }
            }
            ScrollZone::LeaveRecent => {
                if !self.leaves.is_empty() {
                    let last = self.leaves.len() as i64 - 1;
                    if self.lv.field == LeaveField::Recent {
                        self.lv.recent_idx = (self.lv.recent_idx as i64 + delta).clamp(0, last) as usize;
                    } else {
                        self.lv.field = LeaveField::Recent;
                    }
                }
            }
            ScrollZone::Timetable => self.handle_timetable_key(arrow),
            ScrollZone::Subjects => {
                if self.att_log.is_none() {
                    self.handle_attendance_key(arrow);
                }
            }
            ScrollZone::AttendanceLog => {
                if self.att_log.is_some() {
                    self.handle_attendance_log_key(arrow);
                }
            }
            ScrollZone::Defaults => self.handle_defaults_key(arrow),
            ScrollZone::Palette | ScrollZone::OdPeriods => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_batch(
    client: CamuClient,
    ctx: SessionContext,
    plan: Vec<PlannedPass>,
    pass_cd: String,
    reason: String,
    skip_existing: bool,
    auto_approve: bool,
    tx: Sender<WorkerEvent>,
) {
    let total = plan.len();
    let (mut created, mut approved, mut skipped, mut failed) = (0usize, 0usize, 0usize, 0usize);
    let log = |done: usize, kind: LogKind, text: String| {
        let _ = tx.send(WorkerEvent::BatchLog {
            done,
            total,
            entry: LogEntry::new(kind, text),
        });
    };

    let needs_existing_ids = auto_approve
        && plan
            .iter()
            .any(|item| matches!(item.action(auto_approve, skip_existing), PlanAction::Create | PlanAction::Duplicate));
    let mut existing_ids: HashSet<String> = if needs_existing_ids {
        client
            .list_gatepasses(&ctx.stu_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|r| !r.id.is_empty())
            .map(|r| r.id)
            .collect()
    } else {
        HashSet::new()
    };

    let mut did_request = false;
    for (idx, item) in plan.iter().enumerate() {
        let done = idx + 1;
        let day = item.date.format("%a %d %b").to_string();

        match item.action(auto_approve, skip_existing) {
            PlanAction::Approve => {
                if did_request {
                    thread::sleep(std::time::Duration::from_millis(350));
                }
                did_request = true;
                let id = item.pending_approval_id.clone().unwrap_or_default();
                match client.approve_gatepass(&ctx, &id) {
                    Ok(_) => {
                        approved += 1;
                        log(done, LogKind::Success, format!("{day} · approved pending pass"));
                    }
                    Err(e) => {
                        failed += 1;
                        log(done, LogKind::Error, format!("{day} · approve failed: {e}"));
                    }
                }
                continue;
            }
            PlanAction::Done => {
                skipped += 1;
                log(done, LogKind::Skipped, format!("{day} · already has a pass"));
                continue;
            }
            PlanAction::Create | PlanAction::Duplicate => {}
        }

        if did_request {
            thread::sleep(std::time::Duration::from_millis(350));
        }
        did_request = true;
        let payload = build_payload(&ctx, &pass_cd, item.frdt_iso.clone(), item.todt_iso.clone(), &reason);
        let crt_data = match client.create_gatepass(&payload) {
            Ok(d) => d,
            Err(e) => {
                failed += 1;
                log(done, LogKind::Error, format!("{day} · {e}"));
                continue;
            }
        };
        created += 1;
        if !auto_approve {
            log(done, LogKind::Success, format!("{day} · created (pending approval)"));
            continue;
        }
        match client.resolve_created_gatepass_id(
            &ctx.stu_id,
            &crt_data,
            &mut existing_ids,
            &item.frdt_iso,
            &item.todt_iso,
            &reason,
        ) {
            Ok(Some(id)) => match client.approve_gatepass(&ctx, &id) {
                Ok(_) => {
                    approved += 1;
                    log(done, LogKind::Success, format!("{day} · created & approved"));
                }
                Err(e) => {
                    failed += 1;
                    log(done, LogKind::Error, format!("{day} · created, approve failed: {e}"));
                }
            },
            Ok(None) => {
                failed += 1;
                log(done, LogKind::Error, format!("{day} · created, but couldn't find it to approve"));
            }
            Err(e) => {
                failed += 1;
                log(done, LogKind::Error, format!("{day} · created, list failed: {e}"));
            }
        }
    }

    let refreshed = client.list_leave_book(&ctx.stu_id).ok();
    let _ = tx.send(WorkerEvent::BatchDone {
        created,
        approved,
        skipped,
        failed,
        refreshed,
    });
}

/// "Sat 19 Dec" from a record's `frdt`, falling back to the raw prefix.
pub fn pass_date_label(rec: &GatepassRecord) -> String {
    rec.start_date_prefix()
        .and_then(|d| NaiveDate::parse_from_str(d, DATE_FMT).ok())
        .map(|d| d.format("%a %d %b").to_string())
        .unwrap_or_else(|| rec.frdt.chars().take(10).collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::DayFilter;
    use crossterm::event::KeyEventKind;
    use serde_json::json;

    pub fn thu() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 17).unwrap()
    }

    pub fn offline_status() -> CronStatus {
        CronStatus {
            enabled: false,
            crontab_line: None,
            config: Config::default(),
            has_saved_creds: false,
            log_tail: Vec::new(),
        }
    }

    pub fn test_app_with(config: Config) -> (App, PathBuf) {
        let dir = crate::config::tests::temp_dir("app");
        let app = App::from_init(
            AppInit {
                cron_status: offline_status(),
                base_url: config.base_url.clone(),
                config,
                config_dir: Some(dir.clone()),
                email: String::new(),
                password: String::new(),
                force_login: true,
                has_cached_session: false,
                today: thu(),
                cached: None,
            },
            false,
        );
        (app, dir)
    }

    pub fn test_app() -> (App, PathBuf) {
        test_app_with(Config::default())
    }

    pub fn record(id: &str, frdt: &str, status: &str, prnt_ap: &str) -> GatepassRecord {
        serde_json::from_value(json!({
            "_id": id,
            "isGatepass": true,
            "frdt": frdt,
            "todt": frdt.replace("T01:00", "T23:00"),
            "rson": "outing",
            "status": status,
            "prntAp": prnt_ap,
            "passTyNme": "Week End Gate Pass",
            "isPrtA": true,
            "isWdnA": false
        }))
        .unwrap()
    }

    pub fn signed_in(app: &mut App) {
        app.ctx = Some(student_ctx());
        app.screen = Screen::Main;
        app.now_override = thu().and_hms_opt(9, 20, 0);
    }

    pub fn student_ctx() -> SessionContext {
        SessionContext {
            stu_id: "S1".into(),
            in_id: "I1".into(),
            user_id: "P1".into(),
            student_name: "Jane Doe".into(),
            user_type: "parent".into(),
            tz_offset: 330,
            hstle_req: "true".into(),
            pr_id: "PR1".into(),
            cr_id: "CR1".into(),
            ac_yr: "2026".into(),
            dept_id: "D1".into(),
            sem_id: "SEM5".into(),
            sec_id: "SECA".into(),
            cm_prog_id: "CMP1".into(),
            ..SessionContext::default()
        }
    }

    /// When `cache::tests::sample_snapshot` was saved.
    pub const CACHED_AT: i64 = 1_766_000_000;

    /// An app opened from a saved session + `cache.json`, 8 minutes after the snapshot.
    pub fn cached_app() -> (App, PathBuf) {
        let dir = crate::config::tests::temp_dir("cached-app");
        let config = Config::default();
        let mut app = App::from_init(
            AppInit {
                cron_status: offline_status(),
                base_url: config.base_url.clone(),
                config,
                config_dir: Some(dir.clone()),
                email: String::new(),
                password: String::new(),
                force_login: false,
                has_cached_session: true,
                today: thu(),
                cached: Some(CachedStart {
                    ctx: student_ctx(),
                    email: "parent@example.com".into(),
                    snapshot: crate::cache::tests::sample_snapshot(),
                }),
            },
            false,
        );
        app.epoch_override = Some(CACHED_AT + 8 * 60);
        app.now_override = thu().and_hms_opt(9, 20, 0);
        (app, dir)
    }

    fn live_book(n: usize) -> LeaveBook {
        LeaveBook {
            passes: (0..n).map(|i| record(&format!("live{i}"), "2026-12-20T01:00:00Z", "APPRVD", "APPRVD")).collect(),
            leaves: vec![leave_rec("L9", "2026-12-12", "Approved", false)],
        }
    }

    fn local_client() -> CamuClient {
        CamuClient::new("http://127.0.0.1:9").unwrap()
    }

    #[test]
    fn instant_startup_from_cache_enters_main() {
        let started = Instant::now();
        let (app, _) = cached_app();
        assert!(started.elapsed().as_millis() < 50, "cached start took {:?}", started.elapsed());
        assert_eq!(app.screen, Screen::Main, "no sign-in screen, no waiting");
        assert!(app.client.is_none(), "nothing live yet");
        assert_eq!(app.ctx.as_ref().unwrap().student_name, "Jane Doe");
        assert_eq!(app.email.value(), "parent@example.com");
        assert_eq!(app.cache_state, CacheState::Cached { updated_at: CACHED_AT, refreshing: true });
        assert_eq!(app.cache_age().as_deref(), Some("8m ago"));
        assert_eq!((app.passes.len(), app.pending_count(), app.leaves.len()), (1, 1, 1));
        assert_eq!(app.pass_types.len(), 1);
        assert_eq!(app.leave_types.as_ref().unwrap()[0].code, "OD");
        assert_eq!(app.att.as_ref().unwrap().subjects[0].label(), "Operating Systems");
        assert_eq!(app.att_log_cache["SUB1"].len(), 1);
        assert!(matches!(app.timetable_state(), Fetch::Ready(day) if day.periods.len() == 1));
        assert!(app.wk_cache.contains_key(&d(14)));
        assert_eq!(app.status.text, "Showing cached data · refreshing in the background…");
        // Everything shown from the cache is refetched once live.
        assert!(app.tt_stale.contains(&thu()) && app.wk_stale.contains(&d(14)) && app.att_log_stale.contains("SUB1"));

        // A day the cache doesn't have is "loading" while the refresh runs.
        let mut app = app;
        press(&mut app, KeyCode::Char('4'));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.timetable_state(), Fetch::Loading);

        // --login skips the cache entirely.
        let dir = crate::config::tests::temp_dir("cached-forced");
        let forced = App::from_init(
            AppInit {
                cron_status: offline_status(),
                base_url: Config::default().base_url,
                config: Config::default(),
                config_dir: Some(dir),
                email: String::new(),
                password: String::new(),
                force_login: true,
                has_cached_session: true,
                today: thu(),
                cached: Some(CachedStart {
                    ctx: student_ctx(),
                    email: "parent@example.com".into(),
                    snapshot: crate::cache::tests::sample_snapshot(),
                }),
            },
            false,
        );
        assert_eq!((forced.screen, forced.cache_state.clone()), (Screen::Login, CacheState::Fresh));
        assert!(forced.passes.is_empty());
    }

    #[test]
    fn silent_refresh_updates_data_and_clears_the_cached_tag() {
        let (mut app, dir) = cached_app();
        app.handle_worker_event(WorkerEvent::Reconnected {
            client: local_client(),
            ctx: student_ctx(),
            types: Vec::new(),
            book: live_book(2),
            email: Some("parent@example.com".into()),
        });
        assert_eq!(app.screen, Screen::Main);
        assert_eq!(app.cache_state, CacheState::Fresh);
        assert_eq!(app.cache_age(), None, "the tag disappears");
        assert!(app.client.is_some());
        assert_eq!(app.passes.len(), 2);
        assert_eq!(app.leaves[0].id, "L9");
        assert!(app.status.text.starts_with("Up to date"), "{}", app.status.text);
        // Cached academics stay on screen while their live copies load (no flash of "Loading…").
        assert!(app.tt_cache.contains_key(&thu()) && app.att.is_some() && app.leave_types.is_some());
        assert!(app.att_loading && app.leave_types_loading, "attendance & leave types refetch in the background");
        // …and the fresh passes are written back to cache.json on the next tick.
        assert!(app.cache_dirty);
        app.persist_cache();
        let snap = crate::cache::load_from(&dir, "https://student.camu.in", "S1").unwrap();
        assert_eq!(snap.passes.len(), 2);
        assert_eq!(snap.updated_at, CACHED_AT + 8 * 60);
        assert!(snap.day_timetables.contains_key("2026-12-17"), "cached days survive the rewrite");

        // A different student behind the saved session starts clean, like a fresh sign-in.
        let (mut app, _) = cached_app();
        app.handle_worker_event(WorkerEvent::Reconnected {
            client: local_client(),
            ctx: SessionContext { stu_id: "S2".into(), student_name: "Sam Roe".into(), ..student_ctx() },
            types: Vec::new(),
            book: live_book(1),
            email: None,
        });
        assert_eq!(app.cache_state, CacheState::Fresh);
        assert!(app.tt_cache.is_empty() && app.att.is_none() && app.att_log_cache.is_empty(), "no data leaks across accounts");
        assert_eq!(app.ctx.as_ref().unwrap().stu_id, "S2");

        // A sign-in made meanwhile (ctrl+l) wins over a late silent-refresh result.
        let (mut app, _) = cached_app();
        app.handle_worker_event(WorkerEvent::LoginOk {
            client: local_client(),
            ctx: SessionContext { stu_id: "S3".into(), ..student_ctx() },
            types: Vec::new(),
            book: live_book(1),
            email: None,
        });
        app.handle_worker_event(WorkerEvent::Reconnected {
            client: local_client(),
            ctx: student_ctx(),
            types: Vec::new(),
            book: live_book(4),
            email: None,
        });
        app.handle_worker_event(WorkerEvent::ReconnectFailed("Invalid email or password.".into()));
        assert_eq!((app.ctx.as_ref().unwrap().stu_id.as_str(), app.passes.len()), ("S3", 1));
        assert_eq!((app.screen, app.cache_state.clone()), (Screen::Main, CacheState::Fresh));
    }

    #[test]
    fn failed_refresh_keeps_cached_data_offline_instead_of_kicking_to_login() {
        let (mut app, _) = cached_app();
        app.handle_worker_event(WorkerEvent::ReconnectFailed(
            "Rate limited (HTTP 429 on /api/Leave/getAllleave/): Too many requests.".into(),
        ));
        assert_eq!(app.screen, Screen::Main);
        assert!(matches!(&app.cache_state, CacheState::Offline { updated_at: CACHED_AT, reason } if reason.contains("429")));
        assert_eq!(app.passes.len(), 1, "cached data stays visible");
        assert_eq!(app.status.tone, Tone::Warn);
        assert!(app.status.text.starts_with("Offline — showing cached data"), "{}", app.status.text);
        // Something never cached says so instead of spinning forever.
        press(&mut app, KeyCode::Char('4'));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.timetable_state(), Fetch::Failed(OFFLINE_NOT_CACHED));
        // `r` retries from any view…
        press(&mut app, KeyCode::Char('r'));
        assert_eq!(app.cache_state, CacheState::Cached { updated_at: CACHED_AT, refreshing: true });
        assert_eq!(app.status.text, "Reconnecting to MyCamu…");
        // …and so does ctrl+r.
        app.handle_worker_event(WorkerEvent::ReconnectFailed(
            "POST /api/gatepass/fetch-gatepasses-types failed: error sending request for url (https://x)".into(),
        ));
        assert!(app.cache_state.is_offline());
        press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(app.cache_state.is_refreshing());
        // A genuinely rejected session does go back to sign-in.
        app.handle_worker_event(WorkerEvent::ReconnectFailed(
            "Session cookie was rejected: HTTP 401 on POST /api/x: Unauthorized".into(),
        ));
        assert_eq!(app.screen, Screen::Login);
        assert_eq!(app.cache_state, CacheState::Fresh);
        assert!(app.login_error.as_deref().unwrap().contains("HTTP 401"));
    }

    #[test]
    fn live_data_updates_persist_to_the_cache() {
        use crate::academics::tests::{sample_attendance_output, sample_timetable_output};
        let (mut app, dir) = test_app();
        // Nothing to scope a snapshot to before sign-in.
        app.cache_dirty = true;
        app.on_tick();
        assert!(!crate::cache::cache_path(&dir).exists());

        signed_in(&mut app);
        let day = DayTimetable::from_output(&sample_timetable_output()).unwrap();
        app.handle_worker_event(WorkerEvent::TimetableLoaded { date: thu(), result: Ok(day.clone()) });
        app.handle_worker_event(WorkerEvent::WeekLoaded { monday: d(14), result: Ok(sample_week()) });
        let att = AttendanceSummary::from_output(&sample_attendance_output()).unwrap();
        app.handle_worker_event(WorkerEvent::AttendanceLoaded(Ok(att.clone())));
        app.handle_worker_event(WorkerEvent::AttendanceLogLoaded {
            subj_id: "SUB1".into(),
            result: Ok(vec![AttendanceLogEntry { for_date: "2026-12-15".into(), ..AttendanceLogEntry::default() }]),
        });
        app.handle_worker_event(WorkerEvent::LeaveTypesLoaded(Ok(leave_types())));
        app.handle_worker_event(WorkerEvent::RecordsLoaded(Ok(live_book(3))));
        assert!(app.cache_dirty);
        app.on_tick();
        assert!(!app.cache_dirty, "flushed once per tick");

        let snap = crate::cache::load_from(&dir, "https://student.camu.in", "S1").expect("written on tick");
        assert_eq!(snap.day_timetables["2026-12-17"], day);
        assert_eq!(snap.week_timetables["2026-12-14"], sample_week());
        assert_eq!(snap.attendance, Some(att));
        assert_eq!(snap.attendance_logs["SUB1"].len(), 1);
        assert_eq!(snap.leave_types, leave_types());
        assert_eq!((snap.passes.len(), snap.leaves.len()), (3, 1));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(crate::cache::cache_path(&dir)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(crate::cache::load_from(&dir, "https://student.camu.in", "S2").is_none());

        // Palette: Clear local cache removes the file but keeps what's on screen.
        app.run_command(CommandId::ClearCache);
        assert!(!crate::cache::cache_path(&dir).exists());
        assert_eq!(app.passes.len(), 3);
        assert_eq!(app.toast.as_ref().unwrap().text, "Local cache cleared");
    }

    #[test]
    fn update_check_feeds_the_palette() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        let titles = |app: &App| app.palette_catalog().into_iter().map(|c| c.title).collect::<Vec<_>>();
        assert!(titles(&app).iter().any(|t| t == "Refresh all data"));
        assert!(titles(&app).iter().any(|t| t == "Clear local cache"));
        assert!(!titles(&app).iter().any(|t| t.starts_with("Update camu-tui")), "nothing to update to");
        app.handle_worker_event(WorkerEvent::UpdateChecked(None));
        assert_eq!(app.update_available, None);
        app.handle_worker_event(WorkerEvent::UpdateChecked(Some("0.6.0".into())));
        assert!(titles(&app).iter().any(|t| t == "Update camu-tui (v0.6.0 available)"));
        ctrl_p(&mut app);
        for c in "update camu".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.update_on_exit.as_deref(), Some("0.6.0"));
        assert!(app.should_quit, "quits so main can upgrade with the terminal restored");
    }

    #[test]
    fn refresh_all_reconnects_when_only_cached_data_is_shown() {
        let (mut app, _) = cached_app();
        app.handle_worker_event(WorkerEvent::ReconnectFailed("GET /x failed: timed out".into()));
        app.run_command(CommandId::Refresh);
        assert!(app.cache_state.is_refreshing(), "palette refresh retries the reconnect");
        let (mut app, _) = test_app();
        app.screen = Screen::Main;
        app.run_command(CommandId::Refresh);
        assert_eq!(app.toast.as_ref().unwrap().text, "Not signed in — press ctrl+l.");
    }

    pub fn press(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Press));
    }

    pub fn press_mod(app: &mut App, code: KeyCode, m: KeyModifiers) {
        app.handle_key(KeyEvent::new_with_kind(code, m, KeyEventKind::Press));
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    #[test]
    fn default_dates_come_from_config() {
        let (app, _) = test_app_with(Config { default_range_days: 3, ..Config::default() });
        assert_eq!(app.start_date, "2026-12-17");
        assert_eq!(app.end_date, "2026-12-20");
        let (app, _) = test_app();
        assert_eq!(app.end_date, "2026-12-24");
    }

    #[test]
    fn weekend_filter_plan() {
        let cfg = Config { day_filter: DayFilter::WeekendsOnly, ..Config::default() };
        let plan = build_plan(&cfg, "2026-12-18", "2026-12-21", &[]).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].date, NaiveDate::from_ymd_opt(2026, 12, 19).unwrap());
        assert_eq!(plan[1].date, NaiveDate::from_ymd_opt(2026, 12, 20).unwrap());
        assert_eq!(plan[0].frdt_iso, "2026-12-19T01:00:00Z");
        assert_eq!(plan[0].todt_iso, "2026-12-19T23:00:00Z");
    }

    #[test]
    fn single_span_plan() {
        let cfg = Config { apply_mode: ApplyMode::SingleSpan, ..Config::default() };
        let plan = build_plan(&cfg, "2026-12-19", "2026-12-21", &[]).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].frdt_iso, "2026-12-19T01:00:00Z");
        assert_eq!(plan[0].todt_iso, "2026-12-21T23:00:00Z");
        assert_eq!(plan[0].end_date, NaiveDate::from_ymd_opt(2026, 12, 21).unwrap());
    }

    #[test]
    fn plan_rejects_bad_input() {
        let cfg = Config::default();
        assert!(build_plan(&cfg, "2026-12-20", "2026-12-19", &[]).is_err());
        assert!(build_plan(&cfg, "garbage", "2026-12-19", &[]).is_err());
        assert!(build_plan(&cfg, "2026-01-01", "2026-12-31", &[]).is_err());
        let inverted = Config { from_time: "11:00 PM".into(), to_time: "1:00 AM".into(), ..Config::default() };
        assert!(build_plan(&inverted, "2026-12-19", "2026-12-19", &[]).is_err());
    }

    #[test]
    fn plan_marks_existing_and_pending_passes() {
        let passes = vec![
            record("a", "2026-12-18T01:00:00Z", "APPRVD", "APPRVD"),
            record("b", "2026-12-19T01:00:00Z", "SUB", "SUB"),
            record("c", "2026-12-20T01:00:00Z", "CNCL", "APPRVD"),
        ];
        let cfg = Config::default();
        let plan = build_plan(&cfg, "2026-12-18", "2026-12-21", &passes).unwrap();
        let actions: Vec<PlanAction> = plan.iter().map(|p| p.action(true, true)).collect();
        assert_eq!(
            actions,
            vec![PlanAction::Done, PlanAction::Approve, PlanAction::Create, PlanAction::Create]
        );
        assert_eq!(plan[1].pending_approval_id.as_deref(), Some("b"));
        assert_eq!(count_plan(&plan, true, true), PlanCounts { create: 2, approve: 1, done: 1 });
        // Without auto-approve the pending pass is just an existing (skipped) one.
        assert_eq!(count_plan(&plan, false, true), PlanCounts { create: 2, approve: 0, done: 2 });
        // Duplicates allowed → existing dates are created again.
        assert_eq!(plan[0].action(true, false), PlanAction::Duplicate);
    }

    #[test]
    fn arrows_step_dates_and_keep_order() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        assert_eq!(app.run_field, RunField::Run);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.run_field, RunField::End);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.end_date, "2026-12-25");
        press(&mut app, KeyCode::Up);
        press_mod(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(app.start_date, "2026-12-24");
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.start_date, "2026-12-26");
        assert_eq!(app.end_date, "2026-12-26", "end follows start forward");
        assert!(app.dates_touched);
        press(&mut app, KeyCode::Char('d'));
        assert_eq!((app.start_date.as_str(), app.end_date.as_str()), ("2026-12-17", "2026-12-24"));
    }

    #[test]
    fn typing_a_date_inline() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Char('e'));
        press_mod(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        type_str(&mut app, "2026-12-30");
        // Digits must not switch views while editing.
        assert_eq!(app.view, View::Run);
        press(&mut app, KeyCode::Enter);
        assert!(app.editing.is_none());
        assert_eq!(app.start_date, "2026-12-30");
        assert_eq!(app.end_date, "2026-12-30");
    }

    #[test]
    fn view_switching_keys() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        press(&mut app, KeyCode::Char('2'));
        assert_eq!(app.view, View::Passes);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.view, View::Leave);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.view, View::Timetable);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.view, View::Attendance);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.view, View::Defaults);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.view, View::Run);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.view, View::Defaults);
        for (n, v) in [
            ('1', View::Run),
            ('3', View::Leave),
            ('4', View::Timetable),
            ('5', View::Attendance),
            ('6', View::Defaults),
        ] {
            press(&mut app, KeyCode::Char(n));
            assert_eq!(app.view, v);
        }
        for (n, v) in View::ALL.iter().enumerate() {
            press(&mut app, KeyCode::F(n as u8 + 1));
            assert_eq!(app.view, *v);
            assert_eq!(v.number(), n + 1);
        }
        assert_eq!(View::ALL.len(), 6);
        press(&mut app, KeyCode::Char('9'));
        assert_eq!(app.view, View::Defaults, "unknown number keys are ignored");
        press(&mut app, KeyCode::F(3));
        assert_eq!(app.view, View::Leave);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.view, View::Passes);
        press(&mut app, KeyCode::F(1));
        assert_eq!(app.view, View::Run);
        press(&mut app, KeyCode::Char('?'));
        assert!(app.show_help);
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.show_help && !app.should_quit, "first key only closes help");
        press(&mut app, KeyCode::Char('q'));
        assert!(app.should_quit);
    }

    #[test]
    fn editing_defaults_persists_to_disk() {
        let (mut app, dir) = test_app();
        signed_in(&mut app);
        press(&mut app, KeyCode::Char('6'));
        assert_eq!(app.view, View::Defaults);
        // Toggles auto-save
        app.defaults_field = DefaultsField::AutoApprove;
        press(&mut app, KeyCode::Enter);
        assert!(!app.config.auto_approve);
        app.defaults_field = DefaultsField::DayFilter;
        press(&mut app, KeyCode::Right);
        assert_eq!(app.config.day_filter, DayFilter::WeekendsOnly);
        // Text edit: reason
        app.defaults_field = DefaultsField::Reason;
        press(&mut app, KeyCode::Enter);
        press_mod(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        type_str(&mut app, "family visit");
        press(&mut app, KeyCode::Enter);
        // Time stepper: 1:00 AM → 7:30 AM without typing.
        app.defaults_field = DefaultsField::FromTime;
        for _ in 0..6 {
            press(&mut app, KeyCode::Char('h'));
        }
        press(&mut app, KeyCode::Right);
        assert!(app.editing.is_none(), "time is never a text box");
        // Range days changes the (untouched) run dates too
        app.defaults_field = DefaultsField::RangeDays;
        press(&mut app, KeyCode::Left);
        assert_eq!(app.end_date, "2026-12-23");
        let toast = app.toast.as_ref().expect("saving shows a toast");
        assert_eq!((toast.tone, toast.text.as_str()), (Tone::Success, "Saved default range"));

        let (saved, src) = crate::config::load_from(&dir);
        assert_eq!(src, crate::config::ConfigSource::File);
        assert!(!saved.auto_approve);
        assert_eq!(saved.day_filter, DayFilter::WeekendsOnly);
        assert_eq!(saved.reason, "family visit");
        assert_eq!(saved.from_time, "7:30 AM");
        assert_eq!(saved.default_range_days, 6);
        assert_eq!(app.cron_status.config, saved, "cron view mirrors saved defaults");
    }

    #[test]
    fn theme_cycles_live_and_persists() {
        use crate::theme::Theme;
        let (mut app, dir) = test_app();
        signed_in(&mut app);
        press(&mut app, KeyCode::Char('6'));
        // Theme sits after Min attendance; walk there with ↓ like a user.
        app.defaults_field = DefaultsField::MinAttendance;
        press(&mut app, KeyCode::Down);
        assert_eq!(app.defaults_field, DefaultsField::Theme);
        assert_eq!(app.config.theme, Theme::Default);
        let mut seen = vec![app.config.theme];
        for _ in 0..Theme::ALL.len() - 1 {
            press(&mut app, KeyCode::Right);
            seen.push(app.config.theme);
            assert_eq!(crate::config::load_from(&dir).0.theme, app.config.theme, "saved on every step");
        }
        assert_eq!(seen, Theme::ALL.to_vec(), "→ visits all six in order");
        press(&mut app, KeyCode::Right);
        assert_eq!(app.config.theme, Theme::Default, "wraps around");
        press(&mut app, KeyCode::Left);
        assert_eq!(app.config.theme, Theme::MinimalMono, "← goes back");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.config.theme, Theme::Default, "↵ advances");
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.config.theme, Theme::TokyoNight, "space advances");
        assert!(app.editing.is_none());
        let toast = app.toast.as_ref().unwrap();
        assert_eq!(toast.text, "Saved theme · Tokyo Night");
        let raw = std::fs::read_to_string(dir.join(crate::config::CONFIG_FILE)).unwrap();
        assert!(raw.contains("\"theme\": \"tokyo_night\""), "{raw}");
        // ↓ from Theme continues into the cron rows.
        press(&mut app, KeyCode::Down);
        assert_eq!(app.defaults_field, DefaultsField::Cron);
    }

    #[test]
    fn invalid_edits_are_rejected_and_keep_editing() {
        let (mut app, dir) = test_app();
        signed_in(&mut app);
        app.view = View::Defaults;
        app.defaults_field = DefaultsField::RangeDays;
        press(&mut app, KeyCode::Enter);
        press_mod(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        type_str(&mut app, "500");
        press(&mut app, KeyCode::Enter);
        assert!(app.editing.is_some());
        assert_eq!(app.status.tone, Tone::Error);
        press(&mut app, KeyCode::Esc);
        assert!(app.editing.is_none());
        assert!(!app.should_quit, "Esc cancels the edit, it doesn't quit");
        assert_eq!(app.config.default_range_days, 7);
        assert!(!dir.join(crate::config::CONFIG_FILE).exists());
    }

    #[test]
    fn passes_are_sorted_and_cancel_needs_confirmation() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        app.set_passes(vec![
            record("old", "2026-12-01T01:00:00Z", "APPRVD", "APPRVD"),
            record("new", "2026-12-19T01:00:00Z", "SUB", "SUB"),
        ]);
        assert_eq!(app.passes[0].id, "new");
        assert_eq!(app.pending_count(), 1);
        app.view = View::Passes;
        press(&mut app, KeyCode::Char('c'));
        assert!(app.confirm_cancel.is_some());
        assert_eq!(app.status.tone, Tone::Warn);
        press(&mut app, KeyCode::Char('n'));
        assert!(app.confirm_cancel.is_none());
        assert!(!app.busy);
    }

    #[test]
    fn login_cookie_mode_and_paste() {
        let (mut app, _) = test_app();
        assert_eq!(app.screen, Screen::Login);
        press_mod(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert!(app.cookie_mode);
        assert_eq!(app.login_field, LoginField::Cookie);
        app.handle_paste("connect.sid=s%3Aabc\n");
        assert_eq!(app.cookie.value(), "connect.sid=s%3Aabc");
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.login_field, LoginField::Submit);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.login_field, LoginField::BaseUrl);
        press_mod(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert!(!app.cookie_mode);
        assert_eq!(app.login_field, LoginField::Email);
        // Empty cookie is rejected locally (no network).
        app.cookie_mode = true;
        app.cookie.reset();
        app.start_cookie_login();
        assert!(!app.busy);
        assert!(app.login_error.is_some());
    }

    #[test]
    fn run_without_session_does_not_start() {
        let (mut app, _) = test_app();
        app.screen = Screen::Main;
        press(&mut app, KeyCode::Enter);
        assert!(!app.busy);
        assert_eq!(app.status.tone, Tone::Warn);
    }

    #[test]
    fn effective_pass_type_falls_back() {
        let (mut app, _) = test_app_with(Config { pass_cd: "MISSING".into(), ..Config::default() });
        assert_eq!(app.effective_pass_type().0, "MISSING");
        app.pass_types = serde_json::from_value(json!([
            {"passCd": "DAY_PASS", "code": "Day Pass"},
            {"passCd": "WEEK_END_PASS", "code": "Week End Gate Pass"}
        ]))
        .unwrap();
        assert_eq!(app.effective_pass_type(), ("WEEK_END_PASS".into(), "Week End Gate Pass".into()));
        app.view = View::Defaults;
        app.screen = Screen::Main;
        app.defaults_field = DefaultsField::PassType;
        press(&mut app, KeyCode::Right);
        assert_eq!(app.config.pass_cd, "WEEK_END_PASS");
        press(&mut app, KeyCode::Right);
        assert_eq!(app.config.pass_cd, "DAY_PASS");
        assert_eq!(app.config.pass_name, "Day Pass");
    }

    #[test]
    fn time_selector_keys_step_and_autosave() {
        let (mut app, dir) = test_app();
        signed_in(&mut app);
        press(&mut app, KeyCode::Char('6'));
        app.defaults_field = DefaultsField::FromTime;
        let saved = |dir: &PathBuf| crate::config::load_from(dir).0;

        press(&mut app, KeyCode::Right);
        assert_eq!(app.config.from_time, "1:30 AM");
        assert_eq!(saved(&dir).from_time, "1:30 AM", "every step is written to config.json");
        press_mod(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(app.config.from_time, "1:45 AM");
        press(&mut app, KeyCode::Char('['));
        assert_eq!(app.config.from_time, "1:30 AM");
        press(&mut app, KeyCode::Char(']'));
        press(&mut app, KeyCode::Char(']'));
        assert_eq!(app.config.from_time, "2:00 AM");
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        assert_eq!(app.config.from_time, "11:30 PM", "wraps past midnight");
        assert_eq!(app.status.tone, Tone::Warn, "warns when From ≥ To but still saves");
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.config.from_time, "11:30 AM");
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.config.from_time, "11:30 PM");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.config.from_time, "11:30 AM");
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.config.from_time, "12:30 PM");
        press(&mut app, KeyCode::Char('H'));
        press(&mut app, KeyCode::Char('H'));
        assert_eq!(app.config.from_time, "10:30 AM");
        assert!(app.editing.is_none());
        assert_eq!(app.view, View::Defaults);

        // To time: PM key, and ↑↓ still move between rows.
        press(&mut app, KeyCode::Down);
        assert_eq!(app.defaults_field, DefaultsField::ToTime);
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.config.to_time, "11:00 PM", "already PM");
        press(&mut app, KeyCode::Right);
        assert_eq!(app.config.to_time, "11:30 PM");
        let on_disk = saved(&dir);
        assert_eq!((on_disk.from_time.as_str(), on_disk.to_time.as_str()), ("10:30 AM", "11:30 PM"));
        assert!(on_disk.validate().is_ok());
        assert!(crate::api::parse_flexible_time(&on_disk.to_time).is_ok());
        // Run view picks the new window up immediately.
        assert_eq!(app.planned_passes().unwrap()[0].frdt_iso, "2026-12-17T10:30:00Z");
    }

    #[test]
    fn unparsable_saved_time_recovers_to_default() {
        let (mut app, _) = test_app_with(Config { from_time: "garbage".into(), ..Config::default() });
        signed_in(&mut app);
        app.view = View::Defaults;
        app.defaults_field = DefaultsField::FromTime;
        press(&mut app, KeyCode::Right);
        assert_eq!(app.config.from_time, "1:30 AM");
    }

    fn timetable_day() -> DayTimetable {
        DayTimetable::from_output(&crate::academics::tests::sample_timetable_output()).unwrap()
    }

    #[test]
    fn timetable_navigation_uses_cache_and_states() {
        let (mut app, _) = test_app();
        assert_eq!(app.timetable_state(), Fetch::NotSignedIn);
        signed_in(&mut app);
        app.tt_cache.insert(thu(), timetable_day());
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(app.view, View::Timetable);
        assert!(matches!(app.timetable_state(), Fetch::Ready(d) if d.periods.len() == 4));
        // 9:20 on Thu → Data Structures is running.
        assert_eq!(app.tt_highlight(), Some(Highlight::Now(0)));

        press(&mut app, KeyCode::Right);
        assert_eq!(app.tt_date, NaiveDate::from_ymd_opt(2026, 12, 18).unwrap());
        assert_eq!(app.tt_highlight(), None, "only today is highlighted");
        // No client in tests → nothing is fetched, the day just shows as loading.
        assert_eq!(app.timetable_state(), Fetch::Loading);
        assert!(app.tt_inflight.is_empty());
        press_mod(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(app.tt_date, NaiveDate::from_ymd_opt(2026, 12, 25).unwrap());
        press(&mut app, KeyCode::Char('['));
        press(&mut app, KeyCode::Char('['));
        assert_eq!(app.tt_date, NaiveDate::from_ymd_opt(2026, 12, 11).unwrap());
        press(&mut app, KeyCode::Char(']'));
        press(&mut app, KeyCode::Left);
        assert_eq!(app.tt_date, NaiveDate::from_ymd_opt(2026, 12, 17).unwrap());
        assert!(matches!(app.timetable_state(), Fetch::Ready(_)), "cached day comes straight back");
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.tt_date, thu());

        // Errors are per-day and shown until retried.
        let fri = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        app.handle_worker_event(WorkerEvent::TimetableLoaded { date: fri, result: Err("HTTP 500".into()) });
        app.tt_date = fri;
        assert_eq!(app.timetable_state(), Fetch::Failed("HTTP 500"));
        app.handle_worker_event(WorkerEvent::TimetableLoaded { date: fri, result: Ok(DayTimetable::default()) });
        assert!(matches!(app.timetable_state(), Fetch::Ready(d) if d.periods.is_empty()));

        // Old cached sessions without program metadata get a re-sign-in hint.
        app.ctx.as_mut().unwrap().pr_id.clear();
        app.tt_date = NaiveDate::from_ymd_opt(2027, 1, 4).unwrap();
        assert_eq!(app.timetable_state(), Fetch::NeedsResignIn);
        assert_eq!(app.attendance_state(), Fetch::NeedsResignIn);
    }

    #[test]
    fn timetable_fetches_once_per_day_and_records_errors() {
        // A client pointed at a closed local port: exercises the worker without touching MyCamu.
        let (mut app, _) = test_app();
        signed_in(&mut app);
        app.client = Some(CamuClient::new("http://127.0.0.1:9").unwrap());
        app.view = View::Timetable;
        app.request_timetable(false);
        assert!(app.tt_inflight.contains(&thu()));
        app.request_timetable(false);
        app.request_timetable(true);
        assert_eq!(app.tt_inflight.len(), 1, "no duplicate requests while one is in flight");
        let started = Instant::now();
        while !app.tt_inflight.is_empty() && started.elapsed().as_secs() < 20 {
            thread::sleep(std::time::Duration::from_millis(20));
            app.tt_nav_at = Some(Instant::now()); // keep on_tick from re-requesting
            app.on_tick();
        }
        assert!(app.tt_inflight.is_empty());
        assert!(matches!(app.timetable_state(), Fetch::Failed(_)));
        // A failed day isn't retried automatically…
        app.request_timetable(false);
        assert!(app.tt_inflight.is_empty());
        // …only with r.
        press(&mut app, KeyCode::Char('r'));
        assert!(app.tt_inflight.contains(&thu()));
    }

    #[test]
    fn timetable_scroll_is_clamped_to_capacity() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        app.view = View::Timetable;
        app.tt_cache.insert(thu(), timetable_day());
        app.tt_capacity.set(2);
        for _ in 0..10 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(app.tt_scroll, 2);
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.tt_scroll, 0);
        // Autoscroll keeps the next class in view: at 2:30 PM it's period 4 (index 3).
        app.now_override = thu().and_hms_opt(14, 30, 0);
        app.handle_worker_event(WorkerEvent::TimetableLoaded { date: thu(), result: Ok(timetable_day()) });
        assert_eq!(app.tt_scroll, 2);
    }

    fn sample_week() -> WeekTimetable {
        WeekTimetable::from_output(&crate::academics::tests::sample_week_output(), week_monday(thu())).unwrap()
    }

    fn d(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, day).unwrap()
    }

    #[test]
    fn w_toggles_day_and_week_keeping_the_date() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(app.tt_mode, TtMode::Day);
        assert_eq!(app.week_state(), Fetch::Loading, "no client → nothing fetched");
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(app.tt_mode, TtMode::Week);
        assert_eq!(app.tt_date, thu());
        app.wk_cache.insert(d(14), sample_week());
        assert!(matches!(app.week_state(), Fetch::Ready(w) if w.classes.len() == 7));
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(app.tt_mode, TtMode::Day);
        // `w` only means something on the Timetable tab.
        press(&mut app, KeyCode::Char('5'));
        press(&mut app, KeyCode::Char('w'));
        assert_eq!(app.tt_mode, TtMode::Day);
        assert_eq!(app.view, View::Attendance);
    }

    #[test]
    fn week_navigation_moves_the_day_and_crosses_weeks() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        app.view = View::Timetable;
        app.tt_mode = TtMode::Week;
        app.wk_cache.insert(d(14), sample_week());
        // → three times from Thu 17 → Sun 20 (same week), once more → Mon 21 (next week).
        for _ in 0..3 {
            press(&mut app, KeyCode::Right);
        }
        assert_eq!(app.tt_date, d(20));
        assert!(matches!(app.week_state(), Fetch::Ready(_)));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.tt_date, d(21));
        assert_eq!(week_monday(app.tt_date), d(21));
        assert_eq!(app.week_state(), Fetch::Loading);
        // ← back across the boundary to Sunday of the cached week.
        press(&mut app, KeyCode::Left);
        assert_eq!(app.tt_date, d(20));
        assert!(matches!(app.week_state(), Fetch::Ready(_)));
        // [ ] and shift+←/→ jump whole weeks, keeping the weekday.
        press(&mut app, KeyCode::Char('['));
        assert_eq!(app.tt_date, d(13));
        press(&mut app, KeyCode::Char(']'));
        press(&mut app, KeyCode::Char(']'));
        assert_eq!(app.tt_date, d(27));
        press_mod(&mut app, KeyCode::Left, KeyModifiers::SHIFT);
        assert_eq!(app.tt_date, d(20));
        press_mod(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(app.tt_date, d(27));
        // t → today (and this week).
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.tt_date, thu());
        assert!(matches!(app.week_state(), Fetch::Ready(w) if w.monday == d(14)));
        assert_eq!(app.tt_mode, TtMode::Week, "navigation never leaves the grid");
    }

    #[test]
    fn enter_opens_the_selected_day_in_day_view() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        app.view = View::Timetable;
        app.tt_mode = TtMode::Week;
        app.wk_cache.insert(d(14), sample_week());
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.tt_mode, TtMode::Day);
        assert_eq!(app.tt_date, d(15));
        assert_eq!(app.timetable_state(), Fetch::Loading, "the day itself loads next");
        // Enter does nothing in Day view.
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.tt_mode, app.tt_date), (TtMode::Day, d(15)));
    }

    #[test]
    fn week_grid_scrolls_within_capacity() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        app.view = View::Timetable;
        app.tt_mode = TtMode::Week;
        app.wk_cache.insert(d(14), sample_week()); // 4 time slots
        app.wk_capacity.set(2);
        for _ in 0..10 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(app.wk_scroll, 2);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.wk_scroll, 1);
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.wk_scroll, 0);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.wk_scroll, 2);
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.wk_scroll, 0);
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.wk_scroll, 2);
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.wk_scroll, 1);
        // PageUp/PageDown scroll in the grid; they don't change the date.
        assert_eq!(app.tt_date, thu());
        // When this week loads, it scrolls to the next class: at 1:00 PM that's the 2:00 PM slot (index 3).
        app.now_override = thu().and_hms_opt(13, 0, 0);
        app.handle_worker_event(WorkerEvent::WeekLoaded { monday: d(14), result: Ok(sample_week()) });
        assert_eq!(app.wk_scroll, 2);
        // Other weeks start at the top.
        press(&mut app, KeyCode::Char(']'));
        assert_eq!(app.wk_scroll, 0);
    }

    #[test]
    fn week_fetches_once_debounces_and_records_errors() {
        // A client pointed at a closed local port: exercises the worker without touching MyCamu.
        let (mut app, _) = test_app();
        signed_in(&mut app);
        app.client = Some(CamuClient::new("http://127.0.0.1:9").unwrap());
        app.view = View::Timetable;
        app.tt_mode = TtMode::Week;
        app.request_timetable(false);
        assert!(app.wk_inflight.contains(&d(14)));
        assert!(app.tt_inflight.is_empty(), "week mode fetches the week, not the day");
        app.request_timetable(false);
        app.request_timetable(true);
        assert_eq!(app.wk_inflight.len(), 1, "no duplicate requests while one is in flight");
        let started = Instant::now();
        while !app.wk_inflight.is_empty() && started.elapsed().as_secs() < 20 {
            thread::sleep(std::time::Duration::from_millis(20));
            app.tt_nav_at = Some(Instant::now()); // keep on_tick from re-requesting
            app.on_tick();
        }
        assert!(app.wk_inflight.is_empty());
        assert!(matches!(app.week_state(), Fetch::Failed(_)));
        // A failed week isn't retried automatically…
        app.request_timetable(false);
        assert!(app.wk_inflight.is_empty());
        // …only with r.
        press(&mut app, KeyCode::Char('r'));
        assert!(app.wk_inflight.contains(&d(14)));

        // Stepping across weeks waits for the debounce before fetching.
        app.wk_cache.insert(d(14), sample_week());
        app.wk_inflight.clear();
        press(&mut app, KeyCode::Char(']'));
        press(&mut app, KeyCode::Char(']'));
        app.on_tick();
        assert!(app.wk_inflight.is_empty(), "still inside the 250ms debounce");
        app.tt_nav_at = Instant::now().checked_sub(std::time::Duration::from_millis(300));
        app.on_tick();
        assert_eq!(app.wk_inflight.iter().copied().collect::<Vec<_>>(), [d(28)], "only the week we landed on");
        // Cached weeks are never refetched.
        app.tt_date = thu();
        app.tt_nav_at = None;
        app.on_tick();
        assert_eq!(app.wk_inflight.len(), 1);
    }

    #[test]
    fn week_load_events_fill_cache_and_errors() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        app.view = View::Timetable;
        app.tt_mode = TtMode::Week;
        app.handle_worker_event(WorkerEvent::WeekLoaded { monday: d(14), result: Err("HTTP 500".into()) });
        assert_eq!(app.week_state(), Fetch::Failed("HTTP 500"));
        assert_eq!(app.status.tone, Tone::Error);
        app.handle_worker_event(WorkerEvent::WeekLoaded { monday: d(14), result: Ok(sample_week()) });
        assert!(matches!(app.week_state(), Fetch::Ready(_)));
        assert!(app.wk_errors.is_empty());
        app.ctx.as_mut().unwrap().pr_id.clear();
        app.tt_date = d(28);
        assert_eq!(app.week_state(), Fetch::NeedsResignIn);
        app.ctx = None;
        assert_eq!(app.week_state(), Fetch::NotSignedIn);
    }

    fn attendance() -> AttendanceSummary {
        AttendanceSummary::from_output(&crate::academics::tests::sample_attendance_output()).unwrap()
    }

    #[test]
    fn attendance_list_and_log_drilldown() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        press(&mut app, KeyCode::Char('5'));
        assert_eq!(app.view, View::Attendance);
        assert_eq!(app.attendance_state(), Fetch::Loading, "no client → stays loading, no network");
        app.handle_worker_event(WorkerEvent::AttendanceLoaded(Ok(attendance())));
        assert!(matches!(app.attendance_state(), Fetch::Ready(a) if a.subjects.len() == 4));

        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.att_idx, 3);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.att_idx, 1);
        press(&mut app, KeyCode::Enter);
        let log = app.att_log.as_ref().expect("log opens");
        assert_eq!(log.subject.id, "sub-os", "uses the aSubjectList id");
        assert_eq!(log.filter, LogFilter::Absent);

        let entries = AttendanceLogEntry::list_from_output(&serde_json::json!({"data": [
            {"ForDate": "2026-12-15", "FrTime": "9:00 AM", "ToTime": "9:50 AM", "present": false},
            {"ForDate": "2026-12-14", "FrTime": "9:00 AM", "ToTime": "9:50 AM", "present": true},
            {"ForDate": "2026-12-11", "FrTime": "9:00 AM", "ToTime": "9:50 AM", "present": true}
        ]}))
        .unwrap();
        app.handle_worker_event(WorkerEvent::AttendanceLogLoaded { subj_id: "sub-os".into(), result: Ok(entries) });
        assert_eq!(app.visible_log().len(), 1);
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(app.visible_log().len(), 2);
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(app.visible_log().len(), 3);
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(app.att_log.as_ref().unwrap().filter, LogFilter::Absent);

        // Esc goes back to the list (doesn't quit); Esc again quits.
        press(&mut app, KeyCode::Esc);
        assert!(app.att_log.is_none() && !app.should_quit);
        press(&mut app, KeyCode::Enter);
        assert!(app.att_log.is_some());
        assert!(app.open_log_entries().is_some(), "log is cached per subject");
        press(&mut app, KeyCode::Backspace);
        assert!(app.att_log.is_none());
        press(&mut app, KeyCode::Esc);
        assert!(app.should_quit);
    }

    #[test]
    fn signing_in_again_clears_academic_caches() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        app.tt_cache.insert(thu(), timetable_day());
        app.wk_cache.insert(d(14), sample_week());
        app.wk_errors.insert(d(21), "HTTP 500".into());
        app.wk_scroll = 3;
        app.att = Some(attendance());
        let ctx = app.ctx.clone().unwrap();
        app.handle_worker_event(WorkerEvent::LoginOk {
            client: CamuClient::new("http://127.0.0.1:9").unwrap(),
            ctx: SessionContext { pr_id: String::new(), ..ctx },
            types: Vec::new(),
            book: LeaveBook { passes: Vec::new(), leaves: vec![leave_rec("L1", "2026-12-10", "Approved", false)] },
            email: None,
        });
        assert!(app.tt_cache.is_empty() && app.att.is_none());
        assert!(app.wk_cache.is_empty() && app.wk_errors.is_empty() && app.wk_scroll == 0, "week cache cleared too");
        assert_eq!(app.leaves.len(), 1, "login fills Recent leaves from the same getAllleave/ call");
    }

    #[test]
    fn text_fields_are_cursor_aware() {
        // Login: ←/→, Home/End, Delete, ctrl+w, and paste all act at the cursor.
        let (mut app, _) = test_app();
        assert_eq!(app.login_field, LoginField::Email);
        type_str(&mut app, "parnt@example.com");
        press(&mut app, KeyCode::Home);
        for _ in 0..3 {
            press(&mut app, KeyCode::Right);
        }
        press(&mut app, KeyCode::Char('e'));
        assert_eq!(app.email.value(), "parent@example.com");
        press(&mut app, KeyCode::End);
        press_mod(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(app.email.value(), "parent@", "ctrl+w deletes the previous word");
        app.handle_paste("example.org");
        assert_eq!(app.email.value(), "parent@example.org");
        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Delete);
        assert_eq!(app.email.value(), "arent@example.org");
        press_mod(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(app.email.value(), "");
        // Space and q are just text in a field; ctrl+k still switches to cookie mode.
        press(&mut app, KeyCode::Tab);
        type_str(&mut app, "pw q");
        assert_eq!(app.password.value(), "pw q");
        assert!(!app.should_quit);

        // Inline edits: fix a typo in the middle of the reason without retyping it.
        signed_in(&mut app);
        app.view = View::Defaults;
        app.defaults_field = DefaultsField::Reason;
        press(&mut app, KeyCode::Enter);
        for _ in 0..3 {
            press(&mut app, KeyCode::Left);
        }
        press(&mut app, KeyCode::Backspace);
        type_str(&mut app, "ti");
        assert_eq!(app.editing.as_ref().unwrap().input.value(), "outiing");
        press(&mut app, KeyCode::Delete);
        assert_eq!(app.editing.as_ref().unwrap().input.value(), "outing");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.config.reason, "outing");
        assert_eq!(app.view, View::Defaults, "digits/letters never switch views while editing");
    }

    #[test]
    fn toasts_confirm_actions_and_dismiss_themselves() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        assert!(app.toast.is_none());
        app.handle_worker_event(WorkerEvent::ActionDone {
            entry: LogEntry::new(LogKind::Success, "Pass cancelled."),
            refreshed: None,
        });
        assert_eq!(app.toast.as_ref().map(|t| (t.tone, t.text.as_str())), Some((Tone::Success, "Pass cancelled.")));
        app.handle_worker_event(WorkerEvent::CronUpdated {
            status: offline_status(),
            entry: LogEntry::new(LogKind::Error, "Cron update failed: boom"),
        });
        assert_eq!(app.toast.as_ref().unwrap().tone, Tone::Error, "a newer toast replaces the old one");
        app.on_tick();
        assert!(app.toast.is_some(), "still fresh");
        app.toast.as_mut().unwrap().shown_at = Instant::now() - std::time::Duration::from_secs(TOAST_SECS);
        app.on_tick();
        assert!(app.toast.is_none(), "dismissed after {TOAST_SECS}s");
        // Saves toast too; a failed edit does not.
        app.view = View::Defaults;
        app.defaults_field = DefaultsField::RangeDays;
        press(&mut app, KeyCode::Enter);
        press_mod(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        type_str(&mut app, "999");
        press(&mut app, KeyCode::Enter);
        assert!(app.toast.is_none());
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.toast.as_ref().unwrap().text, "Saved default range");
    }

    fn dec(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, d).unwrap()
    }

    /// Signed in, attendance loaded, the OS log open (Absent filter) with: 15 Dec absent,
    /// 14 Dec present, 11 Dec absent with an approved medical leave.
    pub fn app_with_open_log() -> App {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        press(&mut app, KeyCode::Char('5'));
        app.handle_worker_event(WorkerEvent::AttendanceLoaded(Ok(attendance())));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        let entries = AttendanceLogEntry::list_from_output(&json!({"data": [
            {"ForDate": "2026-12-15T00:00:00Z", "FrTime": "11:00 AM", "ToTime": "11:50 AM", "present": false},
            {"ForDate": "2026-12-14T00:00:00Z", "FrTime": "11:00 AM", "ToTime": "11:50 AM", "present": true},
            {"ForDate": "2026-12-11T00:00:00Z", "FrTime": "11:00 AM", "ToTime": "11:50 AM", "present": false,
             "LvTy": "Medical", "LeaveSt": "Approved"}
        ]}))
        .unwrap();
        app.handle_worker_event(WorkerEvent::AttendanceLogLoaded { subj_id: "sub-os".into(), result: Ok(entries) });
        app
    }

    fn day_periods() -> Vec<Period> {
        DayTimetable::from_output(&crate::leave::tests::uniq_periods_output()).unwrap().periods
    }

    fn leave_types() -> Vec<LeaveType> {
        vec![
            LeaveType { code: "ML".into(), text: "Medical Leave".into() },
            LeaveType { code: "OD".into(), text: "On Duty".into() },
        ]
    }

    #[test]
    fn paste_normalizes_line_breaks() {
        assert_eq!(normalize_paste("Attending\r\nSmart India Hackathon\n\nfinals\n"), "Attending Smart India Hackathon finals");
        assert_eq!(normalize_paste("a \nb"), "a b", "no double space");
        assert_eq!(normalize_paste("\ttab\x07bell"), "tabbell");
        assert_eq!(normalize_paste("plain"), "plain");
    }

    #[test]
    fn log_rows_are_selectable_and_scroll_into_view() {
        let mut app = app_with_open_log();
        let many: Vec<AttendanceLogEntry> = (1..=20)
            .map(|d| AttendanceLogEntry { for_date: format!("2026-11-{d:02}"), fr_time: "9:00 AM".into(), ..Default::default() })
            .collect();
        app.att_log_cache.insert("sub-os".into(), many);
        app.att_log_capacity.set(5);
        for _ in 0..7 {
            press(&mut app, KeyCode::Char('j'));
        }
        let log = app.att_log.as_ref().unwrap();
        assert_eq!((log.selected, log.scroll), (7, 3), "selection stays on screen");
        press(&mut app, KeyCode::End);
        assert_eq!(app.att_log.as_ref().unwrap().selected, 19);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.att_log.as_ref().unwrap().selected, 19, "clamped at the bottom");
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.att_log.as_ref().unwrap().selected, 14);
        press(&mut app, KeyCode::Home);
        let log = app.att_log.as_ref().unwrap();
        assert_eq!((log.selected, log.scroll), (0, 0));
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.att_log.as_ref().unwrap().selected, 0);
        // The filter resets the selection; a shorter reload clamps it.
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(app.att_log.as_ref().unwrap().selected, 0);
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::End);
        app.handle_worker_event(WorkerEvent::AttendanceLogLoaded { subj_id: "sub-os".into(), result: Ok(Vec::new()) });
        assert_eq!(app.att_log.as_ref().unwrap().selected, 0);
    }

    #[test]
    fn enter_on_absent_row_opens_od_modal_with_matched_period() {
        let mut app = app_with_open_log();
        assert_eq!(app.visible_log().len(), 2, "absent filter by default");
        assert!(app.selected_log_entry().unwrap().can_apply_od());
        press(&mut app, KeyCode::Enter);
        let form = app.od.as_ref().expect("modal opens");
        assert_eq!((form.date, form.focus, form.subject.as_str()), (dec(15), OdFocus::Reason, "Operating Systems"));
        assert_eq!(app.od_periods_state(), Fetch::Loading, "no client → stays loading, no network");
        assert!(app.od_blocker().unwrap().contains("loading"));

        app.handle_worker_event(WorkerEvent::OdPeriodsLoaded { date: dec(15), result: Ok(day_periods()) });
        press(&mut app, KeyCode::Tab);
        app.handle_worker_event(WorkerEvent::LeaveTypesLoaded(Ok(leave_types())));
        let form = app.od.as_ref().unwrap();
        assert_eq!(form.leave_idx, None, "a pick from the placeholder list is reset");
        assert_eq!(form.matched, Some(MatchHow::Time));
        assert_eq!(form.selected, vec![2], "Period 3 (11:00) pre-selected");
        assert_eq!(form.cursor, 2);
        assert_eq!(app.od_leave().code, "OD", "OD auto-picked over Medical");

        // Paste a multi-line reason, then keep typing — digits & q are text, not view keys.
        app.handle_paste("Smart India Hackathon\r\nfinals at\n\nIIT");
        for c in " Delhi 4q".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.od.as_ref().unwrap().reason.value(), "Smart India Hackathon finals at IIT Delhi ");
        assert_eq!(app.view, View::Attendance);
        assert!(!app.should_quit);

        // Leave type: tab / shift+tab cycle.
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.od_leave().code, "ML");
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.od_leave().code, "OD");

        // ↑ moves into the period list; space toggles; ↓ past the end returns to the reason.
        press(&mut app, KeyCode::Up);
        assert_eq!(app.od.as_ref().unwrap().focus, OdFocus::Periods);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.od.as_ref().unwrap().selected, vec![2, 3]);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.od_leave().code, "ML", "←/→ change the type in the list");
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.od.as_ref().unwrap().cursor, 4, "last of 5 periods");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.od.as_ref().unwrap().focus, OdFocus::Reason);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Char('x'));
        let form = app.od.as_ref().unwrap();
        assert_eq!(form.focus, OdFocus::Reason, "typing jumps back to the reason");
        assert!(form.reason.value().ends_with("Delhi x"));
        press(&mut app, KeyCode::Backspace);

        // The crtLv body.
        let p = serde_json::to_value(app.od_payload().unwrap()).unwrap();
        assert_eq!(p["periods"], json!(["P3"]));
        assert_eq!(p["LvTy"], "OD");
        assert_eq!((p["FrDt"].as_str(), p["ToDt"].as_str()), (Some("2026-12-15"), Some("2026-12-15")));
        assert_eq!(p["Rson"], "Smart India Hackathon finals at IIT Delhi");
        assert_eq!(p["GateOutPass"], false);
        assert_eq!((p["Type"].as_str(), p["stuId"].as_str()), (Some("parent"), Some("S1")));

        // Esc closes only the modal.
        press(&mut app, KeyCode::Esc);
        assert!(app.od.is_none() && app.att_log.is_some() && !app.should_quit);
        // Reopening reuses the cached periods & leave types.
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.od.as_ref().unwrap().selected, vec![2]);
        assert_eq!(app.od.as_ref().unwrap().reason.value(), "", "fresh reason");
    }

    #[test]
    fn enter_on_present_or_leave_row_is_blocked() {
        let mut app = app_with_open_log();
        press(&mut app, KeyCode::Char('f'));
        assert_eq!(app.att_log.as_ref().unwrap().filter, LogFilter::Present);
        press(&mut app, KeyCode::Enter);
        assert!(app.od.is_none());
        let t = app.toast.as_ref().unwrap();
        assert!(t.text.contains("present on Mon, 14 Dec 2026") && t.tone == Tone::Info, "{}", t.text);

        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::End);
        assert_eq!(app.selected_log_entry().unwrap().leave_type, "Medical");
        press(&mut app, KeyCode::Enter);
        assert!(app.od.is_none());
        let t = app.toast.as_ref().unwrap();
        assert!(t.text.contains("Medical · Approved") && t.tone == Tone::Warn, "{}", t.text);
        // A rejected leave doesn't block a new one.
        let e = AttendanceLogEntry { leave_type: "OD".into(), leave_status: "Rejected".into(), ..Default::default() };
        assert!(e.can_apply_od());
    }

    #[test]
    fn od_submit_validates_then_handles_results() {
        let mut app = app_with_open_log();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        let err = app.od.as_ref().unwrap().error.clone().unwrap();
        assert!(err.contains("loading"), "{err}");

        app.handle_worker_event(WorkerEvent::OdPeriodsLoaded { date: dec(15), result: Err("HTTP 500".into()) });
        press(&mut app, KeyCode::Enter);
        assert!(app.od.as_ref().unwrap().error.as_ref().unwrap().contains("ctrl+r"));
        app.handle_worker_event(WorkerEvent::OdPeriodsLoaded { date: dec(15), result: Ok(day_periods()) });
        assert_eq!(app.od.as_ref().unwrap().selected, vec![2]);

        // Unselect the only period.
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Enter);
        assert!(app.od.as_ref().unwrap().error.as_ref().unwrap().contains("Select at least one period"));
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Enter);
        assert!(app.od.as_ref().unwrap().error.as_ref().unwrap().contains("reason"));
        app.handle_paste("   ");
        press(&mut app, KeyCode::Enter);
        assert!(app.od.as_ref().unwrap().error.as_ref().unwrap().contains("reason"), "blank reason");
        app.handle_paste("Inter-college fest");
        assert!(app.od.as_ref().unwrap().error.is_none(), "editing clears the error");
        assert_eq!(app.od_blocker(), None);
        press(&mut app, KeyCode::Enter);
        assert!(app.od.as_ref().unwrap().error.as_ref().unwrap().contains("Not connected"), "no client in tests");

        // Server rejects → modal stays with the error.
        app.od.as_mut().unwrap().submitting = true;
        press(&mut app, KeyCode::Char('z'));
        assert_eq!(app.od.as_ref().unwrap().reason.value(), "   Inter-college fest", "keys ignored while submitting");
        app.handle_worker_event(WorkerEvent::OdApplied {
            subj_id: "sub-os".into(),
            date: dec(15),
            leave: "OD".into(),
            result: Err("Leave already exists (already applied: Period 3)".into()),
        });
        let form = app.od.as_ref().unwrap();
        assert!(!form.submitting && form.error.as_ref().unwrap().contains("already applied"));
        assert_eq!(app.toast.as_ref().unwrap().tone, Tone::Error);

        // Success → modal closes, toast, log refresh requested.
        app.handle_worker_event(WorkerEvent::OdApplied {
            subj_id: "sub-os".into(),
            date: dec(15),
            leave: "OD".into(),
            result: Ok("LV1".into()),
        });
        assert!(app.od.is_none() && app.att_log.is_some());
        let t = app.toast.as_ref().unwrap();
        assert_eq!((t.tone, t.text.as_str()), (Tone::Success, "OD applied for Tue, 15 Dec 2026"));
        assert!(app.status.text.contains("refreshing"));
    }

    #[test]
    fn ctrl_v_and_ctrl_y_use_the_clipboard() {
        let mut app = app_with_open_log();
        press(&mut app, KeyCode::Enter);
        clipboard::set_fake(Some("Robotics\r\nnationals\n"));
        press_mod(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert_eq!(app.od.as_ref().unwrap().reason.value(), "Robotics nationals");
        clipboard::set_fake(None);
        press_mod(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(clipboard::paste().unwrap(), "Robotics nationals");
        assert_eq!(app.toast.as_ref().unwrap().text, "Copied to clipboard");
        // ctrl+r inside the modal doesn't refresh passes; ctrl+c still quits.
        press_mod(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(app.od.is_some() && !app.busy);
        // Without a focused field ctrl+v does nothing.
        press(&mut app, KeyCode::Esc);
        clipboard::set_fake(Some("ignored"));
        press_mod(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert!(app.od.is_none());
        press_mod(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.should_quit);

        // Login: ctrl+v pastes into the email; secrets are never copied out.
        let (mut login, _) = test_app();
        clipboard::set_fake(Some(" parent@example.com\n"));
        press_mod(&mut login, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert_eq!(login.email.value(), "parent@example.com");
        press(&mut login, KeyCode::Tab);
        type_str(&mut login, "hunter2");
        press_mod(&mut login, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(clipboard::paste().unwrap(), " parent@example.com\n", "password not copied");
        assert!(login.toast.as_ref().unwrap().text.contains("never copied"));
    }

    // ───────────────────────────── leave / OD view ─────────────────────────────

    pub fn leave_rec(id: &str, start: &str, status: &str, cancel: bool) -> LeaveRecord {
        serde_json::from_value(json!({
            "_id": id, "refId": format!("R-{id}"), "LvTy": "OD", "start": format!("{start}T00:00:00.000Z"),
            "end": format!("{start}T00:00:00.000Z"), "Rson": "Hackathon", "Stus": status,
            "CancelBool": cancel, "isGatepass": false
        }))
        .unwrap()
    }

    /// Signed in, on the Leave view.
    pub fn leave_app() -> App {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(app.view, View::Leave);
        app
    }

    #[test]
    fn leave_form_offers_od_medical_and_leave_until_types_load() {
        let mut app = leave_app();
        let labels: Vec<String> = app.leave_choices().iter().map(|t| t.label().to_string()).collect();
        assert_eq!(labels, ["OD", "Medical Leave", "Leave"]);
        assert_eq!(app.lv_leave().code, "OD", "OD is pre-selected");
        assert_eq!(app.lv.field, LeaveField::Type);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.lv_leave().label(), "Medical Leave");
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.lv_leave().label(), "Leave");
        press(&mut app, KeyCode::Right);
        assert_eq!(app.lv_leave().code, "OD", "wraps");
        press(&mut app, KeyCode::Left);
        assert_eq!(app.lv_leave().label(), "Leave");
        // The institute's list replaces the fallback; the pick follows by label.
        press(&mut app, KeyCode::Left);
        assert_eq!(app.lv_leave().label(), "Medical Leave");
        app.handle_worker_event(WorkerEvent::LeaveTypesLoaded(Ok(vec![
            LeaveType { code: "OD".into(), text: "On Duty".into() },
            LeaveType { code: "ML".into(), text: "Medical Leave".into() },
            LeaveType { code: "CL".into(), text: "Casual Leave".into() },
        ])));
        assert_eq!(app.lv_leave().code, "ML", "Medical Leave maps to the institute's ML code");
        // The quick-OD modal sees the same three by default.
        let (fresh, _) = test_app();
        assert_eq!(fresh.leave_choices().len(), 3);
    }

    #[test]
    fn leave_scope_switching_and_word_dates() {
        let mut app = leave_app();
        assert_eq!((app.lv.start, app.lv.end, app.lv.scope), (thu(), thu(), LeaveScope::FullDay));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.lv.field, LeaveField::Scope);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.lv.scope, LeaveScope::HalfDay);
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.lv.scope, LeaveScope::PeriodWise);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.lv.scope, LeaveScope::FullDay, "wraps");
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        assert_eq!(app.lv.scope, LeaveScope::HalfDay);
        assert_eq!(LeaveField::form(LeaveScope::HalfDay).len(), 8);

        // Start: ±1 / shift ±7; End tracks a later Start; the half day stays inside.
        press(&mut app, KeyCode::Down);
        assert_eq!(app.lv.field, LeaveField::Start);
        press(&mut app, KeyCode::Right);
        assert_eq!((app.lv.start, app.lv.end), (dec(18), dec(18)), "End auto-tracks Start");
        press_mod(&mut app, KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!((app.lv.start, app.lv.end), (dec(25), dec(25)));
        assert_eq!(app.lv.partial, dec(25), "half day clamped into the range");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        assert_eq!((app.lv.start, app.lv.end), (dec(25), dec(27)));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.lv.field, LeaveField::Partial);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.lv.partial, dec(27), "can't step past End");
        press(&mut app, KeyCode::Down);
        assert_eq!((app.lv.field, app.lv.session), (LeaveField::Session, Session::Am));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.lv.session, Session::Pm);
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.lv.session, Session::Am);

        // `e` types a date in words or numbers; digits don't switch views while editing.
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.lv.field, LeaveField::Start);
        press(&mut app, KeyCode::Char('e'));
        assert_eq!(app.editing.as_ref().unwrap().input.value(), "25 Dec 2026");
        press_mod(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        type_str(&mut app, "Wed, 30 December 2026");
        assert_eq!(app.view, View::Leave);
        press(&mut app, KeyCode::Enter);
        assert!(app.editing.is_none());
        assert_eq!((app.lv.start, app.lv.end, app.lv.partial), (dec(30), dec(30), dec(30)));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('e'));
        press_mod(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        type_str(&mut app, "2027-01-02");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.lv.end, NaiveDate::from_ymd_opt(2027, 1, 2).unwrap());
        // A half day outside the range is refused and keeps editing.
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('e'));
        press_mod(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        type_str(&mut app, "5 Jan 2027");
        press(&mut app, KeyCode::Enter);
        assert!(app.editing.is_some() && app.status.tone == Tone::Error);
        press(&mut app, KeyCode::Esc);
        assert!(app.editing.is_none() && !app.should_quit);
        // End before Start pulls Start back; `t` resets to today.
        app.lv.field = LeaveField::End;
        for _ in 0..5 {
            press(&mut app, KeyCode::Left);
        }
        assert_eq!((app.lv.start, app.lv.end), (dec(28), dec(28)));
        press(&mut app, KeyCode::Char('t'));
        assert_eq!((app.lv.start, app.lv.end, app.lv.partial), (thu(), thu(), thu()));
    }

    #[test]
    fn leave_reason_takes_typing_paste_and_clipboard() {
        let mut app = leave_app();
        // Cmd+V (bracketed paste) lands in Reason from any row.
        app.handle_paste("Smart India\r\nHackathon\n");
        assert_eq!(app.lv.field, LeaveField::Reason);
        assert_eq!(app.lv.reason.value(), "Smart India Hackathon");
        // Digits, q and space are text here, not view switches or quit.
        type_str(&mut app, " 2q");
        assert_eq!(app.lv.reason.value(), "Smart India Hackathon 2q");
        assert!(app.view == View::Leave && !app.should_quit);
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Delete);
        assert_eq!(app.lv.reason.value(), "mart India Hackathon 2");
        press(&mut app, KeyCode::End);
        press_mod(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(app.lv.reason.value(), "mart India Hackathon ", "ctrl keys edit the field");
        press_mod(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        // Ctrl+V reads the clipboard; Ctrl+Y copies.
        clipboard::set_fake(Some("Robotics\nnationals"));
        press_mod(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert_eq!(app.lv.reason.value(), "Robotics nationals");
        clipboard::set_fake(None);
        press_mod(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert_eq!(clipboard::paste().unwrap(), "Robotics nationals");
        // Ctrl+V from another row also pastes (and focuses Reason).
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.lv.field, LeaveField::Submit, "esc leaves the field");
        assert!(!app.should_quit);
        clipboard::set_fake(Some(" at IIT"));
        press_mod(&mut app, KeyCode::Char('v'), KeyModifiers::CONTROL);
        assert_eq!((app.lv.field, app.lv.reason.value()), (LeaveField::Reason, "Robotics nationals at IIT"));
        // ↑/↓ and ↵ leave the field; tab still switches views.
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.lv.field, LeaveField::Submit);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.lv.field, LeaveField::Reason);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.view, View::Timetable);
    }

    fn lv_periods(app: &mut App) {
        app.lv_periods_cache.insert(app.lv.range(), day_periods());
    }

    #[test]
    fn leave_submit_validates_and_builds_each_scope() {
        let mut app = leave_app();
        // Reason missing.
        app.lv.field = LeaveField::Submit;
        press(&mut app, KeyCode::Enter);
        assert!(app.lv.error.as_ref().unwrap().contains("reason"), "{:?}", app.lv.error);
        app.handle_paste("Hackathon at IIT");
        assert!(app.lv.error.is_none(), "editing clears the error");

        // Full day.
        let p = serde_json::to_value(app.lv_payload().unwrap()).unwrap();
        assert_eq!(
            (p["LvTy"].as_str(), p["FrDt"].as_str(), p["ToDt"].as_str(), p["PtAb"].as_str(), p["Sson"].as_str()),
            (Some("OD"), Some("2026-12-17"), Some("2026-12-17"), Some(""), Some(""))
        );
        assert_eq!((p["periods"].clone(), p["GateOutPass"].clone()), (json!([]), json!(false)));
        assert_eq!((p["Type"].as_str(), p["stuId"].as_str()), (Some("parent"), Some("S1")));

        // Half day: PtAb + Sson.
        app.lv.scope = LeaveScope::HalfDay;
        app.lv.end = dec(19);
        app.lv.partial = dec(19);
        app.lv.session = Session::Pm;
        let p = serde_json::to_value(app.lv_payload().unwrap()).unwrap();
        assert_eq!((p["PtAb"].as_str(), p["Sson"].as_str(), p["ToDt"].as_str()), (Some("2026-12-19"), Some("PM"), Some("2026-12-19")));

        // Period-wise: waits for periods, then needs ≥ 1.
        app.lv.scope = LeaveScope::PeriodWise;
        assert!(app.lv_payload().unwrap_err().contains("loading"));
        app.lv_periods_errors.insert(app.lv.range(), "HTTP 500".into());
        assert!(app.lv_payload().unwrap_err().contains("r retries"));
        app.lv_periods_errors.clear();
        lv_periods(&mut app);
        assert!(app.lv_payload().unwrap_err().contains("at least one period"));
        app.lv.field = LeaveField::Periods;
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.lv_selected_ids(), ["P2"]);
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.lv_selected_ids().len(), 5, "a selects all");
        press(&mut app, KeyCode::Char('a'));
        assert!(app.lv_selected_ids().is_empty(), "a again clears");
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        let p = serde_json::to_value(app.lv_payload().unwrap()).unwrap();
        assert_eq!(p["periods"], json!(["P2", "P3"]));
        assert_eq!((p["PtAb"].as_str(), p["Sson"].as_str()), (Some(""), Some("")));
        // ↓ past the last period moves on to Reason.
        for _ in 0..3 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(app.lv.field, LeaveField::Reason);

        // ctrl+s submits from anywhere on the form; no client in tests → "Not connected".
        press(&mut app, KeyCode::Esc);
        app.lv.field = LeaveField::Type;
        press_mod(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(app.view, View::Leave, "ctrl+s doesn't jump to Run here");
        assert!(app.lv.error.as_ref().unwrap().contains("Not connected"));
        assert!(!app.busy);
    }

    #[test]
    fn leave_applied_toasts_clears_reason_and_refreshes_recent() {
        let mut app = leave_app();
        app.handle_paste("Hackathon");
        app.lv.submitting = true;
        press(&mut app, KeyCode::Char('z'));
        assert_eq!(app.lv.reason.value(), "Hackathon", "keys ignored while submitting");
        app.handle_worker_event(WorkerEvent::LeaveApplied {
            leave: "OD".into(),
            when: date_words(thu()),
            result: Err("Cannot apply on a holiday. [DAY_IS_HOLIDAY]".into()),
            refreshed: None,
        });
        assert!(!app.lv.submitting && app.lv.error.as_ref().unwrap().contains("holiday"));
        assert_eq!(app.lv.reason.value(), "Hackathon", "reason kept to retry");
        assert_eq!(app.toast.as_ref().unwrap().tone, Tone::Error);

        app.lv.submitting = true;
        app.handle_worker_event(WorkerEvent::LeaveApplied {
            leave: "OD".into(),
            when: date_words(thu()),
            result: Ok("LV9".into()),
            refreshed: Some(LeaveBook {
                passes: vec![record("p1", "2026-12-19T01:00:00Z", "SUB", "SUB")],
                leaves: vec![leave_rec("L0", "2026-12-01", "Approved", false), leave_rec("LV9", "2026-12-17", "Submitted", true)],
            }),
        });
        let t = app.toast.as_ref().unwrap();
        assert_eq!((t.tone, t.text.as_str()), (Tone::Success, "Applied OD for Thu, 17 Dec 2026"));
        assert_eq!(app.lv.reason.value(), "", "reason cleared");
        assert_eq!(app.leaves[0].id, "LV9", "newest first, straight into Recent");
        assert_eq!(app.passes.len(), 1, "passes come from the same call");
    }

    #[test]
    fn cancelling_a_submitted_leave_asks_first() {
        let mut app = leave_app();
        app.set_leaves(vec![
            leave_rec("A", "2026-12-01", "Approved", true),
            leave_rec("S", "2026-12-18", "Submitted", true),
            leave_rec("X", "2026-12-10", "Cancelled", true),
        ]);
        assert_eq!(app.leaves.iter().map(|l| l.id.as_str()).collect::<Vec<_>>(), ["S", "X", "A"]);
        // ↓ past Apply (or l) enters Recent.
        app.lv.field = LeaveField::Submit;
        press(&mut app, KeyCode::Down);
        assert_eq!(app.lv.field, LeaveField::Recent);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('c'));
        assert!(app.confirm_leave_cancel.is_none(), "cancelled leaves can't be cancelled");
        assert!(app.toast.as_ref().unwrap().text.contains("already cancelled"));
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Char('c'));
        assert!(app.confirm_leave_cancel.is_none() && app.toast.as_ref().unwrap().text.contains("Approved"));
        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Char('c'));
        assert_eq!(app.confirm_leave_cancel.as_ref().map(|r| r.id.as_str()), Some("S"));
        press(&mut app, KeyCode::Char('n'));
        assert!(app.confirm_leave_cancel.is_none() && !app.lv.cancelling);
        assert_eq!(app.status.text, "Kept the leave.");

        // y runs GET /api/Leave/changeStus/S/R-S — here against a closed local port.
        app.client = Some(CamuClient::new("http://127.0.0.1:9").unwrap());
        press(&mut app, KeyCode::Char('c'));
        press(&mut app, KeyCode::Char('y'));
        assert!(app.confirm_leave_cancel.is_none() && app.lv.cancelling);
        let started = Instant::now();
        while app.lv.cancelling && started.elapsed().as_secs() < 20 {
            thread::sleep(std::time::Duration::from_millis(20));
            app.on_tick();
        }
        assert!(!app.lv.cancelling);
        assert!(app.toast.as_ref().unwrap().text.starts_with("Cancel failed"), "{}", app.toast.as_ref().unwrap().text);

        app.handle_worker_event(WorkerEvent::LeaveCancelled {
            what: "OD for Fri 18 Dec".into(),
            result: Ok(()),
            refreshed: Some(LeaveBook { passes: Vec::new(), leaves: vec![leave_rec("S", "2026-12-18", "Cancelled", false)] }),
        });
        assert_eq!(app.toast.as_ref().unwrap().text, "Cancelled OD for Fri 18 Dec");
        assert_eq!(app.leaves[0].status, "Cancelled");
        // Up from the first row goes back to Apply; esc too.
        press(&mut app, KeyCode::Up);
        assert_eq!(app.lv.field, LeaveField::Submit);
        press(&mut app, KeyCode::Char('l'));
        press(&mut app, KeyCode::Esc);
        assert!(app.lv.field == LeaveField::Submit && !app.should_quit);
    }

    #[test]
    fn leave_periods_are_debounced_and_cached() {
        let mut app = leave_app();
        app.client = Some(CamuClient::new("http://127.0.0.1:9").unwrap());
        app.lv.field = LeaveField::Scope;
        press(&mut app, KeyCode::Left);
        assert_eq!(app.lv.scope, LeaveScope::PeriodWise);
        app.lv.field = LeaveField::Start;
        // Holding → : no fetch while stepping.
        for _ in 0..3 {
            press(&mut app, KeyCode::Right);
            app.on_tick();
        }
        assert!(app.lv_periods_inflight.is_empty(), "debounced");
        app.lv.nav_at = Some(Instant::now() - std::time::Duration::from_millis(300));
        app.on_tick();
        assert_eq!(app.lv_periods_inflight.len(), 1);
        assert!(app.lv_periods_inflight.contains(&(dec(20), dec(20))));
        app.on_tick();
        assert_eq!(app.lv_periods_inflight.len(), 1, "one request per range");
        // A cached range is reused without a request.
        app.lv_periods_cache.insert((dec(21), dec(21)), day_periods());
        press(&mut app, KeyCode::Right);
        app.lv.nav_at = None;
        app.on_tick();
        assert!(matches!(app.lv_periods_state(), Fetch::Ready(p) if p.len() == 5));
        assert!(!app.lv_periods_inflight.contains(&(dec(21), dec(21))));
    }

    #[test]
    fn enabling_cron_without_creds_is_blocked() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        app.toggle_cron();
        assert!(!app.busy);
        assert_eq!(app.status.tone, Tone::Warn);
    }

    // ───────────────────────────── command palette ─────────────────────────────

    fn ctrl_p(app: &mut App) {
        press_mod(app, KeyCode::Char('p'), KeyModifiers::CONTROL);
    }

    fn palette_titles(app: &App) -> Vec<String> {
        app.palette_items().into_iter().map(|i| i.cmd.title).collect()
    }

    #[test]
    fn ctrl_p_toggles_the_palette_and_esc_closes_it_cleanly() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        ctrl_p(&mut app);
        assert!(app.palette.is_some(), "ctrl+p opens");
        let all = palette_titles(&app);
        assert_eq!(all.len(), app.palette_catalog().len(), "empty query lists every command");
        assert_eq!(all[0], "Go to Run");
        ctrl_p(&mut app);
        assert!(app.palette.is_none(), "ctrl+p again closes");

        ctrl_p(&mut app);
        type_str(&mut app, "qu");
        press(&mut app, KeyCode::Esc);
        assert!(app.palette.is_none() && !app.should_quit, "esc closes without running Quit");
        assert_eq!(app.view, View::Run);

        // Typing in the palette never reaches the view underneath (`2` would switch views).
        ctrl_p(&mut app);
        type_str(&mut app, "2q");
        assert_eq!(app.view, View::Run);
        assert!(!app.should_quit);
        assert_eq!(app.palette.as_ref().unwrap().input.value(), "2q");

        // Help closes when the palette opens; the login screen has no palette.
        press(&mut app, KeyCode::Esc);
        app.show_help = true;
        ctrl_p(&mut app);
        assert!(app.palette.is_some() && !app.show_help);
        press(&mut app, KeyCode::Esc);
        app.screen = Screen::Login;
        ctrl_p(&mut app);
        assert!(app.palette.is_none());
    }

    #[test]
    fn palette_typing_tokyo_applies_and_persists_the_theme() {
        use crate::theme::Theme;
        let (mut app, dir) = test_app();
        signed_in(&mut app);
        ctrl_p(&mut app);
        let theme_row = app.palette_items().into_iter().find(|i| i.cmd.title == "Theme: Default").unwrap();
        assert!(theme_row.cmd.active, "the active theme is marked");
        type_str(&mut app, "tokyo");
        let items = app.palette_items();
        assert_eq!(items[0].cmd.title, "Theme: Tokyo Night");
        assert_eq!(items[0].indices, vec![7, 8, 9, 10, 11], "highlights T-o-k-y-o");
        press(&mut app, KeyCode::Enter);
        assert!(app.palette.is_none(), "↵ runs and closes");
        assert_eq!(app.config.theme, Theme::TokyoNight);
        assert_eq!(crate::config::load_from(&dir).0.theme, Theme::TokyoNight, "saved to config.json");
        assert_eq!(app.toast.as_ref().unwrap().text, "Saved theme · Tokyo Night");
        ctrl_p(&mut app);
        let active: Vec<_> = app.palette_items().into_iter().filter(|i| i.cmd.active && i.cmd.category == palette::Category::Theme).collect();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].cmd.title, "Theme: Tokyo Night");
    }

    #[test]
    fn palette_subject_opens_its_attendance_log() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        ctrl_p(&mut app);
        assert!(!palette_titles(&app).iter().any(|t| t.starts_with("Attendance:")), "no subjects before attendance loads");
        press(&mut app, KeyCode::Esc);
        app.handle_worker_event(WorkerEvent::AttendanceLoaded(Ok(attendance())));
        ctrl_p(&mut app);
        let titles = palette_titles(&app);
        assert!(titles.contains(&"Attendance: Operating Systems (70.0% · attend +6)".to_string()), "{titles:?}");
        assert!(titles.contains(&"Attendance: Professional Ethics (0.0% · no classes)".to_string()), "{titles:?}");
        type_str(&mut app, "operating");
        assert_eq!(app.palette_items()[0].cmd.category, palette::Category::Subject);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.view, View::Attendance);
        assert_eq!(app.att_idx, 1);
        assert_eq!(app.att_log.as_ref().map(|l| l.subject.id.as_str()), Some("sub-os"), "log open for that subject");
    }

    #[test]
    fn palette_navigation_paste_and_actions() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        ctrl_p(&mut app);
        let n = app.palette_items().len();
        press(&mut app, KeyCode::Up);
        assert_eq!(app.palette.as_ref().unwrap().selected, n - 1, "↑ wraps to the last command");
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.palette.as_ref().unwrap().selected, 0, "tab wraps back to the first");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.palette.as_ref().unwrap().selected, 1);
        // Typing resets the highlight to the best match.
        app.handle_paste("timetable week\n");
        assert_eq!(app.palette.as_ref().unwrap().input.value(), "timetable week");
        assert_eq!(app.palette.as_ref().unwrap().selected, 0);
        assert!(palette_titles(&app)[0].starts_with("Toggle Timetable Day / Week"), "{:?}", palette_titles(&app));
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.view, app.tt_mode), (View::Timetable, TtMode::Week));

        // No matches: ↵ just closes.
        ctrl_p(&mut app);
        type_str(&mut app, "zzzz");
        assert!(app.palette_items().is_empty());
        press(&mut app, KeyCode::Enter);
        assert!(app.palette.is_none());
        assert_eq!(app.view, View::Timetable);

        // Go to / Apply Medical Leave / Reset dates / Cron title / Quit.
        let run = |app: &mut App, q: &str| {
            ctrl_p(app);
            type_str(app, q);
            press(app, KeyCode::Enter);
        };
        run(&mut app, "go def");
        assert_eq!(app.view, View::Defaults);
        run(&mut app, "medical");
        assert_eq!(app.view, View::Leave);
        assert_eq!(app.lv_leave().label(), "Medical Leave");
        assert_eq!(app.lv.field, LeaveField::Reason, "ready to type the reason");
        press(&mut app, KeyCode::Esc);
        app.start_date = "2026-12-01".into();
        app.dates_touched = true;
        run(&mut app, "reset dates");
        assert_eq!((app.view, app.start_date.as_str()), (View::Run, "2026-12-17"));
        ctrl_p(&mut app);
        assert!(palette_titles(&app).contains(&"Toggle weekly cron (currently OFF)".to_string()));
        press(&mut app, KeyCode::Esc);
        run(&mut app, "help");
        assert!(app.show_help);
        press(&mut app, KeyCode::Esc);
        run(&mut app, "quit");
        assert!(app.should_quit);
    }

    #[test]
    fn palette_waits_for_open_dialogs() {
        let (mut app, _) = test_app();
        signed_in(&mut app);
        app.confirm_cancel = Some(record("p1", "2026-12-19T01:00:00Z", "SUB", "SUB"));
        ctrl_p(&mut app);
        assert!(app.palette.is_none(), "the confirmation still needs an answer");
        // An inline edit is dropped for the palette.
        app.confirm_cancel = None;
        press(&mut app, KeyCode::Char('e'));
        assert!(app.editing.is_some());
        ctrl_p(&mut app);
        assert!(app.palette.is_some() && app.editing.is_none());
        // ctrl+v pastes into the query (clipboard unavailable in tests → a toast, never a panic).
        press_mod(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
        assert!(app.palette.is_some());
    }
}
