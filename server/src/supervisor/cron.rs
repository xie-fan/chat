//! 轻量确定性 5 段 Cron 解析与下次触发计算（UTC）：`min hour dom month dow`。
//! 零额外外部依赖，支持 `*`、`*/n`、`a`、`a-b`、`a-b/n`、`a,b,c`；星期支持 `0` 与 `7` 均表示周日。

use chrono::{DateTime, Datelike, Duration, Timelike, Utc};

#[derive(Debug, Clone)]
pub struct CronExpr {
    min: [bool; 60],
    hour: [bool; 24],
    dom: [bool; 32],
    dom_any: bool,
    month: [bool; 13],
    dow: [bool; 7],
    dow_any: bool,
}

fn parse_field(raw: &str, min: usize, max: usize, wrap_sunday: bool) -> Result<(Vec<bool>, bool), String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty cron field".into());
    }
    let mut table = vec![false; max + 1];
    if s == "*" {
        for v in min..=max {
            table[v] = true;
        }
        return Ok((table, true));
    }
    for part in s.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("invalid cron item in '{raw}'"));
        }
        let (range_s, step) = if let Some((l, r)) = part.split_once('/') {
            let st: usize = r.parse().map_err(|_| format!("invalid cron step '{r}'"))?;
            if st == 0 {
                return Err("cron step must be >= 1".into());
            }
            (l, st)
        } else {
            (part, 1)
        };
        let (start, end) = if range_s == "*" {
            (min, max)
        } else if let Some((a, b)) = range_s.split_once('-') {
            let mut sa: usize = a.parse().map_err(|_| format!("invalid cron number '{a}'"))?;
            let mut sb: usize = b.parse().map_err(|_| format!("invalid cron number '{b}'"))?;
            if wrap_sunday && sa == 7 {
                sa = 0;
            }
            if wrap_sunday && sb == 7 {
                sb = 7;
            }
            if sa < min || sb > if wrap_sunday { 7 } else { max } || sa > sb {
                return Err(format!("cron range out of bounds: '{range_s}'"));
            }
            (sa, sb)
        } else {
            let v: usize = range_s
                .parse()
                .map_err(|_| format!("invalid cron number '{range_s}'"))?;
            if v < min || v > if wrap_sunday { 7 } else { max } {
                return Err(format!("cron value out of bounds: '{range_s}'"));
            }
            (v, v)
        };
        let mut cur = start;
        while cur <= end {
            let idx = if wrap_sunday && cur == 7 { 0 } else { cur };
            if idx <= max {
                table[idx] = true;
            }
            cur += step;
        }
    }
    if !table.iter().any(|&b| b) {
        return Err(format!("cron field '{raw}' matches nothing"));
    }
    Ok((table, false))
}

pub fn parse_cron(expr: &str) -> Result<CronExpr, String> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() != 5 {
        return Err("cron expression must have exactly 5 fields (min hour dom month dow)".into());
    }
    let (m_v, _) = parse_field(parts[0], 0, 59, false)?;
    let (h_v, _) = parse_field(parts[1], 0, 23, false)?;
    let (dom_v, dom_any) = parse_field(parts[2], 1, 31, false)?;
    let (mon_v, _) = parse_field(parts[3], 1, 12, false)?;
    let (dow_v, dow_any) = parse_field(parts[4], 0, 6, true)?;

    let mut min = [false; 60];
    min.copy_from_slice(&m_v[..60]);
    let mut hour = [false; 24];
    hour.copy_from_slice(&h_v[..24]);
    let mut dom = [false; 32];
    dom.copy_from_slice(&dom_v[..32]);
    let mut month = [false; 13];
    month.copy_from_slice(&mon_v[..13]);
    let mut dow = [false; 7];
    dow.copy_from_slice(&dow_v[..7]);

    Ok(CronExpr {
        min,
        hour,
        dom,
        dom_any,
        month,
        dow,
        dow_any,
    })
}

impl CronExpr {
    fn matches_day(&self, dt: DateTime<Utc>) -> bool {
        let d_ok = self.dom[dt.day() as usize];
        let w_ok = self.dow[dt.weekday().num_days_from_sunday() as usize];
        match (self.dom_any, self.dow_any) {
            (true, true) => true,
            (true, false) => w_ok,
            (false, true) => d_ok,
            (false, false) => d_ok || w_ok,
        }
    }

    /// 返回严格晚于 `after` 的下一次 UTC 触发时刻（最多向后搜索 366 天）。
    pub fn next_after(&self, after: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
        let base = after
            .with_second(0)
            .and_then(|d| d.with_nanosecond(0))
            .unwrap_or(after);
        let mut cur = base + Duration::minutes(1);
        let limit = base + Duration::days(366);
        while cur <= limit {
            if !self.month[cur.month() as usize] {
                let (ny, nm) = if cur.month() == 12 {
                    (cur.year() + 1, 1)
                } else {
                    (cur.year(), cur.month() + 1)
                };
                cur = chrono::NaiveDate::from_ymd_opt(ny, nm, 1)
                    .and_then(|d| d.and_hms_opt(0, 0, 0))
                    .map(|ndt| ndt.and_utc())
                    .ok_or_else(|| "cron date overflow".to_string())?;
                continue;
            }
            if !self.matches_day(cur) {
                cur = (cur + Duration::days(1))
                    .date_naive()
                    .and_hms_opt(0, 0, 0)
                    .map(|ndt| ndt.and_utc())
                    .ok_or_else(|| "cron date overflow".to_string())?;
                continue;
            }
            if !self.hour[cur.hour() as usize] {
                cur = (cur + Duration::hours(1))
                    .with_minute(0)
                    .unwrap_or(cur + Duration::hours(1));
                continue;
            }
            if self.min[cur.minute() as usize] {
                return Ok(cur);
            }
            cur += Duration::minutes(1);
        }
        Err("no cron trigger within 366 days".into())
    }
}

pub fn next_cron_after(expr: &str, after: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    parse_cron(expr)?.next_after(after)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_computes_intervals_weekdays_and_rejects_invalid() {
        let base = DateTime::parse_from_rfc3339("2026-12-04T08:30:15Z")
            .unwrap()
            .with_timezone(&Utc); // Friday
        let n1 = next_cron_after("*/15 * * * *", base).unwrap();
        assert_eq!(n1.to_rfc3339(), "2026-12-04T08:45:00+00:00");

        let n2 = next_cron_after("0 9 * * 1-5", base).unwrap();
        assert_eq!(n2.to_rfc3339(), "2026-12-04T09:00:00+00:00");

        // Friday 09:00 -> next weekday is Monday 2026-12-07 09:00
        let n3 = next_cron_after("0 9 * * 1-5", n2).unwrap();
        assert_eq!(n3.to_rfc3339(), "2026-12-07T09:00:00+00:00");

        // Sunday as 7
        let n4 = next_cron_after("30 10 * * 7", base).unwrap();
        assert_eq!(n4.to_rfc3339(), "2026-12-06T10:30:00+00:00");

        assert!(parse_cron("bad expr").is_err());
        assert!(parse_cron("*/0 * * * *").is_err());
        assert!(parse_cron("60 * * * *").is_err());
    }
}
