//! 按每次成功发布时间回放观测。只在本机计算，不能更新生产账本。
use crate::report::issue;
use crate::report::report_error;
use error2::prelude::*;
use nixcache_core::widen;
use std::collections::{BTreeSet, HashMap, HashSet};

use nixcache_core::StoreHash;
use serde::Serialize;
use time::{Duration, UtcDateTime};

use super::{Issue, Item, Observation, ReportError, Role, Source, local_day};

// ADR 0021 固定四组模拟策略，独立探针在各方案中均保留三天。
const PROBE_DAYS: i64 = 3;
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Simulation {
    runtime: i64,
    build: i64,
    probe: i64,
    hits: u64,
    requests: u64,
    peak_bytes: u128,
    end_bytes: u128,
    average_bytes: u128,
}

fn replay(
    rows: &[(UtcDateTime, Observation)],
    runtime: i64,
    build: i64,
) -> Result<Simulation, ReportError> {
    let mut deadlines = HashMap::new();
    let mut entries = HashMap::<&StoreHash, &Item>::new();
    let mut hits = 0u64;
    let mut requests = 0u64;
    let mut peak = 0u128;
    let mut end = 0u128;
    let mut sum = 0u128;
    for (now, observation) in rows {
        let paths = observation.platforms.iter().flat_map(|p| p.paths.iter());
        // 各平台同时读取旧快照，先核对可复用路径，再更新本轮全部用途。
        for p in paths.clone().filter(|p| {
            p.role != Role::Probe
                && p.archive.is_some()
                && !matches!(p.source, Source::Local | Source::Missing)
        }) {
            requests = requests
                .checked_add(1)
                .context(report_error::CountOverflow2)?;
            if deadlines.get(&p.id).is_some_and(|expiry| expiry >= now) {
                hits = hits.checked_add(1).context(report_error::CountOverflow2)?;
            }
        }
        let mut pending = Vec::new();
        for p in paths.filter(|p| p.archive.is_some()) {
            let days = match p.role {
                Role::Runtime => runtime,
                Role::Build => build,
                Role::Probe => PROBE_DAYS,
            };
            entries.insert(&p.id, p);
            pending.push((
                &p.id,
                now.checked_add(Duration::days(days))
                    .context(report_error::DateOverflow2)?,
            ));
        }
        // 引用闭包继承最长有效期。仅在期限前进时遍历下一层，处理共享依赖和环。
        while let Some((id, expiry)) = pending.pop() {
            if deadlines.get(id).is_some_and(|old| *old >= expiry) {
                continue;
            }
            if let Some(item) = entries.get(id) {
                deadlines.insert(id, expiry);
                pending.extend(item.refs.iter().map(|r| (r, expiry)));
            }
        }
        deadlines.retain(|_, deadline| *deadline >= *now);
        let mut archives = HashSet::new();
        end = deadlines
            .keys()
            .filter_map(|id| {
                let entry = entries[id];
                let (digest, stored) = entry.archive.as_ref()?;
                if archives.insert(digest) {
                    Some(u128::from(stored.get()))
                } else {
                    None
                }
            })
            .try_fold(0u128, u128::checked_add)
            .context(report_error::Simulation2)?;
        peak = peak.max(end);
        sum = sum.checked_add(end).context(report_error::Simulation2)?;
    }
    Ok(Simulation {
        runtime,
        build,
        probe: PROBE_DAYS,
        hits,
        requests,
        peak_bytes: peak,
        end_bytes: end,
        average_bytes: sum
            .checked_div(u128::from(widen(rows.len())))
            .context(report_error::Simulation2)?,
    })
}

pub(super) fn compare(
    rows: &[(UtcDateTime, Observation)],
    issues: &mut Vec<Issue>,
) -> Result<Vec<Simulation>, ReportError> {
    if rows
        .iter()
        .filter(|(_, o)| !o.platforms.is_empty() && o.missing.is_empty())
        .map(|(t, _)| local_day(*t).attach())
        .collect::<Result<BTreeSet<_>, _>>()
        .attach()?
        .len()
        < 14
    {
        issues.push(issue::Insufficient2.build());
        return Ok(Vec::new());
    }
    [(3, 3), (3, 1), (7, 3), (7, 1)]
        .into_iter()
        .map(|(runtime, build)| replay(rows, runtime, build).attach())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{Record, tests::row};
    use super::*;

    #[test]
    fn empty_simulation_cannot_report_a_zero_average() {
        assert!(matches!(
            replay(&[], 3, 1),
            Err(ReportError::Simulation { .. })
        ));
    }

    #[test]
    fn replay_keeps_shared_dependencies_without_double_counting() {
        let now = UtcDateTime::now();
        let observation = |paths: &str| {
            let Record::Observation(value) = row(0, "regular", paths).unwrap().record else {
                unreachable!()
            };
            value
        };
        let path = |id: u32, role: &str, dependency: u32| {
            format!(
                r#"{{"id":"{id:032}","role":"{role}","covered":false,"source":"unknown","bytes":10,"archive":"sha256:{:064}","stored":5,"refs":["{dependency:032}"]}}"#,
                7
            )
        };
        let dep = path(1, "build", 2);
        let root = path(2, "runtime", 1);
        let rows = vec![
            (now, observation(&format!("{root},{dep}"))),
            (
                now.checked_add(Duration::days(2)).unwrap(),
                observation(&dep),
            ),
        ];
        assert!(compare(&rows, &mut Vec::new()).unwrap().is_empty());
        let result = replay(&rows, 3, 1).unwrap();
        assert_eq!(result.hits, 1);
        assert_eq!(result.peak_bytes, 5);
        let days = (0..14)
            .map(|i| {
                (
                    now.checked_add(Duration::days(i)).unwrap(),
                    observation(&dep),
                )
            })
            .collect::<Vec<_>>();
        let results = compare(&days, &mut Vec::new()).unwrap();
        assert_eq!(results.len(), 4);
        assert_eq!(results[1].hits, 13);
    }
}
