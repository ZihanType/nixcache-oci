//! 核对发布作业和独立凭证后，按原轮次合并样本。没有收到观测也必须能识别缺口。
use super::{Issue, Observation, Record, ReportError, Row, Scope, issue, local_day, report_error};
use crate::github::history::Candidate;
use error2::prelude::*;
use nixcache_core::{RunAttempt, RunId};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU16,
};
use time::{Duration, UtcDateTime};

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Status {
    #[serde(rename = "完整")]
    Complete,
    #[serde(rename = "尚未结束")]
    Today,
    #[serde(rename = "发布范围未知")]
    Unknown,
    #[serde(rename = "没有发布")]
    Empty,
    #[serde(rename = "缺少可信路径数据")]
    Missing,
    #[serde(rename = "同轮内容冲突")]
    Conflict,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Coverage {
    pub offset_minutes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_complete_days: Option<NonZeroU16>,
    pub days: BTreeMap<String, Status>,
}
impl Coverage {
    pub fn includes(&self, day: &str) -> bool {
        self.days.get(day) == Some(&Status::Complete)
    }
    pub fn ready(&self, minimum: NonZeroU16) -> bool {
        self.days
            .values()
            .filter(|&&s| s == Status::Complete)
            .count()
            >= usize::from(minimum.get())
    }
}
#[derive(Clone, Copy)]
pub(super) struct Window {
    pub since: UtcDateTime,
    pub now: UtcDateTime,
    pub offset: Duration,
    pub minimum: Option<NonZeroU16>,
}
#[derive(Default)]
struct Day {
    unknown: bool,
    conflict: bool,
    published: bool,
    missing: bool,
}
#[derive(Default)]
struct Round {
    proof: Option<Scope>,
    data: Option<Observation>,
    conflict: bool,
    dates: BTreeSet<String>,
}

impl Round {
    fn append(&mut self, other: Observation) {
        let Some(first) = &mut self.data else {
            self.data = Some(other);
            return;
        };
        if first.scope != other.scope || first.purpose != other.purpose {
            self.conflict = true;
            return;
        }
        for platform in other.platforms {
            if let Some(previous) = first.platforms.iter().find(|p| p.system == platform.system) {
                if previous != &platform {
                    self.conflict = true;
                }
            } else {
                first.missing.retain(|s| *s != platform.system);
                first.platforms.push(platform);
            }
        }
        first.platforms.sort_by_key(|p| p.system);
    }
}

type Key = (RunId, RunAttempt);

pub(super) fn reconcile(
    rows: Vec<Row>,
    candidates: Option<Vec<Candidate>>,
    window: Window,
    issues: &mut Vec<Issue>,
) -> Result<(Vec<Row>, Coverage), ReportError> {
    let Window {
        since,
        now,
        offset,
        minimum,
    } = window;
    let today = local_day(now, offset).attach()?;
    let mut current = since;
    let mut days = BTreeMap::new();
    while current <= now {
        days.insert(
            local_day(current, offset).attach()?,
            Day {
                unknown: candidates.is_none(),
                ..Day::default()
            },
        );
        current = current
            .checked_add(Duration::DAY)
            .context(report_error::DateOverflow2)?;
    }
    let mut rounds = BTreeMap::<Key, Round>::new();
    let mut deliveries = BTreeMap::<Key, Key>::new();
    let mut result = Vec::new();
    for row in rows {
        let key = match &row.record {
            Record::Publication(scope) => (row.run, scope.round.originating_attempt()),
            Record::Observation(obs) => (row.run, obs.scope.round.originating_attempt()),
            Record::Inventory { .. } | Record::Uploads { .. } => {
                result.push(row);
                continue;
            }
        };
        let state = rounds.entry(key).or_default();
        state.dates.insert(local_day(row.at, offset).attach()?);
        match row.record {
            Record::Publication(scope) => {
                if let Some(other) = deliveries.insert((row.run, row.attempt), key)
                    && other != key
                {
                    state.conflict = true;
                    rounds.entry(other).or_default().conflict = true;
                    continue;
                }
                if state.proof.as_ref().is_some_and(|proof| proof != &scope) {
                    state.conflict = true;
                }
                state.proof = Some(scope);
            }
            Record::Observation(obs) => state.append(obs),
            Record::Inventory { .. } | Record::Uploads { .. } => {
                unreachable!("非观测记录已独立收集")
            }
        }
    }
    // 交付尝试可以晚于构建轮次。同一凭证可通过原轮次和恢复尝试证明同一次发布。
    let mut confirmed = BTreeSet::new();
    for item in candidates
        .into_iter()
        .flatten()
        .filter(|item| item.possible)
    {
        let key = (item.run, item.attempt);
        if let Some(&origin) = deliveries.get(&key) {
            confirmed.insert(origin);
        } else if rounds.get(&key).is_some_and(|r| r.proof.is_some()) {
            confirmed.insert(key);
        } else {
            let start = local_day(item.earliest, offset).attach()?;
            let end = local_day(item.latest, offset).attach()?;
            for (_, d) in days.range_mut(start..=end) {
                d.unknown = true;
            }
        }
    }
    for (key, round) in rounds {
        let conflict =
            round.conflict || matches!((&round.proof,&round.data),(Some(p),Some(o)) if p!=&o.scope);
        for date in &round.dates {
            let Some(day) = days.get_mut(date) else {
                continue;
            };
            if conflict {
                day.conflict = true;
                issues.push(
                    report_error::Conflict2
                        .build()
                        .context(issue::Round2 { day: date }),
                );
            }
            if !confirmed.contains(&key) {
                day.unknown = true;
            }
            day.published |= round.proof.is_some();
            day.missing |= round.data.as_ref().is_none_or(|obs| {
                !obs.missing.is_empty()
                    || obs.platforms.is_empty()
                    || obs.platforms.iter().any(|p| {
                        p.paths
                            .iter()
                            .any(|item| item.source == super::Source::Missing)
                    })
            });
        }
        if !conflict && let Some(obs) = round.data {
            result.push(Row {
                run: key.0,
                attempt: key.1,
                at: obs.scope.frozen_at.utc(),
                record: Record::Observation(obs),
            });
        }
    }
    let days = days
        .into_iter()
        .map(|(date, day)| {
            let status = if day.conflict {
                Status::Conflict
            } else if day.unknown {
                Status::Unknown
            } else if date == today {
                Status::Today
            } else if !day.published {
                Status::Empty
            } else if day.missing {
                Status::Missing
            } else {
                Status::Complete
            };
            (date, status)
        })
        .collect();
    Ok((
        result,
        Coverage {
            days,
            offset_minutes: offset.whole_minutes(),
            min_complete_days: minimum,
        },
    ))
}
