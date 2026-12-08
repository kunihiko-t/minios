//! 二つのhartでkernelを動かすための仕組み。
//!
//! - big kernel lock（BKL）：process table、file storage、network stack、
//!   stdinのstagingなど、kernelの共有状態を一つのticket lockで直列化する。
//!   user trap handlerは入口で取り、`Resume`でU-modeへ戻る直前に手放す。
//!   `ReturnToKernel`では持ったまま`__run_user`の呼び出し元へ戻り、
//!   呼び出し元が次の`__run_user`の前かidleの`wfi`の前に手放す。
//!   kernel内でlockを持たずに走るのは、`wfi`で眠る間だけである。
//! - secondary hartの起動：SBI HSMの`hart_start`で、boot側でないhartを
//!   専用stackとentry stubから起こす。

use core::sync::atomic::{AtomicUsize, Ordering};

use super::arch;

/// kernel全体を直列化するticket lock。待ち始めた順にhartへ渡るため、
/// 片方のhartが取り直し続けても、もう片方が飢えない。
///
/// `owner`は持っているhartのslot番号に1を足した値で、0は空きである。
/// 同じhartが二重に取ろうとして自分を待ち続ける誤りや、持っていない
/// hartの解放を、黙って止まる代わりに診断する。
struct BigKernelLock {
    next_ticket: AtomicUsize,
    now_serving: AtomicUsize,
    owner: AtomicUsize,
}

static BKL: BigKernelLock = BigKernelLock {
    next_ticket: AtomicUsize::new(0),
    now_serving: AtomicUsize::new(0),
    owner: AtomicUsize::new(0),
};

/// BKLを取る。他のhartが持っていれば、手放されるまでspinする。
pub(crate) fn lock() {
    let me = super::hart::current().slot() + 1;
    if BKL.owner.load(Ordering::Relaxed) == me {
        super::fatal_payload_error(format_args!(
            "MiniOS smp: hart slot {} took the kernel lock twice\r\n",
            me - 1
        ));
    }
    let ticket = BKL.next_ticket.fetch_add(1, Ordering::Relaxed);
    while BKL.now_serving.load(Ordering::Acquire) != ticket {
        core::hint::spin_loop();
    }
    BKL.owner.store(me, Ordering::Relaxed);
}

/// BKLを手放す。このhartが持っていなければkernelを停止する。
pub(crate) fn unlock() {
    let me = super::hart::current().slot() + 1;
    let owner = BKL.owner.load(Ordering::Relaxed);
    if owner != me {
        super::fatal_payload_error(format_args!(
            "MiniOS smp: hart slot {} released the kernel lock held by {owner}\r\n",
            me - 1
        ));
    }
    BKL.owner.store(0, Ordering::Relaxed);
    BKL.now_serving.fetch_add(1, Ordering::Release);
}

/// secondary hartの専用stack。HSM entryが`sp`をここへ切り替えるまで
/// Rustのコードは走らせられないため、bssの領域をそのまま使う。
/// boot stackと同じ64 KiBで、`u128`要素で16 byte整列を担保する。
const SECONDARY_STACK_LEN: usize = 64 * 1024;
static mut SECONDARY_STACK: [u128; SECONDARY_STACK_LEN / 16] = [0; SECONDARY_STACK_LEN / 16];

/// secondary hart側で走らせるRust関数へのentry。`start`が
/// `hart_start`の前に書き、asm entryが読んでtail jumpする。
static SECONDARY_MAIN: AtomicUsize = AtomicUsize::new(0);

/// SBI HSM `hart_start`が呼ぶentry。`a0`=hart id、`a1`=opaqueで、
/// opaqueにはboot側がstack topを渡す。`sp`を立ててから
/// `SECONDARY_MAIN`へ登録された関数へ`a0`を保ったままjumpする。
/// entryの最初に`stvec`をpark loopへ向け、stack未設定の区間の
/// faultを無限loopで留める。
#[unsafe(naked)]
unsafe extern "C" fn secondary_entry() -> ! {
    core::arch::naked_asm!(
        "lla t0, 1f",
        "csrw stvec, t0",
        "mv sp, a1",
        "lla t0, {main_slot}",
        "ld t0, 0(t0)",
        "jr t0",
        "1: wfi",
        "j 1b",
        main_slot = sym SECONDARY_MAIN
    )
}

/// `-smp 2`でboot側でない方のhart id。OpenSBIはどちらのhartでもkernelを
/// 起動し得るため、boot hartから決める。
pub(crate) fn secondary_of(boot_hart: usize) -> usize {
    if boot_hart == 0 { 1 } else { 0 }
}

/// QEMU `virt`でboot側でないhartを起動し、`a0`=hart idを保ったまま
/// `main`へ入らせる。戻り値は起動したhart id。`-smp 1`ではSBIが
/// 存在しないhartとしてerrorを返す。secondary hartは一つしか起こさない。
pub(crate) fn start(
    boot_hart: usize,
    main: extern "C" fn(usize) -> !,
) -> Result<usize, arch::riscv64::sbi::SbiError> {
    SECONDARY_MAIN.store(main as usize, Ordering::Release);
    let secondary = secondary_of(boot_hart);
    // Safety: SECONDARY_STACKは起動されるsecondary hartだけがstackとして
    // 使う静的領域である。参照は作らずraw pointerで渡す。
    let stack_top = (&raw mut SECONDARY_STACK)
        .cast::<u8>()
        .wrapping_add(SECONDARY_STACK_LEN) as usize;
    arch::riscv64::sbi::hart_start(secondary, secondary_entry as *const () as usize, stack_top)
        .map(|_| secondary)
}
