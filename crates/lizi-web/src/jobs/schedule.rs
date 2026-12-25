use anyhow::{bail, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};

pub(super) fn now() -> i64 {
    Utc::now().timestamp()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum JobSchedule {
    Once {
        at: i64,
    },
    Interval {
        seconds: u64,
    },
    Daily {
        hour: u8,
        minute: u8,
        utc_offset_minutes: i16,
    },
}

impl JobSchedule {
    pub(super) fn validate(&self) -> Result<()> {
        match self {
            Self::Once { at } if *at < 0 || *at > 253_402_300_799 => {
                bail!("单次执行时间无效，请选择有效的日期和时间。")
            }
            Self::Interval { seconds } if !(1..=31_536_000).contains(seconds) => {
                bail!("间隔须在 1 秒至 365 天之间。")
            }
            Self::Daily {
                hour,
                minute,
                utc_offset_minutes,
            } if *hour >= 24 || *minute >= 60 || !(-720..=840).contains(utc_offset_minutes) => {
                bail!("每日执行时间或时区偏移无效。")
            }
            _ => Ok(()),
        }
    }

    pub(super) fn initial(&self, timestamp: i64) -> i64 {
        match self {
            Self::Once { at } => *at,
            Self::Interval { seconds } => timestamp + *seconds as i64,
            Self::Daily {
                hour,
                minute,
                utc_offset_minutes,
            } => {
                let offset = i64::from(*utc_offset_minutes) * 60;
                let local = timestamp + offset;
                let at = local.div_euclid(86_400) * 86_400
                    + i64::from(*hour) * 3_600
                    + i64::from(*minute) * 60
                    - offset;
                if at <= timestamp {
                    at + 86_400
                } else {
                    at
                }
            }
        }
    }

    /// Preserve the schedule's anchor. A long offline period consumes one scheduled run,
    /// then advances directly to the first future slot instead of replaying every missed slot.
    pub(super) fn after_due(&self, due: i64, now: i64) -> Option<i64> {
        match self {
            Self::Once { .. } => None,
            Self::Interval { seconds } => {
                let seconds = *seconds as i64;
                let missed = (now - due).max(0).div_euclid(seconds);
                Some(due + (missed + 1) * seconds)
            }
            Self::Daily { .. } => Some(self.initial(now)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_interval_coalesces_all_missed_occurrences_and_preserves_anchor() {
        let interval = JobSchedule::Interval { seconds: 10 };
        assert_eq!(interval.initial(100), 110);
        assert_eq!(interval.after_due(110, 135), Some(140));
        assert_eq!(interval.after_due(110, 130), Some(140));
    }

    #[test]
    fn jobs_daily_uses_selected_fixed_utc_offset_across_midnight() {
        let schedule = JobSchedule::Daily {
            hour: 8,
            minute: 30,
            utc_offset_minutes: 480,
        };
        assert_eq!(schedule.initial(0), 1800);
        assert_eq!(schedule.initial(1800), 88_200);
        assert_eq!(
            schedule.after_due(1800, 3 * 86_400 + 1800),
            Some(4 * 86_400 + 1800)
        );
    }
}
