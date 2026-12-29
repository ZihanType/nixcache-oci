// 请求体计量与归档净增量分开。每次网络重试都有自己的请求编号。
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    fs,
    path::Path,
};

use nixcache_core::json::from_slice;
use nixcache_core::timestamp;
use nixcache_ghcr::ContentDigest;
use serde_json::{Value, json, to_vec_pretty};
use time::UtcDateTime;

use crate::{
    BuilderError,
    artifact::{Run, open_metrics},
    inputs::Inputs,
    retention::invalid,
};

// 单个计量产物最大 16 MiB，损坏的日志不能无限分配内存。
const JOURNAL_LIMIT: u64 = 16 * 1024 * 1024;

fn journal(
    data: &[u8],
    mut objects: Option<&mut HashMap<ContentDigest, u64>>,
) -> (u64, BTreeSet<&'static str>) {
    let mut issues = BTreeSet::new();
    let mut requests = HashMap::new();
    let mut initialized = false;
    for line in data
        .split(|&b| b == b'\n')
        .filter(|s| !s.iter().all(u8::is_ascii_whitespace))
    {
        let Ok(value) = from_slice::<Value>(line) else {
            issues.insert("计量记录不完整");
            continue;
        };
        if value["event"] == "journal" && value["version"] == 1 {
            initialized = true;
            continue;
        }
        let Some(id) = value["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
        else {
            issues.insert("请求编号无效");
            continue;
        };
        match (value["event"].as_str(), requests.entry(id.to_owned())) {
            (Some("begin"), Entry::Vacant(e)) => {
                let object = value["object"]
                    .as_str()
                    .and_then(|raw| ContentDigest::parse(raw).ok());
                if objects.is_some() && object.is_none() {
                    issues.insert("缺少请求体身份");
                }
                e.insert((object, None));
            }
            (Some("end"), Entry::Occupied(mut e))
                if e.get().1.is_none() && value["body_bytes"].is_u64() =>
            {
                let size = value["body_bytes"].as_u64();
                e.get_mut().1 = size;
                if let (Some(objects), Some(object), Some(bytes)) =
                    (objects.as_mut(), &e.get().0, size)
                {
                    // 失败请求和重试都从正文起点发送。最长已发送前缀只算一次，其余均为重复字节。
                    let longest = objects.entry(object.clone()).or_default();
                    *longest = (*longest).max(bytes);
                }
            }
            _ => {
                issues.insert("计量编号重复、顺序或格式无效");
            }
        }
    }
    if !initialized {
        issues.insert("缺少计量初始化记录");
    }
    if requests.values().any(|(_, size)| size.is_none()) {
        issues.insert("部分请求中断");
    }
    let bytes = requests
        .into_values()
        .filter_map(|(_, size)| size)
        .try_fold(0u64, u64::checked_add)
        .unwrap_or_else(|| {
            issues.insert("计量溢出");
            0
        });
    (bytes, issues)
}

pub fn run(
    directory: &Path,
    expected: Option<&Path>,
    output: &Path,
    ctx: &Inputs,
    repo: Option<String>,
) -> Result<(), BuilderError> {
    let session = Run::new(ctx, repo, None).map_err(|_| invalid("无法打开计量附件密钥"))?;
    let mut issues = BTreeSet::new();
    let mut names: BTreeMap<String, String> = match expected {
        None => BTreeMap::new(),
        Some(path) => fs::read(path)
            .ok()
            .and_then(|b| from_slice(&b).ok())
            .unwrap_or_else(|| {
                issues.insert("无法核对预期计量来源".to_string());
                BTreeMap::new()
            }),
    };
    for item in fs::read_dir(directory)? {
        let item = item?;
        if item.file_type()?.is_dir() {
            let name = item.file_name().to_string_lossy().into_owned();
            names.entry(name.clone()).or_insert(name);
        }
    }
    let mut sources = Vec::new();
    let mut total = 0u64;
    let mut objects = HashMap::new();
    let mut index_bytes = 0u64;
    let mut private_bytes = 0u64;
    for (name, label) in names {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(invalid("invalid metrics source"));
        }
        let publication = name.starts_with("nixcache-upload-publish-attempt-");
        let private = publication || name.starts_with("nixcache-upload-build-");
        let mut errors = BTreeSet::new();
        let mut bytes = 0u64;
        let mut files = 0;
        let root = directory.join(&name);
        if !root.is_symlink()
            && let Ok(items) = fs::read_dir(root)
        {
            for file in items {
                let Ok(file) = file else {
                    errors.insert("无法读取计量目录");
                    continue;
                };
                let path = file.path();
                let extension = if private { "enc" } else { "jsonl" };
                if !path.extension().is_some_and(|ext| ext == extension) {
                    continue;
                }
                files += 1;
                if file.file_type().is_ok_and(|t| t.is_file())
                    && file.metadata().is_ok_and(|m| m.len() <= JOURNAL_LIMIT)
                    && let Ok(mut data) = fs::read(path)
                {
                    let (count, problems) = if private {
                        let Ok(raw) = open_metrics(&session, &name, &mut data) else {
                            errors.insert("计量附件认证失败");
                            continue;
                        };
                        journal(raw, Some(&mut objects))
                    } else {
                        journal(&data, None)
                    };
                    bytes = bytes
                        .checked_add(count)
                        .ok_or_else(|| invalid("metrics overflow"))?;
                    errors.extend(problems);
                } else {
                    errors.insert("计量文件不可读或超过上限");
                }
            }
        }
        if private && files > 1 {
            errors.insert("计量附件重复");
            bytes = 0;
        }
        if files == 0 {
            errors.insert("缺少计量文件");
        }
        sources.push(json!({"key":name,"label":label,"bytes":bytes,"complete":errors.is_empty()}));
        total = total
            .checked_add(bytes)
            .ok_or_else(|| invalid("metrics overflow"))?;
        if private {
            private_bytes += bytes;
            if publication {
                index_bytes += bytes;
            }
        }
        issues.extend(errors.into_iter().map(|issue| format!("{label} {issue}")));
    }
    let unassigned: Vec<String> = expected
        .and_then(|p| fs::read(p.with_extension("json.unassigned")).ok())
        .and_then(|data| from_slice(&data).ok())
        .unwrap_or_default();
    if sources.is_empty() && unassigned.is_empty() {
        issues.insert("没有可核对的计量来源".into());
    }
    let duplicates = issues
        .is_empty()
        .then(|| private_bytes - objects.values().sum::<u64>());
    let count = issues.is_empty().then_some(objects.len());
    let index_bytes = issues.is_empty().then_some(index_bytes);
    let report = json!({"measuredAt":timestamp::precise_z(UtcDateTime::now()),"uploads":{"bytes":total,"indexBytes":index_bytes,"duplicateBytes":duplicates,"distinctBodies":count,"sources":sources,"unassigned":unassigned,"issues":issues,"complete":issues.is_empty()}});
    fs::write(output, to_vec_pretty(&report)?)?;
    if !issues.is_empty() {
        return Err(invalid("incomplete upload metrics; partial report saved"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retries_and_truncated_records() {
        let data = br#"{"event":"journal","version":1}
{"event":"begin","id":"first"}
{"event":"end","id":"first","body_bytes":12}
{"event":"begin","id":"retry"}
{"event":"end","id":"retry","body_bytes":25}"#;
        assert_eq!(journal(data, None), (37, BTreeSet::new()));
        let (bytes, issues) = journal(&data[..data.len() - 1], None);
        assert_eq!(bytes, 12);
        assert_eq!(issues.len(), 2);
        assert!(
            !journal(&[data.as_slice(), b"\n", data].concat(), None)
                .1
                .is_empty()
        );
    }
}
