//! 上传量按客户端消费分块的时刻划入构建窗口，重叠耗时按所有传输区间的并集计算。
use std::{fs, path::Path};

use error2::prelude::*;

use super::{Failure, Failures, Problem, metrics_error, problem, scan};
use crate::{BuilderError, error::builder_error};

pub(super) struct Window {
    start: u64,
    end: u64,
    bytes: u64,
    spans: Vec<(u64, u64)>,
}

impl Window {
    pub(super) fn record(&mut self, chunks: &[(u64, u64)]) -> Result<(), Problem> {
        for &(at, n) in chunks {
            if (self.start..self.end).contains(&at) {
                self.bytes = self.bytes.checked_add(n).context(problem::Overflow2)?;
            }
        }
        if let (Some(&(first, _)), Some(&(last, _))) = (chunks.first(), chunks.last()) {
            self.spans.push((first.max(self.start), last.min(self.end)));
        }
        Ok(())
    }

    fn overlap(mut self) -> Result<u64, BuilderError> {
        self.spans.sort_unstable();
        let mut cursor = self.start;
        let mut overlap = 0u64;
        for (first, last) in self.spans {
            // 完全落在窗口以外或与先前请求重合时没有新增时长。
            let extra = last.saturating_sub(cursor.max(first));
            overlap = overlap
                .checked_add(extra)
                .context(metrics_error::Overflow2)
                .context(builder_error::Metrics2)?;
            cursor = cursor.max(last);
        }
        Ok(overlap)
    }
}

#[must_use]
pub(crate) struct Transfer {
    pub(crate) total: u128,
    pub(crate) bytes: Option<u64>,
    pub(crate) overlap: Option<u64>,
}

pub(crate) fn during_build(
    file: &Path,
    start: Option<u64>,
    end: Option<u64>,
) -> Result<Transfer, BuilderError> {
    let data = fs::read(file).context(builder_error::Io2)?;
    let mut window = start
        .zip(end)
        .filter(|(a, b)| a <= b)
        .map(|(start, end)| Window {
            start,
            end,
            bytes: 0,
            spans: Vec::new(),
        });
    let (total, problems) = scan(&data, None, window.as_mut());
    let failures = problems
        .into_iter()
        .map(|problem| Failure {
            problem,
            label: "构建上传".into(),
            path: file.to_owned(),
        })
        .collect();
    if let Some(value) = Failures::from_vec(failures) {
        return metrics_error::Incomplete2 { value }
            .fail()
            .context(builder_error::Metrics2);
    }
    Ok(Transfer {
        total,
        bytes: window.as_ref().map(|window| window.bytes),
        overlap: window.map(Window::overlap).transpose().attach()?,
    })
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn crossing_requests_use_half_open_chunks_and_union_of_intervals() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("uploads");
        let raw = br#"{"event":"journal","version":1}
{"event":"begin","id":"a"}
{"event":"begin","id":"b"}
{"event":"end","id":"b","body_bytes":80,"timeline":[[1030,40],[1060,40]]}
{"event":"end","id":"a","body_bytes":90,"timeline":[[1010,30],[1080,20],[1100,40]]}"#;
        fs::write(&path, raw).unwrap();
        let timing = during_build(&path, Some(1000), Some(1100)).unwrap();
        assert_eq!(
            (timing.total, timing.bytes, timing.overlap),
            (170, Some(130), Some(90))
        );
        let no_window = during_build(&path, None, None).unwrap();
        assert_eq!(
            (no_window.total, no_window.bytes, no_window.overlap),
            (170, None, None)
        );
        fs::write(&path, raw.split_last().unwrap().1).unwrap();
        assert!(during_build(&path, Some(1000), Some(1100)).is_err());
    }
}
