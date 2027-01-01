//! 命令结果与诊断始终按各自的可见性输出，级别过滤仅作用于本机运行日志。
use std::{
    io::{IsTerminal, stderr},
    path::PathBuf,
};

use clap::ValueEnum;
use nixcache_core::output::RUNTIME;
use time::{UtcOffset, format_description::well_known::Rfc3339};
use tracing::Subscriber;
use tracing_subscriber::{
    Layer,
    filter::{LevelFilter, filter_fn},
    fmt::{self, MakeWriter, time::OffsetTime},
    layer::SubscriberExt,
    registry,
    util::SubscriberInitExt,
};

use crate::diagnostic;

/// 只接受具名级别，避免空值、数字或过滤表达式改变日志范围。
#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub enum LogLevel {
    #[default]
    Off,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl From<LogLevel> for LevelFilter {
    fn from(level: LogLevel) -> Self {
        match level {
            LogLevel::Off => Self::OFF,
            LogLevel::Error => Self::ERROR,
            LogLevel::Warn => Self::WARN,
            LogLevel::Info => Self::INFO,
            LogLevel::Debug => Self::DEBUG,
            LogLevel::Trace => Self::TRACE,
        }
    }
}

pub fn install(path: Option<PathBuf>, warning: Option<PathBuf>, local: bool, level: LogLevel) {
    subscriber(path, warning, local, level, stderr, stderr().is_terminal()).init();
}

fn subscriber(
    path: Option<PathBuf>,
    warning: Option<PathBuf>,
    local: bool,
    level: LogLevel,
    writer: impl for<'a> MakeWriter<'a> + 'static,
    ansi: bool,
) -> impl Subscriber {
    let level = LevelFilter::from(level);
    let runtime = (local && level != LevelFilter::OFF).then(|| {
        let offset = UtcOffset::from_hms(8, 0, 0).expect("本机运行日志固定使用东八区");
        fmt::layer()
            .with_writer(writer)
            .with_timer(OffsetTime::new(offset, Rfc3339))
            .with_ansi(ansi)
            .with_target(true)
            .with_line_number(true)
            .with_thread_ids(true)
            // 排除父 span，避免带入第三方请求的地址和请求头。
            .with_filter(filter_fn(move |meta| {
                meta.is_event() && meta.target() == RUNTIME && meta.level() <= &level
            }))
    });
    registry()
        .with(diagnostic::layer(path, warning, local))
        .with(runtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nixcache_core::{private_diagnostic, runtime_debug, runtime_info};
    use std::fs;
    use tempfile::tempdir;
    use tracing::{info_span, subscriber::with_default, warn};

    #[test]
    fn runtime_events_do_not_expose_span_fields_or_private_diagnostics() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("private");
        let log = directory.path().join("runtime");
        for (level, lines) in [(LogLevel::Info, 1), (LogLevel::Debug, 2)] {
            let file = fs::File::create(&log).unwrap();
            let trace = path.with_extension(lines.to_string());
            let subscriber = subscriber(Some(trace.clone()), None, true, level, file, false);
            with_default(subscriber, || {
                let _span = info_span!("request", url = "private-url").entered();
                warn!("private-header");
                private_diagnostic!("private-failure");
                runtime_info!("代理已启动");
                runtime_debug!("归档已下载");
            });
            let output = fs::read_to_string(&log).unwrap();
            assert_eq!(output.lines().count(), lines);
            assert!(output.contains("代理已启动"));
            assert_eq!(output.contains("归档已下载"), lines == 2);
            assert!(!output.contains("private"));
            assert_eq!(fs::read_to_string(trace).unwrap(), "private-failure\n");
        }
    }
}
