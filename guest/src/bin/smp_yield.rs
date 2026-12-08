//! multi-hartのkernel stack溢れ診断を検証するpartner guest。
//!
//! `yield`だけを繰り返す。`yield`のたびにkernelへ戻り、dispatch loopが
//! `__run_user`で入り直すため、このprocessを実行するhartは`__run_user`を
//! 通り続ける。同居するprocessの`exit`がもう一方のhartでkernel stackを
//! 使い切り、kernelがmachineを止めるまで走り、自分では終了しない。

#![no_std]
#![no_main]

use minios_guest::{Args, process::yield_now};

minios_guest::entry!(main);

fn main(_args: Args) -> i32 {
    loop {
        yield_now();
    }
}
