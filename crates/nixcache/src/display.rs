//! 只在显示边界舍入。容量和进度的整数部分可能超过 f64 的精确范围。
use std::{num::NonZeroU128, time::Duration};

pub(crate) fn elapsed(duration: Duration) -> String {
    seconds(round_even(duration.as_nanos(), 1_000_000))
}

pub(crate) fn seconds(ms: impl Into<u128>) -> String {
    let ms = ms.into();
    format!("{}.{:03}", ms.div_euclid(1000), ms.rem_euclid(1000))
}

#[derive(Clone, Copy)]
pub(crate) enum Unit {
    SubKiB,
    KiB,
    MiB,
    GiB,
    TiB,
    PiB,
}

impl Unit {
    fn divisor(self) -> u128 {
        match self {
            Self::SubKiB | Self::KiB => 1 << 10,
            Self::MiB => 1 << 20,
            Self::GiB => 1 << 30,
            Self::TiB => 1 << 40,
            Self::PiB => 1 << 50,
        }
    }

    // GC 显示到百分位，与 1024 相差不超过 0.005（1/200）时晋升到下一级单位。
    pub(crate) fn fits(self, bytes: u128) -> bool {
        let divisor = self.divisor();
        let next = divisor.checked_mul(1024).expect("最大单位为 2 的 50 次方");
        next.checked_sub(bytes)
            .is_some_and(|gap| gap > divisor.div_euclid(200))
    }
}

pub(crate) fn capacity(bytes: u128, unit: Unit, label: &str) -> String {
    let divisor = unit.divisor();
    let (digits, scale) = match unit {
        Unit::SubKiB => (3, 1000),
        _ => (2, 100),
    };
    let whole = bytes.div_euclid(divisor);
    let scaled = bytes
        .rem_euclid(divisor)
        .checked_mul(scale)
        .expect("余数小于 2 的 50 次方，倍率至多 1000");
    let fraction = round_even(scaled, divisor);
    let integer = whole
        .checked_add(fraction.div_euclid(scale))
        .expect("整数部分已缩小至少 1024 倍");
    format!("{integer}.{:0digits$} {label}", fraction.rem_euclid(scale))
}

// 与 Rust 小数格式化一样，中点舍入到偶数。
fn round_even(n: u128, d: u128) -> u128 {
    let q = n.div_euclid(d);
    let r = n.rem_euclid(d);
    let other = d.abs_diff(r);
    if r > other || (r == other && !q.is_multiple_of(2)) {
        q.checked_add(1).expect("有余数时除数至少为 2")
    } else {
        q
    }
}

/// 进度来自本机集合，分子最多 64 位，百分比保留一位小数。
pub(crate) fn tenths(n: u64, d: NonZeroU128) -> u128 {
    round_even(
        u128::from(n).checked_mul(1000).expect("本机进度最多 64 位"),
        d.get(),
    )
}

pub(crate) fn format_percent(value: u128) -> String {
    format!("{}.{}%", value.div_euclid(10), value.rem_euclid(10))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_large_integers_without_losing_low_bits() {
        assert_eq!(elapsed(Duration::from_micros(999_500)), "1.000");
        assert_eq!(elapsed(Duration::from_micros(998_500)), "0.998");
        assert_eq!(seconds(u64::MAX), "18446744073709551.615");
        assert_eq!(
            capacity(u128::MAX, Unit::TiB, "TiB"),
            "309485009821345068724781056.00 TiB"
        );
        assert_eq!(capacity(1152, Unit::KiB, "KiB"), "1.12 KiB");
        assert_eq!(capacity(1408, Unit::KiB, "KiB"), "1.38 KiB");
    }
}
