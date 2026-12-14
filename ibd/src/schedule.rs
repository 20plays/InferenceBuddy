//! Expected schedules: when an owner thinks their machine will be free, in their local time.
//!
//! ```toml
//! [[owner.schedule]]
//! days = "weekdays"        # "daily", "weekdays", "weekends", or e.g. "mon,wed,fri"
//! from = "23:00"
//! to = "08:00"             # earlier than `from` = runs past midnight
//! ```

use anyhow::{Result, bail};
use chrono::{Datelike, Duration, Local, NaiveTime, TimeZone, Weekday};
use serde::{Deserialize, Serialize};

use crate::history::Span;

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Window {
    pub days: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone)]
struct Parsed {
    days: Vec<Weekday>,
    from: NaiveTime,
    to: NaiveTime,
}

fn parse_days(s: &str) -> Result<Vec<Weekday>> {
    use Weekday::*;
    Ok(match s.trim().to_lowercase().as_str() {
        "daily" | "every day" | "all" => vec![Mon, Tue, Wed, Thu, Fri, Sat, Sun],
        "weekdays" => vec![Mon, Tue, Wed, Thu, Fri],
        "weekends" => vec![Sat, Sun],
        list => list
            .split(',')
            .map(|d| match d.trim().get(..3) {
                Some("mon") => Ok(Mon),
                Some("tue") => Ok(Tue),
                Some("wed") => Ok(Wed),
                Some("thu") => Ok(Thu),
                Some("fri") => Ok(Fri),
                Some("sat") => Ok(Sat),
                Some("sun") => Ok(Sun),
                _ => bail!("unknown day {d:?}"),
            })
            .collect::<Result<_>>()?,
    })
}

fn parse(w: &Window) -> Result<Parsed> {
    Ok(Parsed {
        days: parse_days(&w.days)?,
        from: NaiveTime::parse_from_str(&w.from, "%H:%M")?,
        to: NaiveTime::parse_from_str(&w.to, "%H:%M")?,
    })
}

#[derive(Debug, Clone, Default)]
pub struct Schedule {
    windows: Vec<(Window, Parsed)>,
}

impl Schedule {
    pub fn new(windows: &[Window]) -> Result<Self> {
        let mut out = Vec::new();
        for w in windows {
            out.push((w.clone(), parse(w).map_err(|e| anyhow::anyhow!("schedule {w:?}: {e}"))?));
        }
        Ok(Self { windows: out })
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    /// Human-readable lines, e.g. "weekdays 23:00-08:00 (UTC-05:00)".
    pub fn describe(&self) -> Vec<String> {
        let offset = Local::now().offset().to_string();
        self.windows
            .iter()
            .map(|(w, _)| format!("{} {}-{} (UTC{offset})", w.days, w.from, w.to))
            .collect()
    }

    /// Expected-free spans (UTC seconds) overlapping [from, to), merged and sorted.
    pub fn spans(&self, from: i64, to: i64) -> Vec<Span> {
        let mut out: Vec<Span> = Vec::new();
        let start_day = Local.timestamp_opt(from, 0).single().map(|d| d.date_naive());
        let Some(start_day) = start_day else { return out };
        // Start a day early so windows that began yesterday and run past midnight count.
        let mut day = start_day - Duration::days(1);
        while let Some(midnight) = Local.from_local_datetime(&day.and_time(NaiveTime::MIN)).earliest() {
            if midnight.timestamp() >= to {
                break;
            }
            for (_, p) in &self.windows {
                if !p.days.contains(&day.weekday()) {
                    continue;
                }
                let end_day = if p.to <= p.from { day + Duration::days(1) } else { day };
                let (Some(a), Some(b)) = (
                    Local.from_local_datetime(&day.and_time(p.from)).earliest(),
                    Local.from_local_datetime(&end_day.and_time(p.to)).earliest(),
                ) else {
                    continue;
                };
                let (a, b) = (a.timestamp().max(from), b.timestamp().min(to));
                if b > a {
                    out.push(Span { from: a, to: b });
                }
            }
            day += Duration::days(1);
        }
        out.sort_by_key(|s| s.from);
        let mut merged: Vec<Span> = Vec::new();
        for s in out {
            match merged.last_mut() {
                Some(last) if s.from <= last.to => last.to = last.to.max(s.to),
                _ => merged.push(s),
            }
        }
        merged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overnight_window_spans_midnight() {
        let s = Schedule::new(&[Window { days: "daily".into(), from: "23:00".into(), to: "01:00".into() }]).unwrap();
        let day = Local::now().date_naive();
        let start = Local.from_local_datetime(&day.and_hms_opt(12, 0, 0).unwrap()).unwrap().timestamp();
        let spans = s.spans(start, start + 24 * 3600);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].to - spans[0].from, 2 * 3600);
    }

    #[test]
    fn parses_day_lists() {
        assert_eq!(parse_days("mon, wed,friday").unwrap().len(), 3);
        assert!(parse_days("someday").is_err());
    }
}
