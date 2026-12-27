//! 按每次成功发布时间回放观测。只在本机计算，不能更新生产账本。
use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{Value, json};
use time::{Duration, UtcDateTime};

use super::{Item, Observation, Source, local_day};

fn replay(rows: &[(UtcDateTime, Observation)], runtime: i64, build: i64) -> Value {
    let mut deadlines = HashMap::new();
    let mut entries = HashMap::<&str, &Item>::new();
    let mut hits = 0u64;
    let mut requests = 0u64;
    let mut peak = 0u64;
    let mut end = 0u64;
    let mut sum = 0u128;
    for (now, observation) in rows {
        let paths = observation.platforms.iter().flat_map(|p| &p.paths);
        // 各平台同时读取旧快照，先核对可复用路径，再更新本轮全部用途。
        for p in paths.clone().filter(|p| {
            p.role != "probe"
                && p.archive.is_some()
                && !matches!(p.source, Source::Local | Source::Missing)
        }) {
            requests += 1;
            if deadlines
                .get(p.id.as_str())
                .is_some_and(|expiry| expiry >= now)
            {
                hits += 1;
            }
        }
        let mut pending = Vec::new();
        for p in paths.filter(|p| p.archive.is_some()) {
            let days = match p.role.as_str() {
                "runtime" => runtime,
                "build" => build,
                _ => 3,
            };
            entries.insert(&p.id, p);
            pending.push((p.id.as_str(), *now + Duration::days(days)));
        }
        // 引用闭包继承最长有效期。仅在期限前进时遍历下一层，处理共享依赖和环。
        while let Some((id, expiry)) = pending.pop() {
            if deadlines.get(id).is_some_and(|old| *old >= expiry) {
                continue;
            }
            if let Some(item) = entries.get(id) {
                deadlines.insert(id, expiry);
                pending.extend(item.refs.iter().map(|r| (r.as_str(), expiry)));
            }
        }
        deadlines.retain(|_, deadline| *deadline >= *now);
        let mut archives = HashSet::new();
        end = deadlines
            .keys()
            .filter_map(|id| {
                let entry = entries[id];
                if archives.insert(entry.archive.as_ref()?) {
                    entry.stored
                } else {
                    None
                }
            })
            .sum();
        peak = peak.max(end);
        sum += u128::from(end);
    }
    json!({"runtime":runtime,"build":build,"probe":3,"hits":hits,"requests":requests,
        "peakBytes":peak,"endBytes":end,"averageBytes":sum/rows.len() as u128})
}

pub(super) fn compare(
    rows: &mut [(UtcDateTime, Observation)],
    issues: &mut BTreeSet<String>,
) -> Vec<Value> {
    if rows
        .iter()
        .filter(|(_, o)| !o.platforms.is_empty() && o.missing.is_empty())
        .map(|(t, _)| local_day(*t))
        .collect::<BTreeSet<_>>()
        .len()
        < 14
    {
        issues.insert("完整观测不足 14 个自然日，暂不评估保留策略".into());
        return vec![];
    }
    rows.sort_by_key(|(time, _)| *time);
    [(3, 3), (3, 1), (7, 3), (7, 1)]
        .map(|(r, b)| replay(rows, r, b))
        .into()
}

#[cfg(test)]
mod tests {
    use serde_json::from_value;

    use super::*;
    #[test]
    fn replay_keeps_shared_dependencies_without_double_counting() {
        let now = UtcDateTime::now();
        let observation = |paths: Value| {
            from_value::<Observation>(json!({"purpose":"regular","missing":[],
            "platforms":[{"system":"x86_64-linux","paths":paths}]}))
            .unwrap()
        };
        let path = |id: &str, role: &str, refs: &[&str]| {
            json!({"id":id,"role":role,"covered":false,"source":"unknown","bytes":10,
            "archive":"shared","stored":5,"refs":refs})
        };
        let dep = path("dep", "build", &["root"]);
        let mut rows = vec![
            (
                now,
                observation(json!([path("root", "runtime", &["dep"]), dep])),
            ),
            (now + Duration::days(2), observation(json!([dep]))),
        ];
        assert!(compare(&mut rows, &mut BTreeSet::new()).is_empty());
        let result = replay(&rows, 3, 1);
        assert_eq!(result["hits"], 1);
        assert_eq!(result["peakBytes"], 5);
        let mut days = (0..14)
            .map(|i| (now + Duration::days(i), observation(json!([dep]))))
            .collect::<Vec<_>>();
        let results = compare(&mut days, &mut BTreeSet::new());
        assert_eq!(results.len(), 4);
        assert_eq!(results[1]["hits"], 13);
    }
}
