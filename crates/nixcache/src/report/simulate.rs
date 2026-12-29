//! 按每次成功发布时间回放观测。只在本机计算，不能更新生产账本。
use std::collections::{BTreeSet, HashMap, HashSet};

use nixcache_core::StoreHash;
use serde::Serialize;
use time::{Duration, UtcDateTime};

use super::{Issue, Item, Observation, Role, Source, local_day};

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

fn replay(rows: &[(UtcDateTime, Observation)], runtime: i64, build: i64) -> Simulation {
    let mut deadlines = HashMap::new();
    let mut entries = HashMap::<&StoreHash, &Item>::new();
    let mut hits = 0u64;
    let mut requests = 0u64;
    let mut peak = 0u128;
    let mut end = 0u128;
    let mut sum = 0u128;
    for (now, observation) in rows {
        let paths = observation.platforms.iter().flat_map(|p| &p.paths);
        // 各平台同时读取旧快照，先核对可复用路径，再更新本轮全部用途。
        for p in paths.clone().filter(|p| {
            p.role != Role::Probe
                && p.archive.is_some()
                && !matches!(p.source, Source::Local | Source::Missing)
        }) {
            requests += 1;
            if deadlines.get(&p.id).is_some_and(|expiry| expiry >= now) {
                hits += 1;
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
            pending.push((&p.id, *now + Duration::days(days)));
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
            .sum();
        peak = peak.max(end);
        sum += end;
    }
    Simulation {
        runtime,
        build,
        probe: PROBE_DAYS,
        hits,
        requests,
        peak_bytes: peak,
        end_bytes: end,
        average_bytes: sum / rows.len() as u128,
    }
}

pub(super) fn compare(
    rows: &[(UtcDateTime, Observation)],
    issues: &mut Vec<Issue>,
) -> Vec<Simulation> {
    if rows
        .iter()
        .filter(|(_, o)| !o.platforms.is_empty() && o.missing.is_empty())
        .map(|(t, _)| local_day(*t))
        .collect::<BTreeSet<_>>()
        .len()
        < 14
    {
        issues.push(Issue::Insufficient);
        return Vec::new();
    }
    [(3, 3), (3, 1), (7, 3), (7, 1)]
        .map(|(runtime, build)| replay(rows, runtime, build))
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nixcache_core::json::from_str;

    #[test]
    fn replay_keeps_shared_dependencies_without_double_counting() {
        let now = UtcDateTime::now();
        let observation = |paths: &str| {
            let raw = format!(
                r#"{{"purpose":"regular","missing":[],"platforms":[{{"system":"x86_64-linux","attempt":1,"paths":[{paths}]}}]}}"#
            );
            from_str::<Observation>(&raw).unwrap()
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
            (now + Duration::days(2), observation(&dep)),
        ];
        assert!(compare(&rows, &mut Vec::new()).is_empty());
        let result = replay(&rows, 3, 1);
        assert_eq!(result.hits, 1);
        assert_eq!(result.peak_bytes, 5);
        let days = (0..14)
            .map(|i| (now + Duration::days(i), observation(&dep)))
            .collect::<Vec<_>>();
        let results = compare(&days, &mut Vec::new());
        assert_eq!(results.len(), 4);
        assert_eq!(results[1].hits, 13);
    }
}
