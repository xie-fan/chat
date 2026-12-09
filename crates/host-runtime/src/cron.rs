use chrono::{DateTime, Datelike, Duration, Timelike, Utc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleSpec {
    Once(DateTime<Utc>),
    Interval(i64),
    Cron(CronExpr),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpr {
    fields: [Vec<u32>; 5],
}
impl CronExpr {
    pub fn parse(value: &str) -> Result<Self, String> {
        let parts: Vec<_> = value.split_whitespace().collect();
        if parts.len() != 5 {
            return Err("cron requires five fields".into());
        }
        Ok(Self {
            fields: [
                parse_field(parts[0], 0, 59)?,
                parse_field(parts[1], 0, 23)?,
                parse_field(parts[2], 1, 31)?,
                parse_field(parts[3], 1, 12)?,
                parse_field(parts[4], 0, 6)?,
            ],
        })
    }
    pub fn matches(&self, time: DateTime<Utc>) -> bool {
        let vals = [
            time.minute(),
            time.hour(),
            time.day(),
            time.month(),
            time.weekday().num_days_from_sunday(),
        ];
        self.fields.iter().zip(vals).all(|(f, v)| f.contains(&v))
    }
    pub fn next_after(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let base = now
            .with_second(0)
            .and_then(|t| t.with_nanosecond(0))
            .unwrap_or(now);
        let mut t = base + Duration::minutes(1);
        for _ in 0..(60 * 24 * 370) {
            if self.matches(t) {
                return Some(t);
            }
            t += Duration::minutes(1);
        }
        None
    }
}
fn parse_field(raw: &str, min: u32, max: u32) -> Result<Vec<u32>, String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let (base, step) = if let Some((base, raw_step)) = part.split_once("/") {
            let step = raw_step.parse::<u32>().map_err(|_| "invalid step")?;
            if step == 0 {
                return Err("invalid step".into());
            }
            (base, step)
        } else {
            (part, 1)
        };
        if base == "*" {
            let mut v = min;
            while v <= max {
                out.push(v);
                v += step;
            }
        } else if let Some((a, b)) = base.split_once('-') {
            let (a, b): (u32, u32) = (
                a.parse().map_err(|_| "invalid range")?,
                b.parse().map_err(|_| "invalid range")?,
            );
            if a > b || a < min || b > max {
                return Err("range out of range".into());
            }
            for v in a..=b {
                if (v - a) % step == 0 {
                    out.push(v)
                }
            }
        } else {
            let v = base.parse().map_err(|_| "invalid value")?;
            if v < min || v > max {
                return Err("value out of range".into());
            }
            out.push(v);
        }
    }
    out.sort_unstable();
    out.dedup();
    if out.is_empty() {
        return Err("empty field".into());
    }
    Ok(out)
}
pub const MIN_SCHEDULE_INTERVAL_SECS: i64 = 60;
pub const MAX_SCHEDULE_INTERVAL_SECS: i64 = 30 * 86_400;

/// Validate and normalize schedule fields for local/remote `upsert_schedule` entrypoints,
/// matching the 60s..=30d guardrail bounds.
/// Returns `(normalized_interval_secs, normalized_cron_expr, next_run_at_rfc3339)`.
pub fn normalize_schedule_input(
    schedule_kind: &str,
    interval_secs: Option<i64>,
    cron_expr: Option<&str>,
    next_run_at: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(Option<i64>, Option<String>, String), String> {
    match schedule_kind {
        "cron" => {
            let expr = cron_expr
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "cron 模式需要 cron_expr".to_string())?;
            let next = CronExpr::parse(expr)?
                .next_after(now)
                .ok_or_else(|| "无法计算下次触发时间".to_string())?
                .to_rfc3339();
            Ok((None, Some(expr.to_string()), next))
        }
        "interval" => {
            let secs = interval_secs.unwrap_or(300);
            if !(MIN_SCHEDULE_INTERVAL_SECS..=MAX_SCHEDULE_INTERVAL_SECS).contains(&secs) {
                return Err(format!(
                    "interval_secs 必须在 {}..={} 之间",
                    MIN_SCHEDULE_INTERVAL_SECS, MAX_SCHEDULE_INTERVAL_SECS
                ));
            }
            let next = (now + Duration::seconds(secs)).to_rfc3339();
            Ok((Some(secs), None, next))
        }
        "once" => {
            let next = next_run_at
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| (now + Duration::minutes(5)).to_rfc3339());
            Ok((None, None, next))
        }
        _ => Err("schedule_kind 仅支持 once / interval / cron".to_string()),
    }
}

pub fn next_trigger(spec: &ScheduleSpec, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    match spec {
        ScheduleSpec::Once(t) if *t > now => Some(*t),
        ScheduleSpec::Once(_) => None,
        ScheduleSpec::Interval(s) if *s > 0 => Some(now + Duration::seconds(*s)),
        ScheduleSpec::Interval(_) => None,
        ScheduleSpec::Cron(c) => c.next_after(now),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cron_next() {
        let c = CronExpr::parse("*/15 * * * *").unwrap();
        assert!(c.matches(
            DateTime::parse_from_rfc3339("2026-12-05T12:15:00Z")
                .unwrap()
                .with_timezone(&Utc)
        ));
    }
    #[test]
    fn skip_missed() {
        let c = CronExpr::parse("0 * * * *").unwrap();
        let next = c
            .next_after(
                DateTime::parse_from_rfc3339("2026-12-05T12:30:45Z")
                    .unwrap()
                    .with_timezone(&Utc),
            )
            .unwrap();
        assert_eq!(next.hour(), 13);
        assert_eq!(next.second(), 0);
        assert_eq!(next.nanosecond(), 0);
    }
    #[test]
    fn rejects_out_of_range_bounds_without_spinning() {
        assert!(CronExpr::parse("0-4294967295 * * * *").is_err());
        assert!(CronExpr::parse("99-100 * * * *").is_err());
        assert!(CronExpr::parse("* * 0-5 * *").is_err());
    }
    #[test]
    fn rejects_non_positive_interval() {
        let now = Utc::now();
        assert!(next_trigger(&ScheduleSpec::Interval(0), now).is_none());
        assert!(next_trigger(&ScheduleSpec::Interval(-5), now).is_none());
    }
}
