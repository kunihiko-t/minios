//! stdin/stdout/stderrへの入出力と`print!`系macro。
//!
//! kernelは`write` 1回を1 frameとしてhostへ送る。`core::fmt`は1回の
//! 書式化を何度もの`write_str`へ分けるため、`print!`は1回分を
//! `PRINT_BUFFER_LEN` byteのstack bufferへ溜めてから`write`する。
//! bufferに収まる出力は1 frameになる。
//!
//! 読み手が先に終わったpipeへの書き込み（`EPIPE`）では、`print!`系macroと
//! [`write_stdout`]は何も出さずに[`BROKEN_PIPE_EXIT`]で終了する。Unixでは
//! `SIGPIPE`の既定動作が書き手を終わらせるが、MiniOSにはsignalがないため、
//! library側で同じ扱いにしている。

use core::fmt::{self, Write};

use minios_abi::syscall::{EIO, EPIPE, MAX_READ_LEN, MAX_WRITE_LEN, STDERR, STDOUT};

use crate::{BROKEN_PIPE_EXIT, Errno, Result, check, sys};

/// `print!` 1回分を溜めるstack bufferの長さ。超えた分は満杯ごとに`write`する。
pub const PRINT_BUFFER_LEN: usize = 256;

/// `fd`から最大`buf.len()` byteを読む。0はEOF。kernelは1回の`read`を
/// [`MAX_READ_LEN`] byteまでに限るため、それより長い`buf`でも1回に読むのは
/// その長さまでである。
pub fn read(fd: usize, buf: &mut [u8]) -> Result<usize> {
    check(sys::sys_read(
        fd,
        buf.as_mut_ptr(),
        buf.len().min(MAX_READ_LEN),
    ))
}

/// `bytes`を全部書くまで`write`を繰り返す。kernelは1回の`write`を
/// [`MAX_WRITE_LEN`] byteまでに限り、超える長さは`EINVAL`で拒むため、長い
/// `bytes`はその長さずつに分けて書く。consoleは1回で書き切るため、
/// [`MAX_WRITE_LEN`] byte以下の呼び出しは1 frameになる。空の`bytes`も
/// `write`を1回呼ぶ。
pub fn write_all(fd: usize, mut bytes: &[u8]) -> Result<()> {
    loop {
        let len = bytes.len().min(MAX_WRITE_LEN);
        let written = check(sys::sys_write(fd, bytes.as_ptr(), len))?;
        bytes = &bytes[written..];
        if bytes.is_empty() {
            return Ok(());
        }
        if written == 0 {
            return Err(Errno(EIO));
        }
    }
}

/// 読み手のいないpipeへの書き込みなら、何も出さずに[`BROKEN_PIPE_EXIT`]で終了する。
fn exit_if_broken_pipe(error: Errno) {
    if error == Errno(EPIPE) {
        crate::process::exit(BROKEN_PIPE_EXIT);
    }
}

/// stdoutへ`bytes`を全部書く。読み手のいないpipe（`EPIPE`）なら、panicせずに
/// [`BROKEN_PIPE_EXIT`]で静かに終了する。それ以外の失敗は`Err`で返す。
/// [`write_all`]と同じく、空の`bytes`も`write`を1回呼ぶ。
pub fn write_stdout(bytes: &[u8]) -> Result<()> {
    write_all(STDOUT, bytes).inspect_err(|&error| exit_if_broken_pipe(error))
}

struct LineBuffer {
    fd: usize,
    len: usize,
    bytes: [u8; PRINT_BUFFER_LEN],
    /// 失敗した`write`のerrno。`fmt::Error`は理由を運べないため、ここへ残す。
    failed: Option<Errno>,
}

impl LineBuffer {
    fn new(fd: usize) -> Self {
        Self {
            fd,
            len: 0,
            bytes: [0; PRINT_BUFFER_LEN],
            failed: None,
        }
    }

    fn flush(&mut self) -> fmt::Result {
        let pending = self.len;
        self.len = 0;
        write_all(self.fd, &self.bytes[..pending]).map_err(|error| {
            self.failed = Some(error);
            fmt::Error
        })
    }
}

impl Write for LineBuffer {
    fn write_str(&mut self, mut text: &str) -> fmt::Result {
        while !text.is_empty() {
            if self.len == PRINT_BUFFER_LEN {
                self.flush()?;
            }
            let take = text.len().min(PRINT_BUFFER_LEN - self.len);
            self.bytes[self.len..self.len + take].copy_from_slice(&text.as_bytes()[..take]);
            self.len += take;
            text = &text[take..];
        }
        Ok(())
    }
}

#[doc(hidden)]
pub fn _print(fd: usize, args: fmt::Arguments<'_>) {
    let mut buffer = LineBuffer::new(fd);
    if buffer
        .write_fmt(args)
        .and_then(|()| buffer.flush())
        .is_err()
    {
        if let Some(error) = buffer.failed {
            exit_if_broken_pipe(error);
        }
        panic!("print failed");
    }
}

/// panicの場所と内容をstderrへ1回だけ書く。`entry!`のpanic handlerが
/// 終了前に呼ぶ。書けなくても再panicせず、書く途中のpanicで再び呼ばれた
/// 場合は何もしないので、handlerはそのまま`FAILURE_EXIT`で終われる。
#[doc(hidden)]
pub fn _report_panic(info: &core::panic::PanicInfo<'_>) {
    use core::sync::atomic::{AtomicBool, Ordering};

    static REPORTED: AtomicBool = AtomicBool::new(false);
    if REPORTED.swap(true, Ordering::Relaxed) {
        return;
    }
    let mut buffer = LineBuffer::new(STDERR);
    let _ = writeln!(buffer, "{info}").and_then(|()| buffer.flush());
}

#[doc(hidden)]
pub const _STDOUT: usize = STDOUT;
#[doc(hidden)]
pub const _STDERR: usize = STDERR;

/// stdoutへ書式化して書く。読み手のいないpipeへは`BROKEN_PIPE_EXIT`（141）で
/// 静かに終了し、それ以外の失敗はpanic（終了code70）になる。
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::io::_print($crate::io::_STDOUT, ::core::format_args!($($arg)*))
    };
}

/// `print!`に改行を足す。改行も同じ`write`に入る。
#[macro_export]
macro_rules! println {
    () => {
        $crate::print!("\n")
    };
    ($($arg:tt)*) => {
        $crate::io::_print(
            $crate::io::_STDOUT,
            ::core::format_args!("{}\n", ::core::format_args!($($arg)*)),
        )
    };
}

/// stderrへ書式化して書く。
#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => {
        $crate::io::_print($crate::io::_STDERR, ::core::format_args!($($arg)*))
    };
}

/// `eprint!`に改行を足す。
#[macro_export]
macro_rules! eprintln {
    () => {
        $crate::eprint!("\n")
    };
    ($($arg:tt)*) => {
        $crate::io::_print(
            $crate::io::_STDERR,
            ::core::format_args!("{}\n", ::core::format_args!($($arg)*)),
        )
    };
}
