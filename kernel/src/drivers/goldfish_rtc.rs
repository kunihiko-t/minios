//! QEMU `virt`のGoldfish RTC（`google,goldfish-rtc`）。
//!
//! RTCは64 bitのUnix時刻をnanosecondで持つ。`TIME_LOW`を読むと値が確定し、
//! 上位32 bitが`TIME_HIGH`へlatchされるため、必ず`TIME_LOW`から読む。
//! kernelは起動時のbare mode（VA==PA）で1回だけ読み、以後は`time` CSRで
//! 時刻を進めるので、このregisterをpage tableへmapしない。`smp-irq`検査だけは、
//! bare modeで動くsecondary hartからalarmを発火させてPLIC sourceとして使う。

/// 下位32 bit。読むと上位32 bitが`TIME_HIGH`へlatchされる。
const TIME_LOW: usize = 0x00;
/// `TIME_LOW`を読んだ時点の上位32 bit。
const TIME_HIGH: usize = 0x04;
/// alarm時刻の下位32 bit。書いた時点でalarmが設定され、過去の時刻なら
/// その場で発火する。上位32 bitは先に`ALARM_HIGH`へ書いておく。
#[cfg(feature = "qemu-test-smp-irq")]
const ALARM_LOW: usize = 0x08;
#[cfg(feature = "qemu-test-smp-irq")]
const ALARM_HIGH: usize = 0x0c;
/// 1で発火したalarmを割り込みlineへ出す。
#[cfg(feature = "qemu-test-smp-irq")]
const IRQ_ENABLED: usize = 0x10;
/// 書くと発火済みalarmの割り込みを下げる。
#[cfg(feature = "qemu-test-smp-irq")]
const CLEAR_INTERRUPT: usize = 0x1c;

/// RTCが示すUnix時刻をnanosecondで返す。
///
/// # Safety
///
/// `base`はFDTが報告したGoldfish RTCのMMIO baseで、呼び出し時点で
/// そのaddressへアクセスできなければならない（paging有効化前のbare mode）。
pub unsafe fn read_unix_nanos(base: usize) -> u64 {
    // Safety: 呼び出し側が`base`のMMIO registerへのアクセスを保証する。
    // `TIME_LOW`を先に読むことで`TIME_HIGH`が同じ瞬間の上位bitになる。
    let low = unsafe { core::ptr::read_volatile((base + TIME_LOW) as *const u32) };
    // Safety: 同上。
    let high = unsafe { core::ptr::read_volatile((base + TIME_HIGH) as *const u32) };
    (u64::from(high) << 32) | u64::from(low)
}

/// alarmを過去の時刻（0）に設定し、RTCの割り込みlineを直ちに上げる。
/// `smp-irq`検査が、hostからの入力を待たずに必ず発火するPLIC sourceとして使う。
///
/// # Safety
///
/// `read_unix_nanos`と同じく、`base`のMMIO registerへその時点でアクセス
/// できなければならない。
#[cfg(feature = "qemu-test-smp-irq")]
pub unsafe fn raise_alarm_now(base: usize) {
    // Safety: 呼び出し側が`base`のMMIO registerへのアクセスを保証する。
    unsafe {
        core::ptr::write_volatile((base + ALARM_HIGH) as *mut u32, 0);
        core::ptr::write_volatile((base + ALARM_LOW) as *mut u32, 0);
        core::ptr::write_volatile((base + IRQ_ENABLED) as *mut u32, 1);
    }
}

/// 発火済みalarmの割り込みを下げ、以後のalarmを割り込みlineへ出さない。
/// levelのPLIC sourceなので、claimの後、completeより前に呼ぶ。
///
/// # Safety
///
/// `raise_alarm_now`と同じ。
#[cfg(feature = "qemu-test-smp-irq")]
pub unsafe fn clear_alarm_interrupt(base: usize) {
    // Safety: 呼び出し側が`base`のMMIO registerへのアクセスを保証する。
    unsafe {
        core::ptr::write_volatile((base + CLEAR_INTERRUPT) as *mut u32, 1);
        core::ptr::write_volatile((base + IRQ_ENABLED) as *mut u32, 0);
    }
}
