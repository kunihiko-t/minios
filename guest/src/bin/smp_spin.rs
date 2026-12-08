//! MiniOSのmulti-hart scheduler検証用guest。
//!
//! boot以降の経過時間が`SPIN_MS`進むまでsyscallを挟まない計算を続け、
//! "spin done\n"を出してexit(0)する。同じimageを二つ並べると、二つのhartが
//! 一つずつを同時に実行し、kernelは`__run_user`中のhartが2に達したことを
//! 観測する。経過時間は`clock`で読むため、1 hartなら倍の時間がかかる。

#![no_std]
#![no_main]

use minios_guest::{Args, print, process::clock_ms};

minios_guest::entry!(main);

/// 計算を続ける経過時間。secondary hartがschedulerへ参加するまでの
/// 遅れより十分長く、QEMU testの期限より十分短くする。
const SPIN_MS: u64 = 400;
/// `clock`を読む間隔。syscallはkernel lockを取るため、間を空けて
/// 二つのhartがlockを奪い合わずにU-modeで並ぶようにする。
const ROUNDS_PER_CHECK: u32 = 50_000;

fn main(_args: Args) -> i32 {
    let deadline = clock_ms() + SPIN_MS;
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
    print!("spin done\n");
    0
}
