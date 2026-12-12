//! MiniOSのmulti-hart scheduler検証用guest。
//!
//! boot以降の経過時間が`SPIN_MS`進むまでsyscallを挟まない計算を続け、
//! "spin done\n"を出してexit(0)する。同じimageをhartの数だけ並べると、
//! 各hartが一つずつを同時に実行し、kernelは`__run_user`中のhartの数が
//! hartの数に達したことを観測する。終わりは`clock`で読む経過時間で決めるため、
//! 1 hartで交互に実行しても、かかる時間はほとんど変わらない。

#![no_std]
#![no_main]

use minios_guest::{Args, print, process::clock_ms};

minios_guest::entry!(main);

/// 計算を続ける経過時間。secondary hartがschedulerへ参加するまでの
/// 遅れより十分長く、QEMU testの期限より十分短くする。
const SPIN_MS: u64 = 400;
/// `clock`を読む間隔。syscallはkernel lockを取るため、間を空けて
/// hartどうしがlockを奪い合わずにU-modeで並ぶようにする。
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
