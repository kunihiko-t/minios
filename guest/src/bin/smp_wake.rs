//! multi-hartのIPI起床を検証するkiller guest。
//!
//! victim（pid 1）がstdin待ちへ入ったことを`procinfo`で確かめてからkillし、
//! 経過時間を読む`clock`以外のsyscallを挟まずに計算を続ける。killの時点で
//! もう一方のhartには選べるprocessが無く、idleの`wfi`で眠っている。kill
//! で回収待ちの`killed`が生まれると、kernelはそのhartをIPIで起こして
//! 回収させる。killerはこのhartを手放さないため、回収は眠っていた側の
//! 仕事になる。

#![no_std]
#![no_main]

use minios_abi::syscall::PROC_STATE_STDIN;
use minios_guest::{
    Args, print,
    process::{Pid, clock_ms, kill, processes, yield_now},
};

minios_guest::entry!(main);

/// killするstdin待ちのprocess。
const VICTIM: Pid = 1;
/// victimがstdin待ちへ入るまで順番を譲り続ける時間の上限。victimは
/// "r1"を書いてすぐ待ちへ入るため、届くのは待ちへ入れない不具合だけである。
const WAIT_FOR_VICTIM_MS: u64 = 2_000;
/// killの前に計算を続ける時間。secondary hartの起動が遅れても、もう一方の
/// hartが選べるprocessを失ってidleへ入るのを待つ。
const SETTLE_MS: u64 = 30;
/// kill後に計算を続ける時間。眠っていたhartが起きて回収するまでより
/// 十分長くし、回収がkillerの終了より前に済むようにする。
const SPIN_AFTER_KILL_MS: u64 = 100;
/// `clock`を読む間隔。
const ROUNDS_PER_CHECK: u32 = 50_000;

fn victim_waits_on_stdin() -> bool {
    processes().any(|info| {
        info.is_ok_and(|info| info.pid as Pid == VICTIM && info.state == PROC_STATE_STDIN)
    })
}

/// `clock`以外のsyscallを挟まずに、`millis`の間このhartで計算を続ける。
fn spin_for(millis: u64) {
    let deadline = clock_ms() + millis;
    let mut state = 1u64;
    loop {
        for _ in 0..ROUNDS_PER_CHECK {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
        }
        core::hint::black_box(state);
        if clock_ms() >= deadline {
            break;
        }
    }
}

fn main(_args: Args) -> i32 {
    let give_up = clock_ms() + WAIT_FOR_VICTIM_MS;
    while !victim_waits_on_stdin() {
        assert!(clock_ms() < give_up, "victim never blocked on stdin");
        yield_now();
    }
    spin_for(SETTLE_MS);
    assert_eq!(kill(VICTIM), Ok(()));
    spin_for(SPIN_AFTER_KILL_MS);
    print!("killer done\n");
    0
}
