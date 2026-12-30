//! 只在交互读取期间接管终止信号。处理函数可能运行在任意 Tokio 线程。
use std::sync::atomic::{AtomicI32, Ordering};

use error2::prelude::*;
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, raise, sigaction};
use nixcache_core::diagnostic;

use super::{TerminalError, terminal_error};

static PENDING: AtomicI32 = AtomicI32::new(0);

extern "C" fn interrupt(number: i32) {
    PENDING.store(number, Ordering::SeqCst);
}

pub(super) fn interrupted() -> bool {
    PENDING.load(Ordering::SeqCst) != 0
}

pub(super) struct Signals(Vec<(Signal, SigAction)>);

impl Signals {
    pub(super) fn install() -> Result<Self, TerminalError> {
        let mut saved = Self(Vec::new());
        let action = SigAction::new(
            SigHandler::Handler(interrupt),
            SaFlags::empty(),
            SigSet::empty(),
        );
        for signal in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP] {
            // SAFETY: 读取操作串行执行，处理函数只写静态原子变量。开始监听代理前恢复。
            let previous =
                unsafe { sigaction(signal, &action) }.context(terminal_error::Signal2)?;
            saved.0.push((signal, previous));
        }
        Ok(saved)
    }

    pub(super) fn finish(mut self, cancelled: bool) -> Result<(), TerminalError> {
        while let Some((signal, previous)) = self.0.last() {
            // SAFETY: 原样恢复此作用域入口保存的信号处置。
            unsafe { sigaction(*signal, previous) }.context(terminal_error::Signal2)?;
            self.0.pop();
        }
        let signal = match PENDING.swap(0, Ordering::SeqCst) {
            0 if cancelled => Signal::SIGINT,
            0 => return Ok(()),
            number => Signal::try_from(number).context(terminal_error::Signal2)?,
        };
        // Bash 后台任务可能继承忽略 SIGINT。终端已经恢复，按原信号终止本次命令。
        let default = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
        // SAFETY: 此处安装系统默认动作，不调用用户代码。
        unsafe { sigaction(signal, &default) }.context(terminal_error::Signal2)?;
        raise(signal).context(terminal_error::Signal2)?;
        terminal_error::Cancelled2.fail()
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for (signal, previous) in self.0.drain(..).rev() {
            // SAFETY: 安装中途失败或栈展开时只恢复已保存的处置。
            if unsafe { sigaction(signal, &previous) }.is_err() {
                diagnostic!("无法还原终端输入前的信号处理方式");
            }
        }
    }
}
