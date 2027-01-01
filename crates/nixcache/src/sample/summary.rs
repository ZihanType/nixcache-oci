//! 平台公开摘要只包含计数、时长和发送量，私有清单与来源路径仅保留在密文。
use super::{Role, Sample, Scenario, Source};
use crate::{
    gc_report::format_size,
    stage::{ms, rows},
};

fn number(value: Option<usize>) -> String {
    value.map_or_else(|| "未知".to_owned(), |n| n.to_string())
}

fn bytes(value: Option<u128>) -> String {
    value.map_or_else(|| "未知".to_owned(), format_size)
}

impl Sample<'_> {
    pub(super) fn summary(&self) -> String {
        let p = &self.performance;
        let c = &p.counts;
        let timing = &self.timing;
        let scenario = match p.scenario {
            Some(Scenario::Hit) => "完全命中候选",
            Some(Scenario::Incremental) => "日常增量",
            Some(Scenario::Cold) => "冷构建",
            None => "样本待核实",
        };
        let private = if c.local.is_some() {
            let new = self
                .paths
                .iter()
                .filter(|p| p.role != Role::Probe && p.source != Source::Local);
            let cached = new
                .clone()
                .filter(|p| {
                    matches!(
                        p.source,
                        Source::Private | Source::CrossRunner | Source::Rerun
                    )
                })
                .count();
            format!("{cached} / {}", new.count())
        } else {
            "未知".to_owned()
        };
        let mut latency = timing.latency_ms.clone();
        latency.sort_unstable();
        // 最邻近秩中位数，偶数样本取中间两个值中的较小者。
        let median = latency
            .len()
            .checked_sub(1)
            .map(|last| latency[last.div_euclid(2)]);
        [
            "### 构建复用与上传耗时".to_owned(),
            format!("构建前覆盖 {} / {}，新增路径中私有复制 {private}，其中同轮跨机 {}，重跑 {}。", c.covered, c.total, number(c.cross_runner), number(c.rerun)),
            format!("构建 {}，期间上传 {}，传输与构建重叠 {}，收尾等待 {}。", ms(timing.build_ms), bytes(timing.upload_bytes.map(u128::from)), ms(timing.overlap_ms), ms(timing.finish_ms)),
            format!("通知至候选核实延迟中位数 {}，已知 {} 个，未知 {} 个。", ms(median), latency.len(), timing.unknown),
            format!("### 第 {} 次尝试 · {scenario}", p.attempt),
            format!("构建前准备共 {}，目标登记 {}（发现目标 {}，求值 {}，核对选定输出 {}），代理启动 {}。代理并行遍历本地依赖 {} 和加载验签索引 {}（{} 条）。后台排空 {}。",
                ms(p.startup_ms), ms(p.registration_ms),ms(p.discovery_ms),ms(p.evaluation_ms),ms(p.selection_ms),ms(p.proxy_ms),ms(p.traversal_ms),ms(p.index_ms),number(p.index_entries),ms(p.drain_ms)),
            format!("收尾核实登记范围 {}，查询本机闭包 {}，核对与补漏 {}。", ms(p.scope_ms), ms(p.closure_ms), ms(p.reconcile_ms)),
            format!("不含探针共 {} 条路径，本地已有 {}，内存复用 {}，远端核对 {}，补漏 {}，上传 {}，实际复制 {}。", c.total, number(c.local), number(c.memory), number(c.remote), number(c.fallback), c.uploaded, number(c.copied)),
            format!("包含探针和重试的实际发送量 {}。", bytes(p.sent_bytes)),
            rows(p.total.as_ref(), p.phases.as_ref()),
            String::new(),
        ].join("\n\n")
    }
}
