use chrono::DateTime;
use croner::parser::{CronParser, Seconds, Year};
use serde::{Deserialize, Serialize};

use crate::{Function, FunctionKind, deployment::ascii_identifier};

const MINUTE: i64 = 60 * 1000;
pub(crate) const MAX_CRONS: usize = 64;

/// When a cron runs, in UTC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CronSchedule {
    /// Every so many minutes, counted from the Unix epoch so the times don't depend on when the cron was deployed.
    Minutes(u32),
    /// A five-field cron expression.
    Expression(String),
}

impl CronSchedule {
    /// The first time after `after` this runs, both in Unix milliseconds.
    /// # Errors
    /// Rejects an invalid schedule and one that never runs.
    pub fn next(&self, after: i64) -> Result<i64, &'static str> {
        match self {
            Self::Minutes(minutes) => {
                if !(1..=366 * 24 * 60).contains(minutes) {
                    return Err("a cron interval must be 1 minute to 366 days");
                }
                let interval = i64::from(*minutes) * MINUTE;
                Ok((after.div_euclid(interval) + 1) * interval)
            }
            Self::Expression(expression) => {
                let parser = CronParser::builder().seconds(Seconds::Disallowed).year(Year::Disallowed).build();
                let cron = parser.parse(expression).map_err(|_| "invalid cron expression")?;
                let after = DateTime::from_timestamp_millis(after).ok_or("invalid cron time")?;
                let next = cron.find_next_occurrence(&after, false).map_err(|_| "cron expression never runs")?;
                Ok(next.timestamp_millis())
            }
        }
    }

    pub(crate) fn validate(&self, name: &str, function: Option<&Function>) -> Result<(), &'static str> {
        if !ascii_identifier(name, 64) {
            return Err("invalid cron name");
        }
        if function.is_none_or(|function| {
            function.kind != FunctionKind::Action || !function.arguments.accepts(&serde_json::json!({}))
        }) {
            return Err("cron without an action");
        }
        self.next(0).map(|_| ())
    }
}

/// The path of the action cron `name` runs.
#[must_use]
pub fn cron_function(name: &str) -> String {
    format!("crons/{name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(schedule: &CronSchedule, after: &str) -> String {
        let after = DateTime::parse_from_rfc3339(after).unwrap().timestamp_millis();
        DateTime::from_timestamp_millis(schedule.next(after).unwrap()).unwrap().to_rfc3339()
    }

    #[test]
    fn schedules_run_at_utc_times_after_the_last() {
        let every = CronSchedule::Minutes(5);
        assert_eq!(next(&every, "2026-12-30T10:02:03Z"), "2026-12-30T10:05:00+00:00");
        assert_eq!(next(&every, "2026-12-30T10:05:00Z"), "2026-12-30T10:10:00+00:00");
        let daily = CronSchedule::Expression("30 4 * * *".into());
        assert_eq!(next(&daily, "2026-12-30T04:29:59.999Z"), "2026-12-30T04:30:00+00:00");
        assert_eq!(next(&daily, "2026-12-31T04:30:00Z"), "2027-01-01T04:30:00+00:00");
        let monday = CronSchedule::Expression("0 0 * * 1".into());
        assert_eq!(next(&monday, "2026-12-30T10:00:00Z"), "2027-01-04T00:00:00+00:00");
    }

    #[test]
    fn schedules_that_are_malformed_or_never_run_are_rejected() {
        assert!(CronSchedule::Minutes(0).next(0).is_err());
        for expression in ["", "* * * *", "0 0 0 * * *", "61 * * * *", "0 0 30 2 *", "@reboot"] {
            assert!(CronSchedule::Expression(expression.into()).next(0).is_err(), "{expression}");
        }
    }
}
