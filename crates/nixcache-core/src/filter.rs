use crate::error::core_error;
use crate::error::index_error;
use crate::error::shard_error;
use error2::prelude::*;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    ops::Deref,
    str::FromStr,
};

use crate::{JobId, RunId};
use strum::EnumString;
use time::UtcDateTime;

use crate::{
    error::CoreError,
    timestamp,
    types::{IndexEntry, StoreHash, SystemArch},
};

/// 依赖图遍历与级联模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, EnumString)]
#[strum(ascii_case_insensitive)]
pub enum CascadeMode {
    #[default]
    #[strum(serialize = "exact")]
    Exact,
    #[strum(serialize = "dependents")]
    Dependents,
    #[strum(serialize = "transitive")]
    Transitive,
    #[strum(serialize = "full")]
    FullTree,
}

/// 时间范围过滤
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimeFilter {
    Before(UtcDateTime),
    After(UtcDateTime),
    Between(TimeRange),
}

/// 体积范围过滤
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SizeFilter {
    MinBytes(u64),
    MaxBytes(u64),
    Range(SizeRange),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeRange {
    start: UtcDateTime,
    end: UtcDateTime,
}
impl TimeFilter {
    /// `None` 表示起点不早于终点，不能构造有效时间区间，由参数入口报告。
    pub fn between(start: UtcDateTime, end: UtcDateTime) -> Option<Self> {
        (start < end).then_some(Self::Between(TimeRange { start, end }))
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeRange {
    min: u64,
    max: u64,
}
impl SizeFilter {
    /// `None` 表示下限大于上限，不能构造有效大小区间，由参数入口报告。
    pub fn range(min: u64, max: u64) -> Option<Self> {
        (min <= max).then_some(Self::Range(SizeRange { min, max }))
    }
}

/// 排序字段
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, EnumString)]
#[strum(ascii_case_insensitive)]
pub enum SortBy {
    #[default]
    #[strum(serialize = "date")]
    AddedDate,
    #[strum(serialize = "size")]
    NarSize,
    #[strum(serialize = "name")]
    Name,
    #[strum(serialize = "hash")]
    StoreHash,
}

/// 排序方向
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, EnumString)]
#[strum(ascii_case_insensitive)]
pub enum SortOrder {
    #[default]
    #[strum(serialize = "desc")]
    Desc,
    #[strum(serialize = "asc")]
    Asc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display)]
pub enum MatchReason {
    #[strum(serialize = "System Architecture Match")]
    System,
    #[strum(serialize = "Explicit Hash Match")]
    Hash,
    #[strum(serialize = "Pattern Match")]
    Pattern,
    #[strum(serialize = "Time Range Match")]
    Time,
    #[strum(serialize = "Size Threshold Match")]
    Size,
    #[strum(serialize = "Origin Job Match")]
    Job,
    #[strum(serialize = "Origin Run Match")]
    Run,
}

/// 空模式会匹配所有名称，只有显式全选才允许省略过滤条件。
///
/// ```compile_fail
/// use nixcache_core::FilterPredicates;
/// let mut selectors = FilterPredicates::default();
/// selectors.patterns.push(String::new());
/// ```
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern(String);

#[derive(Debug, Error2)]
#[error2(display("筛选模式不能为空"))]
pub struct EmptyPattern {
    backtrace: Backtrace,
}

impl FromStr for Pattern {
    type Err = EmptyPattern;
    fn from_str(pattern: &str) -> Result<Self, Self::Err> {
        if pattern.trim().is_empty() {
            return EmptyPattern2.fail();
        }
        Ok(Self(pattern.to_owned()))
    }
}
impl Pattern {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// 统一的纯过滤谓词集合容器
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterPredicates {
    /// 显式匹配的 StoreHash 集合
    pub store_hashes: HashSet<StoreHash>,
    /// 名称、StorePath 或 NarBasename 匹配模式 (Glob / Substring)
    pub patterns: Vec<Pattern>,
    /// 目标系统架构过滤
    pub systems: HashSet<SystemArch>,
    /// 时间范围条件
    pub time_filter: Option<TimeFilter>,
    /// 体积阈值条件
    pub size_filter: Option<SizeFilter>,
    /// CI Job 条件
    pub origin_jobs: HashSet<JobId>,
    /// CI Run ID 条件
    pub origin_runs: HashSet<RunId>,
}

impl FilterPredicates {
    /// 判断是否完全没有任何过滤条件
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.store_hashes.is_empty()
            && self.patterns.is_empty()
            && self.systems.is_empty()
            && self.time_filter.is_none()
            && self.size_filter.is_none()
            && self.origin_jobs.is_empty()
            && self.origin_runs.is_empty()
    }

    /// 判断是否存在除架构过滤以外的具体条目过滤条件
    #[inline]
    pub fn has_item_filters(&self) -> bool {
        !self.store_hashes.is_empty()
            || !self.patterns.is_empty()
            || self.time_filter.is_some()
            || self.size_filter.is_some()
            || !self.origin_jobs.is_empty()
            || !self.origin_runs.is_empty()
    }

    /// 评估单个条目是否命中本谓词条件集合
    /// 返回命中时的匹配原因列表（若未命中返回 None）
    /// `None` 表示条目不满足筛选条件，不产生匹配说明。
    pub fn evaluate_entry(&self, hash: &StoreHash, entry: &IndexEntry) -> Option<MatchReasons> {
        // 1. 系统架构前置过滤
        if !self.systems.is_empty() {
            if let Some(sys) = &entry.system {
                if !self.systems.contains(sys) {
                    return None;
                }
            } else {
                return None;
            }
        }

        // 若仅指定了架构过滤，没有其他具体条件，则直接算作架构匹配成功
        if self.is_empty() {
            return None;
        }
        if !self.has_item_filters() {
            return Some(MatchReasons(vec![MatchReason::System]));
        }

        let mut reasons = Vec::new();

        // 2. 精确 Hash 匹配
        if self.store_hashes.contains(hash) {
            reasons.push(MatchReason::Hash);
        }

        // 3. 名称 / 路径模式匹配 (Glob / Substring)
        for pat in &self.patterns {
            if matches_pattern(pat, &entry.name)
                || matches_pattern(pat, &entry.narinfo_meta.store_path)
                || matches_pattern(pat, &entry.narinfo_meta.nar_basename)
            {
                reasons.push(MatchReason::Pattern);
                break;
            }
        }

        // 4. 时间范围匹配
        if let Some(ref tf) = self.time_filter {
            let added_utc = entry.added.utc();
            let time_matched = match tf {
                TimeFilter::Before(dt) => added_utc < *dt,
                TimeFilter::After(dt) => added_utc > *dt,
                TimeFilter::Between(TimeRange { start, end }) => {
                    added_utc > *start && added_utc < *end
                }
            };
            if time_matched {
                reasons.push(MatchReason::Time);
            }
        }

        // 5. 体积阈值匹配
        if let Some(ref sf) = self.size_filter {
            let size_matched = match sf {
                SizeFilter::MinBytes(min) => entry.nar_size.get() >= *min,
                SizeFilter::MaxBytes(max) => entry.nar_size.get() <= *max,
                SizeFilter::Range(SizeRange { min, max }) => {
                    entry.nar_size.get() >= *min && entry.nar_size.get() <= *max
                }
            };
            if size_matched {
                reasons.push(MatchReason::Size);
            }
        }

        // 6. CI Job / Run ID 精确匹配
        if let Some(origin) = &entry.origin {
            if self.origin_jobs.contains(&origin.job_id) {
                reasons.push(MatchReason::Job);
            }
            if self.origin_runs.contains(&origin.run_id) {
                reasons.push(MatchReason::Run);
            }
        }

        if reasons.is_empty() {
            None
        } else {
            Some(MatchReasons(reasons))
        }
    }

    /// 返回谓词列表的描述项
    pub fn describe(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if !self.store_hashes.is_empty() {
            parts.push(format!("hashes=[{} items]", self.store_hashes.len()));
        }
        if !self.patterns.is_empty() {
            parts.push(format!(
                "patterns=[{}]",
                self.patterns
                    .iter()
                    .map(Pattern::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !self.systems.is_empty() {
            let mut sys_names: Vec<_> = self.systems.iter().map(|s| s.as_str()).collect();
            sys_names.sort();
            parts.push(format!("systems=[{}]", sys_names.join(", ")));
        }
        if let Some(ref tf) = self.time_filter {
            match tf {
                TimeFilter::Before(dt) => {
                    parts.push(format!("older_than={}", timestamp::precise_offset(*dt)))
                }
                TimeFilter::After(dt) => {
                    parts.push(format!("newer_than={}", timestamp::precise_offset(*dt)))
                }
                TimeFilter::Between(TimeRange { start, end }) => parts.push(format!(
                    "time_between=({}, {})",
                    timestamp::precise_offset(*start),
                    timestamp::precise_offset(*end)
                )),
            }
        }
        if let Some(ref sf) = self.size_filter {
            match sf {
                SizeFilter::MinBytes(min) => parts.push(format!("min_size={}B", min)),
                SizeFilter::MaxBytes(max) => parts.push(format!("max_size={}B", max)),
                SizeFilter::Range(SizeRange { min, max }) => {
                    parts.push(format!("size_range=[{}B, {}B]", min, max))
                }
            }
        }
        if !self.origin_jobs.is_empty() {
            let mut jobs: Vec<_> = self.origin_jobs.iter().map(ToString::to_string).collect();
            jobs.sort();
            parts.push(format!("origin_jobs=[{}]", jobs.join(", ")));
        }
        if !self.origin_runs.is_empty() {
            let mut runs: Vec<_> = self.origin_runs.iter().map(|r| r.to_string()).collect();
            runs.sort();
            parts.push(format!("origin_runs=[{}]", runs.join(", ")));
        }
        parts
    }
}

/// 条件选择必须至少指定一项条件，构造后只允许借用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conditions(Box<FilterPredicates>);
impl Deref for Conditions {
    type Target = FilterPredicates;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// 声明式缓存选择作用域
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SelectionScope {
    /// 全选模式：匹配所有条目（可限制在特定系统架构集合内）
    All { systems: HashSet<SystemArch> },
    /// 条件过滤模式：基于多维谓词集合进行筛选
    Filtered(Conditions),
    /// 空选择模式：不匹配任何条目（用于未指定条件的默认保护状态）
    #[default]
    None,
}

/// 统一的不可变声明式缓存选择器
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CacheSelector {
    /// 目标匹配作用域
    pub scope: SelectionScope,
    /// 级联展开模式
    pub cascade_mode: CascadeMode,
}

impl CacheSelector {
    /// 构造全选选择器（可选传入架构约束）
    pub fn all(systems: HashSet<SystemArch>) -> Self {
        Self {
            scope: SelectionScope::All { systems },
            cascade_mode: CascadeMode::Exact,
        }
    }

    /// 构造基于谓词过滤的选择器
    pub fn filtered(predicates: FilterPredicates) -> Self {
        Self {
            scope: if predicates.is_empty() {
                SelectionScope::None
            } else {
                SelectionScope::Filtered(Conditions(Box::new(predicates)))
            },
            cascade_mode: CascadeMode::Exact,
        }
    }

    /// 构造空选择器
    pub fn none() -> Self {
        Self {
            scope: SelectionScope::None,
            cascade_mode: CascadeMode::Exact,
        }
    }

    /// 链式设置级联展开模式
    pub fn with_cascade(mut self, cascade_mode: CascadeMode) -> Self {
        self.cascade_mode = cascade_mode;
        self
    }

    /// 提取该选择器所约束的系统架构集合（若有）
    /// `None` 表示选择器没有指定系统集合，调用方无需按架构缩小范围。
    pub fn target_systems(&self) -> Option<&HashSet<SystemArch>> {
        match &self.scope {
            SelectionScope::All { systems } => {
                if systems.is_empty() {
                    None
                } else {
                    Some(systems)
                }
            }
            SelectionScope::Filtered(predicates) => {
                if predicates.systems.is_empty() {
                    None
                } else {
                    Some(&predicates.systems)
                }
            }
            SelectionScope::None => None,
        }
    }

    /// 生成选择器的可读描述信息
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();

        match &self.scope {
            SelectionScope::All { systems } => {
                parts.push("all=true".to_string());
                if !systems.is_empty() {
                    let mut sys_names: Vec<_> = systems.iter().map(|s| s.as_str()).collect();
                    sys_names.sort();
                    parts.push(format!("systems=[{}]", sys_names.join(", ")));
                }
            }
            SelectionScope::Filtered(predicates) => {
                parts.extend(predicates.describe());
            }
            SelectionScope::None => {
                parts.push("none=true".to_string());
            }
        }

        if self.cascade_mode != CascadeMode::Exact {
            parts.push(format!("cascade={:?}", self.cascade_mode).to_lowercase());
        }

        if parts.is_empty() {
            "Default Scope (Exact Match / All)".to_string()
        } else {
            parts.join(", ")
        }
    }
}

/// 直接命中至少有一项依据。
///
/// ```compile_fail
/// use nixcache_core::QueryReason;
/// let invalid = QueryReason::Direct(Vec::new());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct MatchReasons(Vec<MatchReason>);

impl MatchReasons {
    pub fn as_slice(&self) -> &[MatchReason] {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryReason {
    All,
    Direct(MatchReasons),
    Dependent(StoreHash),
    Dependency(StoreHash),
}
impl fmt::Display for QueryReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => f.write_str("Select All"),
            Self::Direct(reasons) => f.write_str(
                &reasons
                    .as_slice()
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            Self::Dependent(hash) => write!(f, "Cascade dependent of {hash}"),
            Self::Dependency(hash) => write!(f, "Cascade transitive dependency of {hash}"),
        }
    }
}
/// 查询结果只读，避免结果集合与命中原因、字节数失去对应关系。
///
/// ```compile_fail
/// use nixcache_core::CacheQueryResult;
/// fn alter(result: &mut CacheQueryResult) {
///     result.matched_entries().clear();
/// }
/// ```
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheQueryResult {
    /// 匹配命中的缓存条目集合 (按 Hash 索引)
    matched_entries: HashMap<StoreHash, IndexEntry>,
    /// 未命中的保留条目集合
    unmatched_entries: HashMap<StoreHash, IndexEntry>,
    /// 初始命中的 StoreHash 列表（未展开级联前）
    initial_matched_hashes: Vec<StoreHash>,
    /// 最终匹配的 StoreHash 列表（已展开级联）
    final_matched_hashes: Vec<StoreHash>,
    /// 命中匹配的原因映射表 (StoreHash -> 命中理由)
    reason_map: HashMap<StoreHash, QueryReason>,
    /// 匹配命中的总 NAR 体积 (字节)
    matched_bytes: u128,
    /// 未命中的总 NAR 体积 (字节)
    unmatched_bytes: u128,
}

impl CacheQueryResult {
    pub fn matched_entries(&self) -> &HashMap<StoreHash, IndexEntry> {
        &self.matched_entries
    }
    pub fn unmatched_entries(&self) -> &HashMap<StoreHash, IndexEntry> {
        &self.unmatched_entries
    }
    pub fn initial_matched_hashes(&self) -> &[StoreHash] {
        &self.initial_matched_hashes
    }
    pub fn final_matched_hashes(&self) -> &[StoreHash] {
        &self.final_matched_hashes
    }
    pub fn reason_map(&self) -> &HashMap<StoreHash, QueryReason> {
        &self.reason_map
    }
    pub fn matched_bytes(&self) -> u128 {
        self.matched_bytes
    }
    pub fn unmatched_bytes(&self) -> u128 {
        self.unmatched_bytes
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let mut pattern = pattern.as_bytes();
    let mut text = text.as_bytes();
    let mut retry = None;
    while let Some((&byte, rest)) = text.split_first() {
        match pattern.split_first() {
            Some((&b'*', suffix)) => {
                pattern = suffix;
                retry = Some((suffix, text));
            }
            Some((&symbol, suffix)) if symbol == b'?' || symbol == byte => {
                pattern = suffix;
                text = rest;
            }
            _ => {
                let Some((suffix, [_, remaining @ ..])) = retry else {
                    return false;
                };
                pattern = suffix;
                text = remaining;
                retry = Some((suffix, remaining));
            }
        }
    }
    pattern.iter().all(|&symbol| symbol == b'*')
}

pub fn matches_pattern(pattern: &Pattern, text: &str) -> bool {
    let pattern = pattern.as_str();
    if pattern.contains('*') || pattern.contains('?') {
        wildcard_match(pattern, text)
    } else {
        text.contains(pattern)
    }
}

/// 纯函数：多维构建缓存选择与依赖图闭包展开引擎
pub fn evaluate_cache_query(
    entries: &HashMap<StoreHash, IndexEntry>,
    selector: &CacheSelector,
) -> Result<CacheQueryResult, CoreError> {
    // 1. 构建正向依赖图 (A -> References) 与 反向依赖图 (B -> Dependents of B)
    let mut forward_graph: HashMap<StoreHash, Vec<StoreHash>> = HashMap::new();
    let mut reverse_graph: HashMap<StoreHash, Vec<StoreHash>> = HashMap::new();

    for (hash, entry) in entries {
        if entry.narinfo_meta.store_path.hash() != hash {
            return Err(shard_error::Path2 {
                hash: hash.clone(),
                path: Box::new(entry.narinfo_meta.store_path.clone()),
            }
            .build()
            .context(core_error::InvalidShard2));
        }
        let deps = entry
            .narinfo_meta
            .reference_hashes()
            .into_iter()
            .filter(|dep| entries.contains_key(dep))
            .collect::<Vec<_>>();
        for dep in &deps {
            reverse_graph
                .entry(dep.clone())
                .or_default()
                .push(hash.clone());
        }
        forward_graph.insert(hash.clone(), deps);
    }

    // 3. 第 1 轮初筛：根据 SelectionScope 匹配初始命中目标 (Initial Matches)
    let mut initial_matched: HashSet<StoreHash> = HashSet::new();
    let mut initial_matched_hashes: Vec<StoreHash> = Vec::new();
    let mut reason_map: HashMap<StoreHash, QueryReason> = HashMap::new();

    for (hash, entry) in entries {
        match &selector.scope {
            SelectionScope::All { systems } => {
                if !systems.is_empty() {
                    if let Some(sys) = &entry.system {
                        if !systems.contains(sys) {
                            continue;
                        }
                    } else {
                        continue;
                    }
                }
                initial_matched.insert(hash.clone());
                initial_matched_hashes.push(hash.clone());
                let reason = QueryReason::All;
                reason_map.insert(hash.clone(), reason);
            }
            SelectionScope::Filtered(predicates) => {
                if let Some(reasons) = predicates.evaluate_entry(hash, entry) {
                    initial_matched.insert(hash.clone());
                    initial_matched_hashes.push(hash.clone());
                    reason_map.insert(hash.clone(), QueryReason::Direct(reasons));
                }
            }
            SelectionScope::None => {
                // 空选择，不命中任何条目
            }
        }
    }

    initial_matched_hashes.sort();

    // 4. 第 2 轮：依据 CascadeMode 展开级联闭包
    let mut total_matched: HashSet<StoreHash> = initial_matched.clone();

    match selector.cascade_mode {
        CascadeMode::Exact => {
            // 仅自身
        }
        CascadeMode::Dependents => {
            // 广度优先遍历反向依赖图（下游消费者）
            let mut queue: VecDeque<StoreHash> = initial_matched.iter().cloned().collect();
            while let Some(curr) = queue.pop_front() {
                if let Some(dependents) = reverse_graph.get(&curr) {
                    for dep in dependents {
                        if total_matched.insert(dep.clone()) {
                            reason_map.insert(dep.clone(), QueryReason::Dependent(curr.clone()));
                            queue.push_back(dep.clone());
                        }
                    }
                }
            }
        }
        CascadeMode::Transitive => {
            // 广度优先遍历前向依赖闭包
            let mut queue: VecDeque<StoreHash> = initial_matched.iter().cloned().collect();
            while let Some(curr) = queue.pop_front() {
                if let Some(deps) = forward_graph.get(&curr) {
                    for dep in deps {
                        if total_matched.insert(dep.clone()) {
                            reason_map.insert(dep.clone(), QueryReason::Dependency(curr.clone()));
                            queue.push_back(dep.clone());
                        }
                    }
                }
            }
        }
        CascadeMode::FullTree => {
            // 双向全闭包：反向依赖 + 前向闭包
            let mut queue: VecDeque<StoreHash> = initial_matched.iter().cloned().collect();
            while let Some(curr) = queue.pop_front() {
                if let Some(dependents) = reverse_graph.get(&curr) {
                    for dep in dependents {
                        if total_matched.insert(dep.clone()) {
                            reason_map.insert(dep.clone(), QueryReason::Dependent(curr.clone()));
                            queue.push_back(dep.clone());
                        }
                    }
                }
                if let Some(deps) = forward_graph.get(&curr) {
                    for dep in deps {
                        if total_matched.insert(dep.clone()) {
                            reason_map.insert(dep.clone(), QueryReason::Dependency(curr.clone()));
                            queue.push_back(dep.clone());
                        }
                    }
                }
            }
        }
    }

    // 5. 分类收集与汇总
    let mut matched_entries = HashMap::new();
    let mut unmatched_entries = HashMap::new();
    let mut final_matched_hashes = Vec::new();
    let mut matched_bytes = 0u128;
    let mut unmatched_bytes = 0u128;

    for (hash, entry) in entries {
        let sum = if total_matched.contains(hash) {
            matched_entries.insert(hash.clone(), entry.clone());
            final_matched_hashes.push(hash.clone());
            &mut matched_bytes
        } else {
            unmatched_entries.insert(hash.clone(), entry.clone());
            &mut unmatched_bytes
        };
        *sum = sum.checked_add(u128::from(entry.nar_size.get())).ok_or(
            index_error::QueryBytesOverflow2
                .build()
                .context(core_error::InvalidIndex2),
        )?;
    }

    final_matched_hashes.sort();

    Ok(CacheQueryResult {
        matched_entries,
        unmatched_entries,
        initial_matched_hashes,
        final_matched_hashes,
        reason_map,
        matched_bytes,
        unmatched_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::fields;
    use time::SignedDuration;

    #[test]
    fn empty_filters_are_never_a_wildcard_and_totals_fit_two_maximal_entries() {
        for raw in ["", "  ", "\t"] {
            assert!(matches!(raw.parse::<Pattern>(), Err(EmptyPattern { .. })));
        }
        let entries = [("0", u64::MAX), ("1", 1)]
            .into_iter()
            .map(|(id, n)| {
                let hash = StoreHash::parse(&id.repeat(32)).unwrap();
                let mut data = fields(&hash, "pkg");
                data.nar_size = n.try_into().unwrap();
                (hash, IndexEntry::try_from(data).unwrap())
            })
            .collect();
        let query = evaluate_cache_query(
            &entries,
            &CacheSelector::filtered(FilterPredicates::default()),
        )
        .unwrap();
        assert!(query.matched_entries().is_empty());
        assert_eq!(
            query.unmatched_bytes(),
            u128::from(u64::MAX).checked_add(1).expect("u128 可容纳")
        );
        let query = evaluate_cache_query(&entries, &CacheSelector::all(HashSet::new())).unwrap();
        assert_eq!(
            query.matched_bytes(),
            u128::from(u64::MAX).checked_add(1).expect("u128 可容纳")
        );
        assert_eq!(query.reason_map().len(), 2);
    }
    #[test]
    fn exact_size_endpoints_and_strict_time_bounds() {
        let hash = StoreHash::parse(&"0".repeat(32)).unwrap();
        let entry = IndexEntry::try_from(fields(&hash, "test")).unwrap();
        let now = entry.added.utc();
        let mut filter = FilterPredicates::default();
        for (start, end, expected) in [(-1, 0, false), (0, 1, false), (-1, 1, true)] {
            filter.time_filter = TimeFilter::between(
                now.checked_add(SignedDuration::seconds(start)).unwrap(),
                now.checked_add(SignedDuration::seconds(end)).unwrap(),
            );
            assert_eq!(filter.evaluate_entry(&hash, &entry).is_some(), expected);
        }
        assert!(TimeFilter::between(now, now).is_none());
        filter.time_filter = None;
        for (min, max, expected) in [
            (100, 100, true),
            (99, 100, true),
            (101, 102, false),
            (100, 101, true),
        ] {
            filter.size_filter = SizeFilter::range(min, max);
            assert_eq!(filter.evaluate_entry(&hash, &entry).is_some(), expected);
        }
        assert!(SizeFilter::range(101, 100).is_none());
    }
}
