use crate::api::{build_payload, format_camu_iso, login_or_restore_book, parse_flexible_time};
use crate::config::{self, Config};
use chrono::{Datelike, Duration, Local, NaiveDate};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub const CRON_MARKER: &str = "# camu-gatepass-tui-weekly";
pub const CRON_SCHEDULE: &str = "0 14 * * 4"; // Every Thursday at 2:00 PM IST

#[derive(Debug, Clone)]
pub struct CronStatus {
    pub enabled: bool,
    pub crontab_line: Option<String>,
    pub config: Config,
    pub has_saved_creds: bool,
    pub log_tail: Vec<String>,
}

pub fn config_dir() -> Result<PathBuf, String> {
    config::config_dir()
}

pub fn creds_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join("cron.env"))
}

pub fn log_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join("cron.log"))
}

pub(crate) fn save_credentials_to(path: &std::path::Path, base_url: &str, email: &str, password: &str) -> Result<(), String> {
    let escape = |v: &str| v.replace('\\', "\\\\").replace('"', "\\\"");
    let content = format!(
        "CAMU_BASE_URL=\"{}\"\nCAMU_EMAIL=\"{}\"\nCAMU_PASSWORD=\"{}\"\n",
        escape(base_url.trim()),
        escape(email.trim()),
        escape(password),
    );
    config::write_private_atomic(path, content.as_bytes())
}

pub fn save_credentials(base_url: &str, email: &str, password: &str) -> Result<(), String> {
    save_credentials_to(&creds_path()?, base_url, email, password)
}

pub fn resolve_binary_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("Could not resolve binary path: {e}"))?;
    // If running via `cargo run` (target/debug/...), prefer sibling target/release binary if it exists
    if let Some(target_dir) = exe.parent().and_then(|p| p.parent()) {
        let release_bin = target_dir.join("release").join("camu");
        if release_bin.is_file() {
            return Ok(release_bin);
        }
    }
    Ok(exe)
}

fn read_crontab() -> Result<String, String> {
    let output = Command::new("crontab")
        .arg("-l")
        .output()
        .map_err(|e| format!("Failed invoking crontab -l: {e}"))?;

    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("no crontab for") {
        return Ok(String::new());
    }
    Err(format!("crontab -l failed: {}", stderr.trim()))
}

fn write_crontab(contents: &str) -> Result<(), String> {
    if contents.trim().is_empty() {
        let status = Command::new("crontab")
            .arg("-r")
            .status()
            .map_err(|e| format!("Failed invoking crontab -r: {e}"))?;
        if status.success() {
            return Ok(());
        }
        // Fallback: install an empty crontab if -r returned non-zero
    }

    let mut child = Command::new("crontab")
        .arg("-")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed spawning crontab -: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(contents.as_bytes())
            .map_err(|e| format!("Failed piping crontab: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("Failed waiting for crontab: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Failed installing crontab: {}", stderr.trim()));
    }
    Ok(())
}

pub fn build_crontab_line() -> Result<String, String> {
    let bin = resolve_binary_path()?;
    let log = log_path()?;
    Ok(format!(
        "{CRON_SCHEDULE} \"{}\" --run-weekly >> \"{}\" 2>&1 {CRON_MARKER}",
        bin.display(),
        log.display()
    ))
}

pub fn get_status() -> CronStatus {
    let current = read_crontab().unwrap_or_default();
    let crontab_line = current
        .lines()
        .find(|line| line.contains(CRON_MARKER) && !line.trim_start().starts_with('#'))
        .map(|s| s.to_string());
    let enabled = crontab_line.is_some();
    let config = config::load();
    let has_saved_creds = creds_path().map(|p| p.is_file()).unwrap_or(false);
    let log_tail = read_log_tail(20);

    CronStatus {
        enabled,
        crontab_line,
        config,
        has_saved_creds,
        log_tail,
    }
}

pub fn enable_cron(cfg: &Config, creds: Option<(&str, &str)>) -> Result<CronStatus, String> {
    config::save(cfg)?;
    if let Some((email, password)) = creds
        && !email.trim().is_empty()
        && !password.is_empty()
    {
        save_credentials(&cfg.base_url, email, password)?;
    }

    let existing = read_crontab()?;
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|line| !line.contains(CRON_MARKER))
        .map(|s| s.to_string())
        .collect();

    let new_line = build_crontab_line()?;
    lines.push(new_line);
    let mut updated = lines.join("\n");
    updated.push('\n');
    write_crontab(&updated)?;

    Ok(get_status())
}

pub fn disable_cron() -> Result<CronStatus, String> {
    let existing = read_crontab()?;
    let lines: Vec<&str> = existing
        .lines()
        .filter(|line| !line.contains(CRON_MARKER))
        .collect();
    let updated = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    write_crontab(&updated)?;
    Ok(get_status())
}

/// Next Thursday 2:00 PM run day plus the Fri..Thu window it covers.
pub fn next_run_window() -> (NaiveDate, NaiveDate, NaiveDate) {
    let now = Local::now();
    let today = now.date_naive();
    let cur_wd = today.weekday().num_days_from_monday() as i64; // Mon=0 .. Thu=3
    let mut days = (3 - cur_wd).rem_euclid(7);
    if days == 0 && now.time() >= chrono::NaiveTime::from_hms_opt(14, 0, 0).unwrap() {
        days = 7;
    }
    let next_thu = today + Duration::days(days);
    (next_thu, next_thu + Duration::days(1), next_thu + Duration::days(7))
}

pub fn next_thursday_2pm_label() -> String {
    let (next_thu, win_start, win_end) = next_run_window();
    format!(
        "Thu {} 2:00 PM IST  (covers {} → {})",
        next_thu.format("%d-%b-%Y"),
        win_start.format("%a %d-%b"),
        win_end.format("%a %d-%b"),
    )
}

pub fn compute_weekly_dates(today: NaiveDate, cfg: &Config) -> Vec<NaiveDate> {
    let start = today + Duration::days(cfg.start_offset_days);
    let count = cfg.num_days.clamp(1, 31);
    (0..count)
        .map(|i| start + Duration::days(i))
        .filter(|&d| cfg.day_filter.matches(d))
        .collect()
}

pub fn read_log_tail(max_lines: usize) -> Vec<String> {
    let Ok(path) = log_path() else {
        return Vec::new();
    };
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let lines: Vec<String> = content.lines().map(|s| s.to_string()).collect();
    let skip = lines.len().saturating_sub(max_lines);
    lines.into_iter().skip(skip).collect()
}

fn append_log_line(line: &str) {
    if let Ok(dir) = config_dir() {
        let _ = fs::create_dir_all(&dir);
    }
    if let Ok(path) = log_path()
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Runs the weekly batch headlessly (invoked by cron via `--run-weekly` or from TUI dry-run).
pub fn run_weekly_batch(dry_run: bool) -> Result<Vec<String>, String> {
    // Load saved cron credentials first (if present), without overriding explicit env vars
    if let Ok(p) = creds_path()
        && p.is_file()
    {
        let _ = dotenvy::from_path(p);
    }
    let cfg = config::load();
    let base_url = std::env::var("CAMU_BASE_URL").unwrap_or_else(|_| cfg.base_url.clone());
    let email = std::env::var("CAMU_EMAIL")
        .or_else(|_| std::env::var("CAMU_PARENT_EMAIL"))
        .map_err(|_| {
            "Missing CAMU_EMAIL. Toggle Cron ON from the TUI after logging in, or populate ~/.config/camu-gatepass-tui/cron.env."
                .to_string()
        })?;
    let password = std::env::var("CAMU_PASSWORD")
        .or_else(|_| std::env::var("CAMU_PARENT_PASSWORD"))
        .map_err(|_| "Missing CAMU_PASSWORD in ~/.config/camu-gatepass-tui/cron.env.".to_string())?;

    let from_t = parse_flexible_time(&cfg.from_time)?;
    let to_t = parse_flexible_time(&cfg.to_time)?;
    let today = Local::now().date_naive();
    let dates = compute_weekly_dates(today, &cfg);

    let (client, ctx, book, _reused) = login_or_restore_book(&base_url, &email, &password)?;
    let existing = book.passes;
    let active_dates: HashSet<String> = existing
        .iter()
        .filter(|r| r.is_active())
        .filter_map(|r| r.start_date_prefix().map(|s| s.to_string()))
        .collect();
    let pending_by_date: std::collections::HashMap<String, String> = existing
        .iter()
        .filter(|r| r.needs_parent_approval())
        .filter_map(|r| r.start_date_prefix().map(|d| (d.to_string(), r.id.clone())))
        .collect();
    let mut existing_ids: HashSet<String> = existing
        .iter()
        .filter(|r| !r.id.is_empty())
        .map(|r| r.id.clone())
        .collect();

    let stamp = Local::now().format("%Y-%m-%d %H:%M:%S %Z");
    let mut lines = Vec::new();
    let header = format!(
        "[{stamp}] Weekly {}run for {} ({} date(s): {}..{}, type={})",
        if dry_run { "DRY " } else { "" },
        ctx.student_name,
        dates.len(),
        dates.first().map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default(),
        dates.last().map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default(),
        cfg.pass_cd
    );
    lines.push(header);

    let auto_approve = cfg.auto_approve && ctx.user_type == "parent";
    let mut created = 0usize;
    let mut approved = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;

    let mut did_request = false;
    for date in dates {
        let date_str = date.format("%Y-%m-%d").to_string();
        if auto_approve && let Some(pending_id) = pending_by_date.get(&date_str) {
            if dry_run {
                lines.push(format!(
                    "  WOULD APPROVE {date_str} ({}) — existing pending pass ({pending_id})",
                    date.format("%a")
                ));
            } else {
                if did_request {
                    std::thread::sleep(std::time::Duration::from_millis(350));
                }
                did_request = true;
                match client.approve_gatepass(&ctx, pending_id) {
                    Ok(_) => {
                        approved += 1;
                        lines.push(format!(
                            "  APPR {date_str} ({}) — approved existing pending pass ({pending_id})",
                            date.format("%a")
                        ));
                    }
                    Err(e) => {
                        failed += 1;
                        lines.push(format!(
                            "  FAIL {date_str} ({}) — approve pending ({pending_id}) failed: {e}",
                            date.format("%a")
                        ));
                    }
                }
            }
            continue;
        }
        if cfg.skip_existing && active_dates.contains(&date_str) {
            skipped += 1;
            lines.push(format!("  SKIP {date_str} ({}) — approved pass already exists", date.format("%a")));
            continue;
        }
        let frdt_iso = format_camu_iso(date, from_t);
        let todt_iso = format_camu_iso(date, to_t);
        if dry_run {
            lines.push(format!(
                "  WOULD APPLY {date_str} ({}) {frdt_iso} -> {todt_iso} (reason={:?}, auto_approve={auto_approve})",
                date.format("%a"),
                cfg.reason
            ));
            continue;
        }

        if did_request {
            std::thread::sleep(std::time::Duration::from_millis(350));
        }
        did_request = true;
        let payload = build_payload(&ctx, &cfg.pass_cd, frdt_iso.clone(), todt_iso.clone(), &cfg.reason);
        match client.create_gatepass(&payload) {
            Ok(crt_data) => {
                created += 1;
                if auto_approve {
                    match client.resolve_created_gatepass_id(
                        &ctx.stu_id,
                        &crt_data,
                        &mut existing_ids,
                        &frdt_iso,
                        &todt_iso,
                        &cfg.reason,
                    ) {
                        Ok(Some(id)) => match client.approve_gatepass(&ctx, &id) {
                            Ok(_) => {
                                approved += 1;
                                lines.push(format!(
                                    "  OK   {date_str} ({}) — created & parent-approved ({id})",
                                    date.format("%a")
                                ));
                            }
                            Err(e) => {
                                failed += 1;
                                lines.push(format!(
                                    "  WARN {date_str} — created ({id}), approve failed: {e}"
                                ));
                            }
                        },
                        Ok(None) => {
                            failed += 1;
                            lines.push(format!("  WARN {date_str} — created, could not find _id to approve"));
                        }
                        Err(e) => {
                            failed += 1;
                            lines.push(format!("  WARN {date_str} — created, list failed: {e}"));
                        }
                    }
                } else {
                    lines.push(format!("  OK   {date_str} ({}) — created", date.format("%a")));
                }
            }
            Err(e) => {
                failed += 1;
                lines.push(format!("  FAIL {date_str} ({}) — {e}", date.format("%a")));
            }
        }
    }

    if !dry_run {
        lines.push(format!(
            "  DONE created={created} approved={approved} skipped={skipped} failed={failed}"
        ));
        for l in &lines {
            append_log_line(l);
        }
    }
    Ok(lines)
}

pub fn approve_all_pending_headless() -> Result<Vec<String>, String> {
    if let Ok(p) = creds_path()
        && p.is_file()
    {
        let _ = dotenvy::from_path(p);
    }
    let cfg = config::load();
    let base_url = std::env::var("CAMU_BASE_URL").unwrap_or_else(|_| cfg.base_url.clone());
    let email = std::env::var("CAMU_EMAIL")
        .or_else(|_| std::env::var("CAMU_PARENT_EMAIL"))
        .map_err(|_| "Missing CAMU_EMAIL. Sign in via `camu` first.".to_string())?;
    let password = std::env::var("CAMU_PASSWORD")
        .or_else(|_| std::env::var("CAMU_PARENT_PASSWORD"))
        .map_err(|_| "Missing CAMU_PASSWORD. Sign in via `camu` first.".to_string())?;

    let (client, ctx, book, _reused) = login_or_restore_book(&base_url, &email, &password)?;
    let all_passes = book.passes;
    if ctx.user_type != "parent" {
        return Err(format!("Parent login required to approve (got role={}).", ctx.user_type));
    }

    let pending: Vec<_> = all_passes
        .into_iter()
        .filter(|r| r.needs_parent_approval())
        .collect();

    if pending.is_empty() {
        return Ok(vec!["No pending gate passes awaiting parent approval.".to_string()]);
    }

    let mut lines = Vec::new();
    for rec in pending {
        let date = rec.start_date_prefix().unwrap_or(&rec.frdt);
        match client.approve_gatepass(&ctx, &rec.id) {
            Ok(_) => lines.push(format!("APPROVED {date} ({})", rec.id)),
            Err(e) => lines.push(format!("FAILED   {date} ({}): {e}", rec.id)),
        }
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::DayFilter;
    use chrono::Weekday;

    #[test]
    fn thursday_weekly_dates_cover_friday_to_thursday() {
        let thu = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        assert_eq!(thu.weekday(), Weekday::Thu);
        let cfg = Config::default();
        let dates = compute_weekly_dates(thu, &cfg);
        assert_eq!(dates.len(), 7);
        assert_eq!(dates[0], NaiveDate::from_ymd_opt(2026, 12, 18).unwrap()); // Fri
        assert_eq!(dates[6], NaiveDate::from_ymd_opt(2026, 12, 24).unwrap()); // Thu
    }

    #[test]
    fn weekly_dates_respect_shared_day_filter() {
        let thu = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let cfg = Config { day_filter: DayFilter::WeekendsOnly, ..Config::default() };
        let dates = compute_weekly_dates(thu, &cfg);
        assert_eq!(
            dates,
            vec![NaiveDate::from_ymd_opt(2026, 12, 19).unwrap(), NaiveDate::from_ymd_opt(2026, 12, 20).unwrap()]
        );
    }

    #[test]
    fn crontab_line_runs_weekly_with_marker() {
        let line = build_crontab_line().unwrap();
        assert!(line.starts_with(CRON_SCHEDULE));
        assert!(line.contains("--run-weekly"));
        assert!(line.ends_with(CRON_MARKER));
    }

    #[test]
    fn save_credentials_to_escapes_and_is_private_atomic() {
        let dir = crate::config::tests::temp_dir("cron-creds");
        let path = dir.join("cron.env");
        save_credentials_to(&path, "https://student.camu.in ", " user@example.com ", r#"p"a\ss"#).unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(
            content,
            "CAMU_BASE_URL=\"https://student.camu.in\"\nCAMU_EMAIL=\"user@example.com\"\nCAMU_PASSWORD=\"p\\\"a\\\\ss\"\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temp files left behind");
    }
}
