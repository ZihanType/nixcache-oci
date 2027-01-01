//! 命令结果与诊断按用途分流。普通 tracing 事件可能包含 URL 和请求头，默认不输出。
use std::{
    error::Error,
    fmt,
    fs::{File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::Mutex,
};

use error2::Error2;
use nixcache_core::{
    CoreError,
    output::{DIAGNOSTIC, PRIVATE, PUBLIC, RESULT, TERMINAL},
};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, Registry, layer::Context};

use crate::{
    artifact::ArtifactError, credentials::CredentialError, inventory::InventoryError,
    metrics::MetricsError, server::ProxyError, validation::RebuildError, workflow::WorkflowError,
};

/// 每个独立失败保留自己的 error2 传播链。标准库的 source() 还可能包含外部库的深层来源。
pub fn messages(error: &(impl Error2 + 'static)) -> Vec<String> {
    let mut messages = vec![error.backtrace().error_message().into_string()];
    let mut current: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(cause) = current {
        if let Some(error) = cause
            .downcast_ref::<WorkflowError>()
            .or_else(|| cause.downcast_ref::<Box<WorkflowError>>().map(Box::as_ref))
        {
            match error {
                WorkflowError::CommitAndRead { commit, .. } => {
                    messages.extend(self::messages(commit.as_ref()))
                }
                WorkflowError::DiagnosticWrite { failure, .. } => {
                    messages.extend(self::messages(failure.as_ref()))
                }
                _ => {}
            }
        }
        if let Some(RebuildError::CommitAndRead { commit, .. }) =
            cause.downcast_ref::<RebuildError>()
        {
            messages.extend(self::messages(commit.as_ref()));
        }
        if let Some(CredentialError::Both { first, .. }) = cause.downcast_ref::<CredentialError>() {
            messages.extend(self::messages(first.as_ref()));
        }
        if let Some(CoreError::Validation { source, .. }) = cause.downcast_ref::<CoreError>() {
            for item in source.errors() {
                messages.extend(self::messages(item));
            }
        }
        if let Some(ArtifactError::Batch { failures, .. }) = cause.downcast_ref::<ArtifactError>() {
            for failure in failures {
                messages.extend(self::messages(failure));
            }
        }
        if let Some(ProxyError::Multiple { value, .. }) = cause
            .downcast_ref::<ProxyError>()
            .or_else(|| cause.downcast_ref::<Box<ProxyError>>().map(Box::as_ref))
        {
            for item in value.iter() {
                messages.extend(self::messages(item));
            }
        }
        if let Some(InventoryError::Incomplete { value, .. }) =
            cause.downcast_ref::<InventoryError>()
        {
            for item in value.items() {
                if let Some(source) = &item.source {
                    messages.extend(self::messages(source.as_ref()));
                }
            }
        }
        if let Some(MetricsError::Incomplete { value, .. }) = cause.downcast_ref::<MetricsError>() {
            for item in value.items() {
                messages.push(item.trace());
            }
        }
        current = cause.source();
        if let Some(source) = current {
            let detail = source.to_string();
            if !detail.trim().is_empty() && !messages[0].contains(&detail) {
                messages.push(detail);
            }
        }
    }
    messages
}

pub fn render(error: &(impl Error2 + 'static)) -> String {
    messages(error).join("\n")
}

enum Destination {
    Pending(PathBuf),
    Open(File),
    Disabled,
}

impl Destination {
    fn append(&mut self, message: &dyn fmt::Debug) -> io::Result<()> {
        if let Self::Pending(path) = self {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            *self = Self::Open(file);
        }
        if let Self::Open(file) = self {
            writeln!(file, "{message:?}")?;
        }
        Ok(())
    }
}

struct Output {
    warning: Option<PathBuf>,
    local: bool,
    file: Mutex<Destination>,
}

impl Output {
    fn warning(&self, value: &dyn fmt::Debug) {
        // 只转交公开告警，不能从混合了第三方原文的 stderr 反推可公开的内容。
        if let Some(path) = &self.warning {
            if OpenOptions::new()
                .append(true)
                .open(path)
                .and_then(|mut out| writeln!(out, "{value:?}"))
                .is_ok()
            {
                return;
            }
            if writeln!(io::stderr().lock(), "::warning::无法转交公开告警").is_err() {
                return;
            }
        }
        if writeln!(io::stderr().lock(), "{value:?}").is_err() {
            // 订阅器没有其他公开通道，不可递归发出告警。
        }
    }
}

struct Message<'a> {
    warning: bool,
    output: &'a Output,
    target: &'a str,
}

impl Visit for Message<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() != "message" {
            return;
        }
        // 格式参数按原文输出，不附加时间、级别、颜色或 target。
        if self.target == RESULT {
            println!("{value:?}");
            return;
        }
        if self.target == PUBLIC && self.warning {
            self.output.warning(value);
            return;
        }
        if self.target == PUBLIC
            || self.output.local && matches!(self.target, TERMINAL | DIAGNOSTIC)
        {
            // 进度和诊断输出失败不得遮盖原命令的结果。
            let _ = writeln!(io::stderr().lock(), "{value:?}");
        }
        if matches!(self.target, DIAGNOSTIC | PRIVATE) {
            let mut file = self.output.file.lock().unwrap_or_else(|e| e.into_inner());
            if file.append(value).is_err() {
                *file = Destination::Disabled;
                // 订阅器内部不能再记录事件，以免递归或重入文件锁。
                self.output
                    .warning(&format_args!("::warning::无法保存附带诊断"));
            }
        }
    }
}

impl<S: Subscriber> Layer<S> for Output {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let target = event.metadata().target();
        if matches!(target, RESULT | PUBLIC | TERMINAL | DIAGNOSTIC | PRIVATE) {
            event.record(&mut Message {
                warning: *event.metadata().level() == tracing::Level::WARN,
                output: self,
                target,
            });
        }
    }
}

pub(crate) fn layer(
    path: Option<PathBuf>,
    warning: Option<PathBuf>,
    local: bool,
) -> impl Layer<Registry> {
    Output {
        warning,
        local,
        file: Mutex::new(path.map_or(Destination::Disabled, Destination::Pending)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{error::builder_error, workflow::workflow_error};
    use error2::prelude::*;
    use std::io::ErrorKind;
    use tempfile::tempdir;
    use tracing_subscriber::{layer::SubscriberExt, registry};

    #[test]
    fn commit_and_read_have_independent_sites() {
        let commit = io::Error::from(ErrorKind::PermissionDenied).context(builder_error::Io2);
        let read = io::Error::from(ErrorKind::TimedOut).context(workflow_error::Io2);
        let error = read.context(workflow_error::CommitAndRead2 { commit });
        let text = render(&error);
        assert_eq!(text.matches("src/diagnostic.rs:").count(), 3);
        assert!(text.contains(&ErrorKind::PermissionDenied.to_string()));
        assert!(text.contains(&ErrorKind::TimedOut.to_string()));
    }

    #[test]
    fn private_output_is_lazy_exclusive_and_filtered() {
        use crate::error::CommandStderr;
        use base64::{Engine, engine::general_purpose::STANDARD};
        use nixcache_core::{diagnostic, local_notice, private_diagnostic};
        use std::fs::{self, Permissions};
        use std::os::unix::fs::PermissionsExt;
        use tracing::{subscriber::with_default, warn};
        let dir = tempdir().unwrap();
        let path = dir.path().join("events");
        let subscriber = registry().with(layer(Some(path.clone()), None, false));
        let raw = b"private external output\n\xff";
        with_default(subscriber, || {
            warn!("外部输出 secret");
            local_notice!("仅限本机");
            assert!(!path.exists());
            diagnostic!("第一次失败");
            private_diagnostic!("第二次失败");
            let stderr = CommandStderr::from(raw.to_vec());
            assert!(!format!("{stderr:?}").contains("private"));
        });
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!(
                "第一次失败\n第二次失败\nstderr.base64={}\n",
                STANDARD.encode(raw)
            )
        );
        let permissions: Permissions = path.metadata().unwrap().permissions();
        assert_eq!(permissions.mode() & 0o077, 0);
        assert!(Destination::Pending(path).append(&"不可覆盖").is_err());
    }
}
