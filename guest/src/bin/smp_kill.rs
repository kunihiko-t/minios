//! 別のhartで実行中のprocessへの`kill`を検証するkiller guest。
//!
//! 三つのvictim（pid 1から3）は、それぞれ`START_MS`の時間だけ`sleep`して
//! から、syscallを挟まずに計算を続ける。killerは各victimが計算を始めてから
//! 約50 ms後に一つずつkillする。その間、killer自身は経過時間を読む`clock`
//! 以外のsyscallを挟まずに計算を続けて自分のhartを手放さないため、計算中の
//! victimは必ずもう一方のhartで実行されている。kernelは、killした対象を
//! 実行中のhartへIPIを送り、そのhartは次のtickを待たずにkernelへ戻る。
//!
//! 戻った理由がIPIかはkernelが`sip`で見分けるが、IPIの直後にtickが重なると
//! 見分けられない。そのためkillを三回に分け、どれか一回は見分けられるように
//! する。

#![no_std]
#![no_main]

use minios_guest::{
    Args, print,
    process::{Pid, clock_ms, kill},
};

minios_guest::entry!(main);

/// victimのpidと、victimが計算を始める時刻（victimの引数）。xtaskは同じ値を
/// victimの引数としてbundleへ書く。
const VICTIMS: [(Pid, u64); 3] = [(1, 100), (2, 250), (3, 400)];
/// victimが計算を始めてからkillするまでの時間。victimの`sleep`はtick単位で
/// 遅れるため、その分より長くする。
const KILL_AFTER_START_MS: u64 = 50;
/// 最後のkillの後に計算を続ける時間。回収がkillerの終了より前に済むようにする。
const SPIN_AFTER_KILL_MS: u64 = 100;
/// `clock`を読む間隔。
const ROUNDS_PER_CHECK: u32 = 50_000;

/// `clock`以外のsyscallを挟まずに、時刻が`deadline`になるまでこのhartで
/// 計算を続ける。
fn spin_until(deadline: u64) {
    let mut state = 1u64;
    while clock_ms() < deadline {
        for _ in 0..ROUNDS_PER_CHECK {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
        }
        core::hint::black_box(&mut state);
    }
}

fn main(_args: Args) -> i32 {
    let start = clock_ms();
    for (victim, start_ms) in VICTIMS {
        spin_until(start + start_ms + KILL_AFTER_START_MS);
        assert_eq!(kill(victim), Ok(()));
    }
    spin_until(clock_ms() + SPIN_AFTER_KILL_MS);
    print!("killer done\n");
    0
}
