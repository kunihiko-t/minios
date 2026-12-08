use core::arch::asm;

// ターゲットに依存しないSBI戻り値の型を、この`ecall`境界からも公開する。
pub use minios_kernel::sbi::{SbiError, SbiRet};

// SBI仕様がTIME拡張に割り当てた拡張IDと、`set_timer`の関数IDである。
const SBI_EXT_TIME: usize = 0x5449_4d45;
const SBI_TIME_SET_TIMER: usize = 0;
// SBI仕様がSRST拡張に割り当てた拡張IDであり、OpenSBIの実装と一致させる。
const SBI_EXT_SYSTEM_RESET: usize = 0x5352_5354;
const SBI_SYSTEM_RESET: usize = 0;
// SBI仕様がHSM拡張に割り当てた拡張ID ("HSM") と`hart_start`の関数IDである。
#[cfg(any(
    feature = "qemu-test-smp-boot",
    feature = "qemu-test-smp-timer",
    feature = "qemu-test-smp-ipi",
    feature = "qemu-test-smp-irq",
    feature = "qemu-test-smp-heap"
))]
const SBI_EXT_HSM: usize = 0x0048_534d;
#[cfg(any(
    feature = "qemu-test-smp-boot",
    feature = "qemu-test-smp-timer",
    feature = "qemu-test-smp-ipi",
    feature = "qemu-test-smp-irq",
    feature = "qemu-test-smp-heap"
))]
const SBI_HSM_HART_START: usize = 0;
// SBI仕様がIPI拡張に割り当てた拡張ID ("sPI") と`send_ipi`の関数IDである。
#[cfg(feature = "qemu-test-smp-ipi")]
const SBI_EXT_IPI: usize = 0x0073_5049;
#[cfg(feature = "qemu-test-smp-ipi")]
const SBI_IPI_SEND_IPI: usize = 0;

#[repr(usize)]
#[derive(Debug, Clone, Copy)]
pub enum ResetType {
    Shutdown = 0,
}

#[repr(usize)]
#[derive(Debug, Clone, Copy)]
pub enum ResetReason {
    NoReason = 0,
    // SBI SRST仕様ではシステム障害の理由IDが1であり、パニックと予期しないトラップを正常終了から区別できる。
    SystemFailure = 1,
}

pub fn set_timer(deadline: u64) -> Result<usize, SbiError> {
    // RV64の`a0`は64ビット幅なので、絶対時刻を分割せずSBI TIMEへ渡せる。
    sbi_call(deadline as usize, 0, 0, SBI_TIME_SET_TIMER, SBI_EXT_TIME).into_result()
}

/// `hart_id`のhartを`start_addr`のS-mode entryで起動する。`opaque`は
/// 起動されたhartの`a1`へ届く。SBI HSMの`hart_start` (FID 0) である。
#[cfg(any(
    feature = "qemu-test-smp-boot",
    feature = "qemu-test-smp-timer",
    feature = "qemu-test-smp-ipi",
    feature = "qemu-test-smp-irq",
    feature = "qemu-test-smp-heap"
))]
pub fn hart_start(hart_id: usize, start_addr: usize, opaque: usize) -> Result<usize, SbiError> {
    sbi_call(hart_id, start_addr, opaque, SBI_HSM_HART_START, SBI_EXT_HSM).into_result()
}

/// `hart_mask_base`をbit 0の起点として`hart_mask`で選んだhart群へ
/// supervisor software interruptを送る。SBI IPIの`send_ipi` (FID 0) で、
/// 対象hartでは`sip.SSIP`がpendingになる。
#[cfg(feature = "qemu-test-smp-ipi")]
pub fn send_ipi(hart_mask: usize, hart_mask_base: usize) -> Result<usize, SbiError> {
    sbi_call(hart_mask, hart_mask_base, 0, SBI_IPI_SEND_IPI, SBI_EXT_IPI).into_result()
}

pub fn system_reset(reset_type: ResetType, reason: ResetReason) -> ! {
    let result = sbi_call(
        reset_type as usize,
        reason as usize,
        0,
        SBI_SYSTEM_RESET,
        SBI_EXT_SYSTEM_RESET,
    );
    if let Err(error) = result.into_result() {
        crate::console::emergency_sbi_error(error.0);
    }
    wait_with_interrupts_disabled()
}

fn sbi_call(
    argument0: usize,
    argument1: usize,
    argument2: usize,
    function: usize,
    extension: usize,
) -> SbiRet {
    let error: isize;
    let value: usize;
    // Safety: SBI v0.2以降は`a0..a2/a6/a7`の入出力ABIを定め、`ecall`後の`a0/a1`をエラーと値として返す。
    // この命令列はスタックを読み書きしないため、`nostack`を指定できる。
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") argument0 => error,
            inlateout("a1") argument1 => value,
            in("a2") argument2,
            in("a6") function,
            in("a7") extension,
            options(nostack),
        );
    }
    SbiRet { error, value }
}

pub fn wait_for_interrupt() -> ! {
    loop {
        // Safety: RISC-Vの`wfi`は現在の特権モードで待機するだけで、メモリーを参照しない。
        unsafe { asm!("wfi", options(nomem, nostack)) };
    }
}

fn wait_with_interrupts_disabled() -> ! {
    // Safety: S-modeの`sstatus.SIE`（ビット1）を消し、初期化されていない割り込み処理へ入ることを防ぐ。
    // SBIリセットが戻った異常経路だけから呼び出す。
    unsafe { asm!("csrci sstatus, 2", options(nomem, nostack)) };
    wait_for_interrupt()
}
