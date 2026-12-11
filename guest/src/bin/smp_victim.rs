//! `smp-kill`検査のvictim guest。
//!
//! 引数のmillisecondだけ`sleep`してから、syscallを一切挟まずに計算を続ける。
//! killerはこの計算の最中にkillする。victimを実行中のhartへkernelがIPIを
//! 送らなければ、victimは次のtickまでkernelへ戻らない。計算は
//! `SPIN_CHUNKS`回で打ち切り、killされずに終わったら"victim survived"を
//! 出して1で終了する。

#![no_std]
#![no_main]

use minios_guest::{Args, print, process::sleep_ms};

minios_guest::entry!(main);

/// 一回の計算の塊の回数。
const ROUNDS_PER_CHUNK: u32 = 50_000;
/// 計算の塊の数。速いhostでも、killerがkillするまで（計算を始めてから約50 ms）
/// より十分長く続く数にする。killが届かない不具合では、victimが
/// "victim survived"で終わるか、QEMU testの期限が切れる。
const SPIN_CHUNKS: u32 = 1 << 14;

/// 引数の10進数をmillisecondとして読む。
fn parse_millis(arg: &[u8]) -> Option<usize> {
    if arg.is_empty() {
        return None;
    }
    arg.iter().try_fold(0usize, |value, &byte| {
        if !byte.is_ascii_digit() {
            return None;
        }
        value.checked_mul(10)?.checked_add(usize::from(byte - b'0'))
    })
}

fn main(mut args: Args) -> i32 {
    let Some(millis) = args.nth(1).and_then(parse_millis) else {
        print!("usage: smp-victim <millis>\n");
        return 2;
    };
    sleep_ms(millis);
    let mut state = 1u64;
    for _ in 0..SPIN_CHUNKS {
        for _ in 0..ROUNDS_PER_CHUNK {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
        }
        core::hint::black_box(&mut state);
    }
    print!("victim survived\n");
    1
}
