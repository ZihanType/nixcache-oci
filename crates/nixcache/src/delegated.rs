//! ADR 0049。只监督用户委托的主命令，辅助进程失败仍由调用方处理。
use std::{
    fs::{File, OpenOptions},
    io,
    mem::MaybeUninit,
    os::unix::process::ExitStatusExt,
    process::{self, ExitStatus},
    ptr::null_mut,
};

use error2::prelude::*;
use nix::{
    errno::Errno,
    libc::{self, SIG_DFL, SIG_ERR, SIGKILL},
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use nixcache_core::diagnostic;
use rustix::{
    io::{Errno as TerminalErrno, retry_on_intr},
    termios::{OptionalActions, Termios, tcgetattr, tcsetattr},
};
use tokio::{
    process::Child,
    signal::unix::{Signal as Listener, SignalKind, signal},
};

use crate::diagnostic::render;

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
enum Failure {
    #[error2(display("无法转交命令中止信号，{source}"))]
    Signal { source: Errno, backtrace: Backtrace },
    #[error2(display("无法保存或还原受托命令的终端输入模式，{source}"))]
    Terminal {
        source: TerminalErrno,
        backtrace: Backtrace,
    },
}

pub(crate) struct Supervisor {
    interrupt: Listener,
    terminate: Listener,
    hangup: Listener,
    terminal: Option<(File, Termios)>,
}

impl Supervisor {
    pub(crate) fn new() -> io::Result<Self> {
        // 非交互作业可以没有控制终端。发生信号中止时还原主命令开始前的回显等设置。
        let terminal = match OpenOptions::new().read(true).write(true).open("/dev/tty") {
            Ok(file) => match tcgetattr(&file).context(failure::Terminal2) {
                Ok(mode) => Some((file, mode)),
                Err(error) => {
                    diagnostic!("{}", render(&error));
                    None
                }
            },
            Err(_) => None,
        };
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
            terminal,
        })
    }

    pub(crate) async fn wait(mut self, child: &mut Child) -> io::Result<ExitStatus> {
        loop {
            let received = tokio::select! {
                status = child.wait() => {
                    let status = status?;
                    if status.signal().is_some()
                        && let Some((file, mode)) = &self.terminal
                        && let Err(error) = retry_on_intr(|| tcsetattr(file, OptionalActions::Flush, mode))
                            .context(failure::Terminal2)
                    {
                        diagnostic!("{}", render(&error));
                    }
                    return Ok(status);
                }
                _ = self.interrupt.recv() => Signal::SIGINT,
                _ = self.terminate.recv() => Signal::SIGTERM,
                _ = self.hangup.recv() => Signal::SIGHUP,
            };
            if let Some(id) = child.id() {
                // Unix 的 PID 是正的 pid_t，Tokio 用 u32 表示。
                let pid = i32::try_from(id).map_err(|_| io::ErrorKind::InvalidData)?;
                if let Err(error) = kill(Pid::from_raw(pid), received).context(failure::Signal2) {
                    diagnostic!("{}", render(&error));
                }
            }
        }
    }
}

// 此时终端已恢复，临时目录、代理会话已释放，诊断已交付。不能把信号折算成 128 加编号。
pub(crate) fn terminate(status: ExitStatus) -> ! {
    if let Some(code) = status.code() {
        process::exit(code);
    }
    if let Some(number) = status.signal() {
        // SAFETY: 信号编号来自 wait，重置为系统默认动作，不注册 Rust 回调。
        // 直接调用 libc 也能保留平台特有的实时信号。SIGKILL 不可重置、屏蔽。
        let failed = unsafe {
            let mut unblocked = MaybeUninit::uninit();
            let set = unblocked.as_mut_ptr();
            (number != SIGKILL && libc::signal(number, SIG_DFL) == SIG_ERR)
                || libc::sigemptyset(set) != 0
                || libc::sigaddset(set, number) != 0
                || libc::pthread_sigmask(libc::SIG_UNBLOCK, set, null_mut()) != 0
                || libc::raise(number) != 0
        };
        if failed {
            diagnostic!("无法按受托命令的信号 {number} 终止");
        }
    }
    process::exit(1)
}
