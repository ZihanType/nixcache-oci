// 缓存时间按 UTC 比较。既有字符串参与分片哈希，读取时只解析，不覆盖原文。
use time::{OffsetDateTime, UtcDateTime, format_description::well_known::Rfc3339};

pub fn parse(value: &str) -> Option<UtcDateTime> {
    // time 的 RFC 3339 解析器允许任意单字节分隔符，旧缓存只接受 T、t 或空格。
    if !matches!(value.as_bytes().get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    OffsetDateTime::parse(value, &Rfc3339)
        .ok()?
        .checked_to_utc()
}

/// 索引、构建回执和 GC 截止时间使用整秒 UTC，不对小数四舍五入。
pub fn seconds_z(at: UtcDateTime) -> String {
    format!("{}Z", whole_seconds(at))
}

/// 上传时间账本和筛选摘要沿用显式 UTC 偏移。
pub fn precise_offset(at: UtcDateTime) -> String {
    precise(at, "+00:00")
}

/// 报表保持原有 JSON 字符串及 UTC 后缀。
pub fn precise_z(at: UtcDateTime) -> String {
    precise(at, "Z")
}

fn whole_seconds(at: UtcDateTime) -> String {
    let (hour, minute, second) = at.as_hms();
    format!("{}T{hour:02}:{minute:02}:{second:02}", at.date())
}

fn precise(at: UtcDateTime, suffix: &str) -> String {
    let base = whole_seconds(at);
    // 历史格式按毫秒、微秒、纳秒分组保留尾零。
    let nanos = at.nanosecond();
    if nanos == 0 {
        format!("{base}{suffix}")
    } else if nanos.is_multiple_of(1_000_000) {
        format!("{base}.{:03}{suffix}", at.millisecond())
    } else if nanos.is_multiple_of(1_000) {
        format!("{base}.{:06}{suffix}", at.microsecond())
    } else {
        format!("{base}.{nanos:09}{suffix}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_arch = "wasm32")]
    use wasm_bindgen_test::wasm_bindgen_test;

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn clock_round_trip() {
        let now = UtcDateTime::now();
        assert_eq!(parse(&precise_z(now)), Some(now));
        assert_eq!(parse(&precise_offset(now)), Some(now));
    }

    #[test]
    fn preserves_precision_and_normalizes_offsets() {
        for fraction in ["", ".120", ".001230", ".000001230"] {
            let at = parse(&format!("2026-01-01T02:00:00{fraction}+08:00")).unwrap();
            let base = "2025-12-31T18:00:00";
            assert_eq!(seconds_z(at), format!("{base}Z"));
            assert_eq!(precise_z(at), format!("{base}{fraction}Z"));
            assert_eq!(precise_offset(at), format!("{base}{fraction}+00:00"));
        }
        assert_eq!(parse("2026-01-01 00:00:00Z"), parse("2026-01-01t00:00:00z"));
        for value in [
            "2026-01-01_00:00:00Z",
            "2026-01-01T00:00:00",
            "2026-02-29T00:00:00Z",
            "9999-12-31T23:59:59-01:00",
        ] {
            assert_eq!(parse(value), None, "{value}");
        }
    }
}
