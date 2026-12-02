//! Cron expression matcher — replaces the Python `cron_match.py` script.
//!
//! Supports:
//! - Standard 5-field cron expressions
//! - `--since TIMESTAMP` mode: check if the schedule fired between a timestamp and now
//!
//! This eliminates the `python3` subprocess that v0 forks on every tick.

use anyhow::Context;
use chrono::{DateTime, Utc};
use cron::Schedule;
use std::str::FromStr;

/**
 * Parse a 5-field expression or an alias. The `cron` crate takes seconds first and a year last,
 * so the fields get `0` and `*` around them
 **/
pub fn schedule(expression: &str) -> anyhow::Result<Schedule> {
    let expanded =
        expand_alias(expression).with_context(|| format!("invalid cron alias: {expression}"))?;
    let fields = cron_crate_dow(&expanded)
        .with_context(|| format!("invalid cron expression: {expression}"))?;
    Schedule::from_str(&format!("0 {fields} *"))
        .with_context(|| format!("invalid cron expression: {expression}"))
}

/**
 * Rewrite the day of week field for the `cron` crate, which counts Sunday to Saturday as 1 to 7.
 * Crontab counts them 0 to 6 and also takes 7 as Sunday, so a number passed as written runs one
 * day early. Names, `*` and `?` mean the same days in both and stay as they are. Text that is
 * not 5 fields comes back unchanged
 **/
fn cron_crate_dow(expression: &str) -> anyhow::Result<String> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    let [minute, hour, dom, month, dow] = fields[..] else {
        return Ok(expression.to_string());
    };
    let mut parts = Vec::new();
    for part in dow.split(',') {
        if !part.starts_with(|ch: char| ch.is_ascii_digit()) {
            parts.push(part.to_string());
            continue;
        }
        let days = crontab_days(part).with_context(|| format!("invalid day of week: {part}"))?;
        parts.extend(days.iter().map(|day| (day + 1).to_string()));
    }
    Ok(format!("{minute} {hour} {dom} {month} {}", parts.join(",")))
}

/// The days one numeric part names, as crontab numbers 0 to 6. `None` for a number over 7,
/// a range that runs backwards or a step of 0
fn crontab_days(part: &str) -> Option<Vec<u8>> {
    let (range, step) = match part.split_once('/') {
        Some((range, step)) => (range, Some(step.parse::<usize>().ok()?)),
        None => (part, None),
    };
    let (lo, hi) = if let Some((lo, hi)) = range.split_once('-') {
        (lo.parse::<u8>().ok()?, hi.parse::<u8>().ok()?)
    } else {
        let day = range.parse::<u8>().ok()?;
        // `3/2` runs from day 3 to the end of the week
        (day, if step.is_some() { day.max(6) } else { day })
    };
    if lo > hi || hi > 7 || step == Some(0) {
        return None;
    }
    let mut days = Vec::new();
    for day in (lo..=hi).step_by(step.unwrap_or(1)).map(|day| day % 7) {
        if !days.contains(&day) {
            days.push(day);
        }
    }
    Some(days)
}

/// Expand cron alias strings (like `@hourly`, `@daily 9:30`) into standard
/// 5-field cron expressions.  Unrecognized strings are returned unchanged.
///
/// | Alias      | Parameter     | Example        | Expands to      |
/// |------------|---------------|----------------|-----------------|
/// | `@hourly`  | minute 0-59   | `@hourly 30`   | `30 * * * *`    |
/// | `@hourly`  | none          | `@hourly`      | `0 * * * *`     |
/// | `@daily`   | hour          | `@daily 9`     | `0 9 * * *`     |
/// | `@daily`   | hour:min      | `@daily 9:30`  | `30 9 * * *`    |
/// | `@daily`   | none          | `@daily`       | `0 0 * * *`     |
/// | `@weekly`  | day (0=Sun)   | `@weekly 1`    | `0 0 * * 1`     |
/// | `@weekly`  | none          | `@weekly`      | `0 0 * * 0`     |
/// | `@monthly` | day-of-month  | `@monthly 15`  | `0 0 15 * *`    |
/// | `@monthly` | none          | `@monthly`     | `0 0 1 * *`     |
/// | `@yearly`  | month-day     | `@yearly 3-15` | `0 0 15 3 *`    |
/// | `@yearly`  | none          | `@yearly`      | `0 0 1 1 *`     |
///
/// Returns an error if a parameter is present but not a valid number, or is
/// out of the accepted range for that field.
pub fn expand_alias(s: &str) -> anyhow::Result<String> {
    let s = s.trim();
    let (alias, param) = match s.split_once(char::is_whitespace) {
        Some((a, p)) => (a, p.trim()),
        None => (s, ""),
    };
    match alias {
        "@hourly" => {
            if param.is_empty() {
                return Ok("0 * * * *".to_string());
            }
            let min = parse_field(param, "minute", alias)?;
            check_range(min, "minute", alias, 0, 59)?;
            Ok(format!("{min} * * * *"))
        }
        "@daily" => {
            if param.is_empty() {
                return Ok("0 0 * * *".to_string());
            }
            if let Some((h, m)) = param.split_once(':') {
                let hour = parse_field(h, "hour", alias)?;
                let min = parse_field(m, "minute", alias)?;
                check_range(hour, "hour", alias, 0, 23)?;
                check_range(min, "minute", alias, 0, 59)?;
                Ok(format!("{min} {hour} * * *"))
            } else {
                let hour = parse_field(param, "hour", alias)?;
                check_range(hour, "hour", alias, 0, 23)?;
                Ok(format!("0 {hour} * * *"))
            }
        }
        "@weekly" => {
            if param.is_empty() {
                return Ok("0 0 * * 0".to_string());
            }
            let day = parse_field(param, "day-of-week", alias)?;
            check_range(day, "day-of-week", alias, 0, 7)?;
            Ok(format!("0 0 * * {day}"))
        }
        "@monthly" => {
            if param.is_empty() {
                return Ok("0 0 1 * *".to_string());
            }
            let dom = parse_field(param, "day-of-month", alias)?;
            check_range(dom, "day-of-month", alias, 1, 31)?;
            Ok(format!("0 0 {dom} * *"))
        }
        "@yearly" => {
            if param.is_empty() {
                return Ok("0 0 1 1 *".to_string());
            }
            if let Some((m, d)) = param.split_once('-') {
                let month = parse_field(m, "month", alias)?;
                let dom = parse_field(d, "day-of-month", alias)?;
                check_range(month, "month", alias, 1, 12)?;
                check_range(dom, "day-of-month", alias, 1, 31)?;
                Ok(format!("0 0 {dom} {month} *"))
            } else {
                anyhow::bail!(
                    "invalid @yearly alias parameter: '{param}' (expected month-day, e.g. '3-15')"
                );
            }
        }
        _ => Ok(s.to_string()),
    }
}

fn parse_field(raw: &str, field: &str, alias: &str) -> anyhow::Result<u8> {
    raw.parse()
        .with_context(|| format!("invalid {field} in {alias} alias: '{raw}'"))
}

fn check_range(value: u8, field: &str, alias: &str, lo: u8, hi: u8) -> anyhow::Result<()> {
    anyhow::ensure!(
        (lo..=hi).contains(&value),
        "{field} out of range in {alias} alias: {value} (must be {lo}-{hi})"
    );
    Ok(())
}

/// Check if a cron expression matches now, or (with `since`) has matched
/// at any point between `since` and now.
///
/// Returns `true` if the cron fired, `false` otherwise.
pub fn check(expression: &str, since: Option<&str>) -> anyhow::Result<bool> {
    let schedule = schedule(expression)?;

    let now = Utc::now();

    if let Some(since_str) = since {
        let since_dt = parse_timestamp(since_str)
            .with_context(|| format!("invalid --since timestamp: {since_str}"))?;

        // Cap at 24 hours to prevent runaway catch-up
        let cap = now - chrono::Duration::hours(24);
        let effective_since = if since_dt < cap { cap } else { since_dt };

        // Check if any occurrence falls between since and now
        Ok(schedule
            .after(&effective_since)
            .take_while(|dt| *dt <= now)
            .next()
            .is_some())
    } else {
        // Check if the schedule matches the current minute.
        // We look for the next occurrence after 1 minute ago — if it falls
        // within the current minute, the schedule is firing now.
        let one_min_ago = now - chrono::Duration::minutes(1);
        let next = schedule.after(&one_min_ago).next();
        match next {
            Some(dt) => {
                let diff = now.signed_duration_since(dt);
                Ok(diff >= chrono::Duration::zero() && diff < chrono::Duration::minutes(1))
            }
            None => Ok(false),
        }
    }
}

/// Parse a timestamp string (ISO 8601 or common formats).
fn parse_timestamp(s: &str) -> anyhow::Result<DateTime<Utc>> {
    // Try ISO 8601 first
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }
    // Try without timezone (assume UTC)
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        return Ok(dt.and_utc());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return Ok(dt.and_utc());
    }
    anyhow::bail!("unrecognized timestamp format: {s}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Datelike;
    use chrono::TimeZone;
    use chrono::Timelike;

    #[test]
    fn every_minute_matches_now() {
        // "* * * * *" should always match the current minute
        let result = check("* * * * *", None).unwrap();
        assert!(result);
    }

    #[test]
    fn impossible_schedule_does_not_match() {
        // Feb 30 never exists
        let result = check("0 0 30 2 *", None).unwrap();
        assert!(!result);
    }

    #[test]
    fn since_mode_catches_recent_fire() {
        // Every minute, since 5 minutes ago — should have fired
        let five_min_ago = (Utc::now() - chrono::Duration::minutes(5))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let result = check("* * * * *", Some(&five_min_ago)).unwrap();
        assert!(result);
    }

    #[test]
    fn since_mode_caps_at_24h() {
        // Since 48 hours ago, but cap is 24h — should still work
        let old = (Utc::now() - chrono::Duration::hours(48))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let result = check("* * * * *", Some(&old)).unwrap();
        assert!(result);
    }

    #[test]
    fn invalid_expression_errors() {
        let result = check("not a cron", None);
        assert!(result.is_err());
    }

    #[test]
    fn invalid_since_timestamp_errors() {
        let result = check("* * * * *", Some("not-a-date"));
        assert!(result.is_err());
    }

    #[test]
    fn sunday_as_zero_parses() {
        // Standard cron uses 0 for Sunday; the cron crate uses 1-7 (1=Mon, 7=Sun)
        let result = check("0 20 * * 0", None);
        assert!(
            result.is_ok(),
            "DOW=0 (Sunday) should be accepted: {result:?}"
        );
    }

    #[test]
    fn sunday_as_seven_still_works() {
        let result = check("0 20 * * 7", None);
        assert!(
            result.is_ok(),
            "DOW=7 (Sunday) should be accepted: {result:?}"
        );
    }

    #[test]
    fn dow_zero_in_list_parses() {
        // e.g. "every Sunday and Wednesday"
        let result = check("0 20 * * 0,3", None);
        assert!(
            result.is_ok(),
            "DOW=0 in list should be accepted: {result:?}"
        );
    }

    #[test]
    fn dow_range_starting_at_zero_parses() {
        // "0-5" = Sunday through Friday in standard cron
        let result = check("0 9 * * 0-5", None);
        assert!(result.is_ok(), "DOW range 0-5 should parse: {result:?}");
    }

    #[test]
    fn dow_range_zero_to_four_parses() {
        // "0-4" = Sunday through Thursday in standard cron
        let result = check("0 9 * * 0-4", None);
        assert!(result.is_ok(), "DOW range 0-4 should parse: {result:?}");
    }

    /// The crontab day numbers `expression` runs on in one week, Sunday is 0
    fn days_of(expression: &str) -> Vec<u32> {
        // 2026-03-22 is a Sunday
        let week =
            Utc.with_ymd_and_hms(2026, 3, 22, 0, 0, 0).unwrap() - chrono::Duration::seconds(1);
        let mut days: Vec<u32> = schedule(expression)
            .unwrap()
            .after(&week)
            .take_while(|at| *at < week + chrono::Duration::days(7))
            .map(|at| at.weekday().num_days_from_sunday())
            .collect();
        days.dedup();
        days
    }

    #[test]
    fn each_day_of_week_number_runs_on_its_day() {
        for number in 0..=7 {
            assert_eq!(
                days_of(&format!("0 9 * * {number}")),
                [number % 7],
                "day of week {number}"
            );
        }
    }

    #[test]
    fn day_of_week_ranges_lists_and_names_run_on_their_days() {
        for (dow, days) in [
            ("1-5", vec![1, 2, 3, 4, 5]),
            ("MON-FRI", vec![1, 2, 3, 4, 5]),
            ("0-5", vec![0, 1, 2, 3, 4, 5]),
            ("0-4", vec![0, 1, 2, 3, 4]),
            ("5-7", vec![0, 5, 6]),
            ("0-6", vec![0, 1, 2, 3, 4, 5, 6]),
            ("0-7", vec![0, 1, 2, 3, 4, 5, 6]),
            ("0-0", vec![0]),
            ("0,3", vec![0, 3]),
            ("SUN,3", vec![0, 3]),
            ("1-5/2", vec![1, 3, 5]),
            ("3/2", vec![3, 5]),
            ("*/2", vec![0, 2, 4, 6]),
            ("*", vec![0, 1, 2, 3, 4, 5, 6]),
        ] {
            assert_eq!(
                days_of(&format!("0 9 * * {dow}")),
                days,
                "day of week {dow}"
            );
        }
        assert_eq!(days_of("@weekly 1"), [1]);
        assert_eq!(days_of("@weekly"), [0]);
    }

    #[test]
    fn a_day_of_week_out_of_range_is_an_error() {
        for dow in ["8", "0-8", "5-2", "1-5/0", "1-FRI", "3-"] {
            let err = schedule(&format!("0 9 * * {dow}")).unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!("invalid cron expression: 0 9 * * {dow}: invalid day of week: {dow}")
            );
        }
    }

    // --- expand_alias tests ---

    #[test]
    fn expand_alias_hourly_no_param() {
        assert_eq!(expand_alias("@hourly").unwrap(), "0 * * * *");
    }

    #[test]
    fn expand_alias_hourly_with_minute() {
        assert_eq!(expand_alias("@hourly 30").unwrap(), "30 * * * *");
    }

    #[test]
    fn expand_alias_daily_no_param() {
        assert_eq!(expand_alias("@daily").unwrap(), "0 0 * * *");
    }

    #[test]
    fn expand_alias_daily_with_hour() {
        assert_eq!(expand_alias("@daily 9").unwrap(), "0 9 * * *");
    }

    #[test]
    fn expand_alias_daily_with_hour_and_minute() {
        assert_eq!(expand_alias("@daily 9:30").unwrap(), "30 9 * * *");
    }

    #[test]
    fn expand_alias_weekly_no_param() {
        assert_eq!(expand_alias("@weekly").unwrap(), "0 0 * * 0");
    }

    #[test]
    fn expand_alias_weekly_with_day() {
        assert_eq!(expand_alias("@weekly 1").unwrap(), "0 0 * * 1");
    }

    #[test]
    fn expand_alias_monthly_no_param() {
        assert_eq!(expand_alias("@monthly").unwrap(), "0 0 1 * *");
    }

    #[test]
    fn expand_alias_monthly_with_day() {
        assert_eq!(expand_alias("@monthly 15").unwrap(), "0 0 15 * *");
    }

    #[test]
    fn expand_alias_yearly_no_param() {
        assert_eq!(expand_alias("@yearly").unwrap(), "0 0 1 1 *");
    }

    #[test]
    fn expand_alias_yearly_with_month_day() {
        assert_eq!(expand_alias("@yearly 3-15").unwrap(), "0 0 15 3 *");
    }

    #[test]
    fn expand_alias_passthrough_regular_cron() {
        assert_eq!(expand_alias("30 9 * * 1").unwrap(), "30 9 * * 1");
    }

    #[test]
    fn expand_alias_unknown_at_prefix_passthrough() {
        assert_eq!(expand_alias("@unknown").unwrap(), "@unknown");
    }

    #[test]
    fn expand_alias_check_integration_daily_9_30() {
        assert!(schedule("@daily 9:30").is_ok());
    }

    #[test]
    fn expand_alias_check_integration_weekly_monday() {
        assert!(schedule("@weekly 1").is_ok());
    }

    // --- expand_alias error cases ---

    #[test]
    fn expand_alias_hourly_invalid_param_errors() {
        assert!(expand_alias("@hourly abc").is_err());
    }

    #[test]
    fn expand_alias_hourly_out_of_range_errors() {
        assert!(expand_alias("@hourly 60").is_err());
    }

    #[test]
    fn expand_alias_daily_invalid_param_errors() {
        assert!(expand_alias("@daily abc").is_err());
    }

    #[test]
    fn expand_alias_daily_invalid_hour_colon_errors() {
        assert!(expand_alias("@daily abc:30").is_err());
    }

    #[test]
    fn expand_alias_daily_invalid_minute_colon_errors() {
        assert!(expand_alias("@daily 9:xyz").is_err());
    }

    #[test]
    fn expand_alias_daily_hour_out_of_range_errors() {
        assert!(expand_alias("@daily 24").is_err());
    }

    #[test]
    fn expand_alias_daily_minute_out_of_range_errors() {
        assert!(expand_alias("@daily 9:60").is_err());
    }

    #[test]
    fn expand_alias_weekly_invalid_param_errors() {
        assert!(expand_alias("@weekly foo").is_err());
    }

    #[test]
    fn expand_alias_weekly_out_of_range_errors() {
        assert!(expand_alias("@weekly 8").is_err());
    }

    #[test]
    fn expand_alias_monthly_invalid_param_errors() {
        assert!(expand_alias("@monthly bar").is_err());
    }

    #[test]
    fn expand_alias_monthly_out_of_range_errors() {
        assert!(expand_alias("@monthly 0").is_err());
    }

    #[test]
    fn expand_alias_yearly_invalid_param_no_dash_errors() {
        assert!(expand_alias("@yearly 3").is_err());
    }

    #[test]
    fn expand_alias_yearly_invalid_month_errors() {
        assert!(expand_alias("@yearly abc-15").is_err());
    }

    #[test]
    fn expand_alias_yearly_invalid_dom_errors() {
        assert!(expand_alias("@yearly 3-xyz").is_err());
    }

    #[test]
    fn expand_alias_yearly_month_out_of_range_errors() {
        assert!(expand_alias("@yearly 13-1").is_err());
    }

    fn alias_err(s: &str) -> String {
        expand_alias(s).unwrap_err().to_string()
    }

    #[test]
    fn expand_alias_error_messages_are_stable() {
        assert_eq!(
            alias_err("@hourly abc"),
            "invalid minute in @hourly alias: 'abc'"
        );
        assert_eq!(
            alias_err("@hourly 60"),
            "minute out of range in @hourly alias: 60 (must be 0-59)"
        );
        assert_eq!(
            alias_err("@daily abc"),
            "invalid hour in @daily alias: 'abc'"
        );
        assert_eq!(
            alias_err("@daily x:30"),
            "invalid hour in @daily alias: 'x'"
        );
        assert_eq!(
            alias_err("@daily 9:y"),
            "invalid minute in @daily alias: 'y'"
        );
        assert_eq!(
            alias_err("@daily 24"),
            "hour out of range in @daily alias: 24 (must be 0-23)"
        );
        assert_eq!(
            alias_err("@daily 24:5"),
            "hour out of range in @daily alias: 24 (must be 0-23)"
        );
        assert_eq!(
            alias_err("@daily 9:60"),
            "minute out of range in @daily alias: 60 (must be 0-59)"
        );
        assert_eq!(
            alias_err("@weekly foo"),
            "invalid day-of-week in @weekly alias: 'foo'"
        );
        assert_eq!(
            alias_err("@weekly 8"),
            "day-of-week out of range in @weekly alias: 8 (must be 0-7)"
        );
        assert_eq!(
            alias_err("@monthly bar"),
            "invalid day-of-month in @monthly alias: 'bar'"
        );
        assert_eq!(
            alias_err("@monthly 0"),
            "day-of-month out of range in @monthly alias: 0 (must be 1-31)"
        );
        assert_eq!(
            alias_err("@monthly 32"),
            "day-of-month out of range in @monthly alias: 32 (must be 1-31)"
        );
        assert_eq!(
            alias_err("@yearly x-15"),
            "invalid month in @yearly alias: 'x'"
        );
        assert_eq!(
            alias_err("@yearly 3-y"),
            "invalid day-of-month in @yearly alias: 'y'"
        );
        assert_eq!(
            alias_err("@yearly 13-1"),
            "month out of range in @yearly alias: 13 (must be 1-12)"
        );
        assert_eq!(
            alias_err("@yearly 0-1"),
            "month out of range in @yearly alias: 0 (must be 1-12)"
        );
        assert_eq!(
            alias_err("@yearly 3-32"),
            "day-of-month out of range in @yearly alias: 32 (must be 1-31)"
        );
        assert_eq!(
            alias_err("@yearly 3"),
            "invalid @yearly alias parameter: '3' (expected month-day, e.g. '3-15')"
        );
    }

    #[test]
    fn expand_alias_error_order_parses_before_range_checks() {
        // Both fields are parsed before either range check runs
        assert_eq!(
            alias_err("@yearly 13-x"),
            "invalid day-of-month in @yearly alias: 'x'"
        );
        assert_eq!(
            alias_err("@daily 24:x"),
            "invalid minute in @daily alias: 'x'"
        );
    }

    #[test]
    fn expand_alias_accepts_range_bounds() {
        assert_eq!(expand_alias("@hourly 59").unwrap(), "59 * * * *");
        assert_eq!(expand_alias("@daily 23:59").unwrap(), "59 23 * * *");
        assert_eq!(expand_alias("@weekly 7").unwrap(), "0 0 * * 7");
        assert_eq!(expand_alias("@monthly 31").unwrap(), "0 0 31 * *");
        assert_eq!(expand_alias("@yearly 12-31").unwrap(), "0 0 31 12 *");
        assert_eq!(expand_alias("@yearly 1-1").unwrap(), "0 0 1 1 *");
    }

    #[test]
    fn expand_alias_daily_abc_errors_via_check() {
        // Regression: @daily abc used to silently expand to "0 0 * * *"
        assert!(check("@daily abc", None).is_err());
    }

    #[test]
    fn expand_alias_hourly_not_a_number_errors_via_check() {
        // Regression: @hourly not-a-number used to silently expand to "0 * * * *"
        assert!(check("@hourly not-a-number", None).is_err());
    }

    #[test]
    fn parse_rfc3339_timestamp() {
        let dt = parse_timestamp("2026-02-22T10:30:00Z").unwrap();
        assert_eq!(dt.hour(), 10);
        assert_eq!(dt.minute(), 30);
    }

    #[test]
    fn parse_naive_timestamp() {
        let dt = parse_timestamp("2026-02-22T10:30:00").unwrap();
        assert_eq!(dt.hour(), 10);
    }

    #[test]
    fn parse_space_separated_timestamp() {
        let dt = parse_timestamp("2026-02-22 10:30:00").unwrap();
        assert_eq!(dt.hour(), 10);
    }
}
