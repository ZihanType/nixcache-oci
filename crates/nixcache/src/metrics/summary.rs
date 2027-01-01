//! 仅使用解析后的平台和尝试生成来源标签，省略目录、外部作业名称和私有原因链。
use super::Uploads;
use crate::gc_report::format_size;

fn amount(bytes: u128, complete: bool) -> String {
    let value = format_size(bytes);
    if complete {
        value
    } else {
        format!("至少 {value}（不完整）")
    }
}

impl Uploads<'_> {
    pub(super) fn summary(&self, has_private: bool) -> String {
        let mut text = format!(
            "## 本次实际上传量\n\n**{}**\n\n",
            amount(self.bytes, self.complete)
        );
        if !self.unassigned.is_empty() {
            text.push_str(&format!(
                "未分配 Runner，未执行上传的任务共 {} 个。\n\n",
                self.unassigned.len()
            ));
        }
        if !self.complete {
            text.push_str("> ⚠️ **上传计量不完整** ");
            text.push_str(
                &self
                    .issues
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("，"),
            );
            text.push_str("。\n\n");
        }
        if has_private {
            let count = self
                .distinct_bodies
                .map_or_else(|| "未知".to_owned(), |n| n.to_string());
            let bytes = |n: Option<u128>| n.map_or_else(|| "未知".to_owned(), format_size);
            text.push_str(&format!("构建与发布的请求体去重后 {count} 份，重复发送 {}，索引与账本 {}。重复发送和索引开销已计入总量。\n\n",
                bytes(self.duplicate_bytes), bytes(self.index_bytes)));
        }
        text.push_str("|上传来源|本次上传|\n|---|---:|\n");
        for source in &self.sources {
            text.push_str(&format!(
                "|{}|{}|\n",
                source.label,
                amount(source.bytes, source.complete)
            ));
        }
        text.push_str("\n<sub>上传量记录 HTTP 客户端实际消费的请求体，包含失败重试，不含 HTTP/TLS 开销。仅覆盖已取得记录的各次运行尝试。KB、MB、GB 按 1024 进位。</sub>\n");
        text
    }
}
