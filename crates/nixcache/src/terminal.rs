//! 见 ADR 0044。令牌和备份密码的提示与读取必须使用同一个控制终端。
mod signals;

use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    os::{
        fd::{AsFd, AsRawFd},
        unix::fs::OpenOptionsExt,
    },
    str::{Utf8Error, from_utf8},
    sync::Mutex,
};

use error2::prelude::*;
use nix::{
    errno::Errno,
    libc::O_NONBLOCK,
    sys::{
        select::{FD_SETSIZE, FdSet, select},
        time::TimeVal,
    },
};
use nixcache_core::{diagnostic, secret_prompt};
use rustix::{
    io::{Errno as TerminalErrno, retry_on_intr},
    termios::{
        InputModes, LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr, tcsetattr,
    },
};
use zeroize::Zeroizing;

use crate::diagnostic::render;
use signals::Signals;

#[derive(Debug, Error2)]
#[error2(module, vis(pub))]
pub enum TerminalError {
    #[error2(display("控制终端读写失败（{source}）"))]
    Io {
        source: io::Error,
        backtrace: Backtrace,
    },
    #[error2(display("无法配置控制终端（{source}）"))]
    Configure {
        source: TerminalErrno,
        backtrace: Backtrace,
    },
    #[error2(display("无法确认控制终端的输入模式"))]
    Mode { backtrace: Backtrace },
    #[error2(display("无法配置输入期间的中止信号（{source}）"))]
    Signal { source: Errno, backtrace: Backtrace },
    #[error2(display("无法等待终端输入（{source}）"))]
    Wait { source: Errno, backtrace: Backtrace },
    #[error2(display("控制终端描述符超出可监听范围"))]
    Descriptor { backtrace: Backtrace },
    #[error2(display("输入包含无效的 UTF-8"))]
    Encoding {
        source: Utf8Error,
        backtrace: Backtrace,
    },
    #[error2(display("交互输入已中止"))]
    Cancelled { backtrace: Backtrace },
    #[error2(display("终端未提交完整输入"))]
    Incomplete { backtrace: Backtrace },
}

// 信号处置属于整个进程。设备和信号保护须覆盖同一段输入，不能嵌套。
static INPUT: Mutex<()> = Mutex::new(());

pub(crate) fn read_secret(prompt: &'static str) -> Result<Zeroizing<String>, TerminalError> {
    let _guard = INPUT.lock().unwrap_or_else(|error| error.into_inner());
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NONBLOCK)
        .open("/dev/tty")
        .context(terminal_error::Io2)?;
    if !usize::try_from(file.as_raw_fd()).is_ok_and(|fd| fd < FD_SETSIZE) {
        return terminal_error::Descriptor2.fail();
    }
    let original = tcgetattr(&file).context(terminal_error::Configure2)?;
    let signals = Signals::install().attach()?;
    let (result, restored) = {
        let mut session = Session {
            file: &mut file,
            original,
            active: true,
        };
        (session.input(prompt).attach(), session.restore().attach())
    };
    signals
        .finish(matches!(result, Err(TerminalError::Cancelled { .. })))
        .attach()?;
    if let Err(error) = restored {
        if let Err(input) = result {
            diagnostic!("{}", render(&input));
        }
        return Err(error);
    }
    result
}

struct Session<'a> {
    file: &'a mut File,
    original: Termios,
    active: bool,
}

impl Session<'_> {
    fn set(&self, mode: &Termios) -> Result<(), TerminalError> {
        // TCSAFLUSH 在切换时丢弃排队的输入，避免第二行粘贴直接确认或被 shell 读取。
        retry_on_intr(|| tcsetattr(&self.file, OptionalActions::Flush, mode))
            .context(terminal_error::Configure2)?;
        let actual = tcgetattr(&self.file).context(terminal_error::Configure2)?;
        if actual.local_modes != mode.local_modes
            || actual.input_modes != mode.input_modes
            || actual.special_codes[SpecialCodeIndex::VMIN]
                != mode.special_codes[SpecialCodeIndex::VMIN]
            || actual.special_codes[SpecialCodeIndex::VTIME]
                != mode.special_codes[SpecialCodeIndex::VTIME]
        {
            return terminal_error::Mode2.fail();
        }
        Ok(())
    }

    fn restore(&mut self) -> Result<(), TerminalError> {
        self.set(&self.original).attach()?;
        self.active = false;
        Ok(())
    }

    fn input(&mut self, prompt: &'static str) -> Result<Zeroizing<String>, TerminalError> {
        let mut mode = self.original.clone();
        mode.local_modes.remove(
            LocalModes::ECHO
                | LocalModes::ECHONL
                | LocalModes::ICANON
                | LocalModes::ISIG
                | LocalModes::IEXTEN,
        );
        mode.input_modes.remove(InputModes::IXON);
        mode.special_codes[SpecialCodeIndex::VMIN] = 1;
        mode.special_codes[SpecialCodeIndex::VTIME] = 0;
        self.set(&mode).attach()?;
        if signals::interrupted() {
            return terminal_error::Cancelled2.fail();
        }
        secret_prompt!(self.file, prompt).context(terminal_error::Io2)?;
        let result = read_line(self.file).attach();
        if let Err(error) = secret_prompt!(self.file, "\n").context(terminal_error::Io2) {
            if result.is_ok() {
                return Err(error);
            }
            diagnostic!("{}", render(&error));
        }
        result
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if self.active && self.restore().is_err() {
            diagnostic!("无法恢复终端输入模式");
        }
    }
}

// macOS 的 /dev/tty 不支持 poll。信号可能由其他线程接收，每 100 毫秒复查中止标志。
fn next_byte(file: &mut File) -> Result<u8, TerminalError> {
    while !signals::interrupted() {
        let mut readers = FdSet::new();
        readers.insert(file.as_fd());
        let mut wait = TimeVal::new(0, 100_000);
        match select(None, &mut readers, None, None, &mut wait) {
            Ok(0) | Err(Errno::EINTR) => continue,
            result => {
                result.context(terminal_error::Wait2)?;
            }
        }
        let mut byte = [0];
        match file.read(&mut byte) {
            Ok(0) => return terminal_error::Incomplete2.fail(),
            // 即使收到一半的方向键序列也要优先处理取消和输入结束。
            Ok(_) if byte[0] == 3 => return terminal_error::Cancelled2.fail(), // Ctrl+C
            Ok(_) if byte[0] == 4 => return terminal_error::Incomplete2.fail(), // Ctrl+D
            Ok(_) => return Ok(byte[0]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error).context(terminal_error::Io2),
        }
    }
    terminal_error::Cancelled2.fail()
}

fn read_line(file: &mut File) -> Result<Zeroizing<String>, TerminalError> {
    let mut bytes = Zeroizing::new(Vec::new());
    loop {
        let byte = next_byte(file).attach()?;
        match byte {
            b'\r' | b'\n' => {
                let value = from_utf8(&bytes).context(terminal_error::Encoding2)?;
                return Ok(Zeroizing::new(value.to_owned()));
            }
            8 | 127 | 23 => {
                let text = from_utf8(&bytes).context(terminal_error::Encoding2)?;
                let len = if byte == 23 {
                    // Ctrl+W 删除末尾空白及前一个词。
                    text.trim_end()
                        .rsplit_once(' ')
                        .map_or(0, |(prefix, _)| prefix.len().saturating_add(1))
                } else {
                    text.char_indices().next_back().map_or(0, |(i, _)| i)
                };
                bytes.truncate(len);
            }
            21 => {
                // Ctrl+U 清空整行，不能借此跳过编码错误。
                from_utf8(&bytes).context(terminal_error::Encoding2)?;
                bytes.clear();
            }
            27 => {
                // 忽略方向键等终端转义序列。
                if matches!(next_byte(file).attach()?, b'[' | b'O') {
                    while !(0x40..=0x7e).contains(&next_byte(file).attach()?) {}
                }
            }
            // 制表符属于空白。交给令牌校验和密码处理，不能在这里拼接两段输入。
            byte if byte == b'\t' || !byte.is_ascii_control() => bytes.push(byte),
            _ => {}
        }
    }
}
