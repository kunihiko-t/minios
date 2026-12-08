//! multi-hartのIPI起床を検証するkiller guest。
//!
//! 三つのvictim（pid 1から3）がstdin待ちへ入ったことを`procinfo`で確かめて
//! から、一つずつkillする。その間は経過時間を読む`clock`以外のsyscallを
//! 挟まずに計算を続ける。killの時点でもう一方のhartには選べるprocessが
//! 無く、idleの`wfi`で眠っている。killで回収待ちの`killed`が生まれると、
//! kernelはそのhartをIPIで起こして回収させる。killerはこのhartを手放さない
//! ため、回収は眠っていた側の仕事になる。
//!
//! 起床がIPIによるものかはkernelが`sip`で見分けるが、IPIで起きた直後に
//! tickが重なると見分けられない。そのためkillを三回に分け、どれか一回は
//! 見分けられるようにする。

#![no_std]
#![no_main]

use minios_abi::syscall::PROC_STATE_STDIN;
use minios_guest::{
    Args, print,
    process::{Pid, clock_ms, kill, processes, yield_now},
};

minios_guest::entry!(main);

/// 一つずつkillするstdin待ちのprocess。
const VICTIMS: [Pid; 3] = [1, 2, 3];
/// victimが全員stdin待ちへ入るまで順番を譲り続ける時間の上限。victimは
/// "r1"を書いてすぐ待ちへ入るため、届くのは待ちへ入れない不具合だけである。
const WAIT_FOR_VICTIMS_MS: u64 = 2_000;
/// 各killの前に計算を続ける時間。secondary hartの起動が遅れても、また
/// 前のvictimの回収が済んだ直後でも、もう一方のhartが選べるprocessを失って
/// idleへ入るのを待つ。
const SETTLE_MS: u64 = 30;
/// 最後のkillの後に計算を続ける時間。眠っていたhartが起きて回収するまで
/// より十分長くし、回収がkillerの終了より前に済むようにする。
const SPIN_AFTER_KILL_MS: u64 = 100;
/// `clock`を読む間隔。
const ROUNDS_PER_CHECK: u32 = 50_000;

/// stdin待ちのvictimの数。
fn victims_on_stdin() -> usize {
    processes()
        .filter(|info| {
            info.is_ok_and(|info| {
                VICTIMS.contains(&(info.pid as Pid)) && info.state == PROC_STATE_STDIN
            })
        })
        .count()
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
    let give_up = clock_ms() + WAIT_FOR_VICTIMS_MS;
    while victims_on_stdin() < VICTIMS.len() {
        assert!(clock_ms() < give_up, "victims never blocked on stdin");
        yield_now();
    }
    for victim in VICTIMS {
        spin_for(SETTLE_MS);
        assert_eq!(kill(victim), Ok(()));
    }
    spin_for(SPIN_AFTER_KILL_MS);
    print!("killer done\n");
    0
}
