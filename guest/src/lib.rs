//! MiniOS guest programが共有するuser library。
//!
//! programは`minios_guest::entry!(main)`で`_start`と`panic_handler`を生成し、
//! `main(args: Args) -> i32`の戻り値を終了codeにする。`io`、`fs`、`process`は
//! syscall 1回を1 methodへ包む薄い型で、`sys`は検証用の生のwrapperである。

#![cfg_attr(not(test), no_std)]

// test buildだけで読み込むbinのmoduleには`alloc::vec::Vec`を使うものがある。
#[cfg(test)]
extern crate alloc;

pub mod fs;
pub mod heap;
pub mod io;
pub mod net;
pub mod process;
pub mod sys;
pub mod time;

// user shell（`SH.ELF`）のsyscallを呼ばない部分。binが`mod syntax`として
// 使うfileを、host上の`cargo test -p minios-guest --lib`でも検査する
// （kernelのlibが`shell`をtest buildだけで読むのと同じ形）。
#[cfg(test)]
#[path = "bin/sh/syntax.rs"]
mod sh_syntax;

// `wc`（`WC.ELF`）の数え方。`sh_syntax`と同じく、binの`mod count`をhost上で検査する。
#[cfg(test)]
#[path = "bin/wc/count.rs"]
mod wc_count;

// `head`（`HEAD.ELF`）の行の切り出し方。binの`mod lines`をhost上で検査する。
#[cfg(test)]
#[path = "bin/head/lines.rs"]
mod head_lines;

// `head`と`tail`が共有する引数の読み方。両方のbinの`mod options`をhost上で検査する。
#[cfg(test)]
#[path = "bin/head/options.rs"]
mod head_options;

// `tail`（`TAIL.ELF`）の末尾の行の残し方。binの`mod lines`をhost上で検査する。
#[cfg(test)]
#[path = "bin/tail/lines.rs"]
mod tail_lines;

// `sort`（`SORT.ELF`）の引数の読み方と行の並べ方。binの`mod lines`をhost上で検査する。
#[cfg(test)]
#[path = "bin/sort/lines.rs"]
mod sort_lines;

// `uniq`（`UNIQ.ELF`）の引数の読み方と続く同じ行のまとめ方。binの`mod lines`をhost上で検査する。
#[cfg(test)]
#[path = "bin/uniq/lines.rs"]
mod uniq_lines;

// `grep`（`GREP.ELF`）の引数の読み方と行の組み立て方、選び方。binの`mod select`をhost上で検査する。
#[cfg(test)]
#[path = "bin/grep/select.rs"]
mod grep_select;

// `cp`（`CP.ELF`）の複製先と一時fileのpathの組み立て方。binの`mod paths`をhost上で検査する。
#[cfg(test)]
#[path = "bin/cp/paths.rs"]
mod cp_paths;

use core::{ffi::CStr, iter::FusedIterator};

/// panic時の終了code。全sample guestが失敗時に使う値と同じ。
pub const FAILURE_EXIT: i32 = 70;

/// 書き込み先のpipeから読み手がいなくなった（`EPIPE`）ときの終了code。
/// `print!`系macroと`io::write_stdout`は、panicせずにこの値で静かに終了する。
/// Unixのshellが`SIGPIPE`で終わったprocessへ付ける128+13と同じ値である。
pub const BROKEN_PIPE_EXIT: i32 = 141;

/// syscallが返した負のerrno（`minios_abi::syscall::E*`の値）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Errno(pub isize);

/// このlibraryのsyscall結果。
pub type Result<T> = core::result::Result<T, Errno>;

/// 非負の戻り値を`Ok`、負の戻り値を`Err(Errno)`へ分ける。
fn check(returned: isize) -> Result<usize> {
    if returned < 0 {
        Err(Errno(returned))
    } else {
        Ok(returned as usize)
    }
}

/// kernelが初期stackへ積んだ`argv`を、NUL終端を除いたbyte列として順に返す。
pub struct Args {
    argv: *const *const u8,
    remaining: usize,
}

impl Args {
    /// `entry!`が`_start`の`a0/a1`から作る。
    ///
    /// # Safety
    ///
    /// `argv`は`argc`個の有効なNUL終端文字列へのpointer列で、process終了まで
    /// 書き換えられないこと。kernelの初期stack ABIがこれを保証する。
    #[doc(hidden)]
    pub unsafe fn from_raw(argc: usize, argv: *const *const u8) -> Self {
        Self {
            argv,
            remaining: argc,
        }
    }
}

impl Iterator for Args {
    type Item = &'static [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        // Safety: `from_raw`の契約により、残りの各pointerはprocess終了まで
        // 有効なNUL終端文字列を指す。
        let text = unsafe { CStr::from_ptr((*self.argv).cast()) };
        self.argv = self.argv.wrapping_add(1);
        self.remaining -= 1;
        Some(text.to_bytes())
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for Args {}
impl FusedIterator for Args {}

/// `_start`と`panic_handler`を生成し、`$main`を入口にする。
///
/// `$main`は`fn(Args) -> i32`で、戻り値が`exit`の終了codeになる。panicは
/// 場所と内容をstderrへ書いてから`FAILURE_EXIT`（70）で終了する。
/// 初期`sp`はkernelが16 byte整列済みで、
/// `a0=argc`と`a1=argv`は第一・第二引数としてそのまま内部の入口関数へ流れる。
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        extern "C" fn __minios_guest_main(argc: usize, argv: *const *const u8) -> ! {
            let main: fn($crate::Args) -> i32 = $main;
            // Safety: `_start`から呼ばれ、`a0/a1`はkernelが初期stack ABIで
            // 渡した`argc`と`argv`そのものである。
            let args = unsafe { $crate::Args::from_raw(argc, argv) };
            $crate::process::exit(main(args))
        }

        /// 唯一の入口。`a0/a1`をそのまま`__minios_guest_main`へ渡す。
        #[unsafe(no_mangle)]
        #[unsafe(link_section = ".text.entry")]
        #[unsafe(naked)]
        unsafe extern "C" fn _start() -> ! {
            ::core::arch::naked_asm!(
                "call {entry}",
                "j .",
                entry = sym __minios_guest_main,
            )
        }

        #[panic_handler]
        fn __minios_guest_panic(info: &::core::panic::PanicInfo<'_>) -> ! {
            $crate::io::_report_panic(info);
            $crate::process::exit($crate::FAILURE_EXIT)
        }
    };
}
