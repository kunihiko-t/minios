//! 複数のhart（最大`hart::MAX_HARTS`個）でkernelを動かすための仕組み。
//!
//! - big kernel lock（BKL）：process table、file storage、network stack、
//!   stdinのstagingなど、kernelの共有状態を一つのticket lockで直列化する。
//!   user trap handlerは入口で取り、`Resume`でU-modeへ戻る直前に手放す。
//!   `ReturnToKernel`では持ったまま`__run_user`の呼び出し元へ戻り、
//!   呼び出し元が次の`__run_user`の前かidleの`wfi`の前に手放す。
//!   kernel内でlockを持たずに走るのは、`wfi`で眠る間だけである。
//! - secondary hartの起動：SBI HSMの`hart_start`で、boot側でないhartを
//!   一つずつ専用stackとentry stubから起こす。
//! - idleのhartの起床：選べるprocessがないhartは印を立てて`wfi`で眠る。
//!   別のhartが仕事を見つけたら、眠っているhartの一つをSBI IPIの
//!   supervisor software割り込みで起こし、次のtickを待たせない。
//! - 実行中のprocessのkill：別のhartが実行中のprocessをkillしたら、同じIPIで
//!   そのprocessを実行中のhartをU-modeからkernelへ戻らせ、次のtickを待たずに
//!   止める。

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use minios_kernel::process::Process;

use super::arch;
use super::hart::{HartLocal, MAX_HARTS};

/// kernel全体を直列化するticket lock。待ち始めた順にhartへ渡るため、
/// あるhartが取り直し続けても、待っている他のhartが飢えない。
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

/// `sip`/`sie`のsupervisor software割り込みのbit（SSIP/SSIE）。
pub(crate) const SOFTWARE_INTERRUPT: usize = 1 << 1;

/// `sip`のsupervisor timer割り込みのbit（STIP）。
const TIMER_INTERRUPT: usize = 1 << 5;

/// hartごとの「idleの`wfi`で眠っている」印。BKLを手放して眠る直前に立て、
/// 取り直したら下ろす。読み書きはBKLを持つ間だけなので、順序はBKLが保つ。
/// 起こしていないhartのslotの印は立たないため、IPIの送り先に選ばれない。
static IDLE: [AtomicBool; MAX_HARTS] = [const { AtomicBool::new(false) }; MAX_HARTS];

/// idleのhartが、次のtickより先にIPIで起きた回数。`smp-wake`検査が観測する。
static IPI_WAKES: AtomicUsize = AtomicUsize::new(0);

/// BKLを持ったまま呼ぶ。このhartがidleの`wfi`で眠ることを、他のhartへ示す。
pub(crate) fn enter_idle() {
    IDLE[super::hart::current().slot()].store(true, Ordering::Relaxed);
}

/// idleの`wfi`から覚め、BKLを取り直してから呼ぶ。印を下ろし、届いていた
/// IPIのpendingを下ろす。
///
/// IPIが届いていて、tickがまだpendingでなければ、`wfi`を起こしたのはIPIで
/// ある。その回数を数える。IPIとtickが両方pendingなら、どちらで起きたかを
/// 見分けられないため数えない。
pub(crate) fn leave_idle() {
    IDLE[super::hart::current().slot()].store(false, Ordering::Relaxed);
    let pending = arch::riscv64::csr::read_sip();
    if pending & SOFTWARE_INTERRUPT != 0 {
        if pending & TIMER_INTERRUPT == 0 {
            IPI_WAKES.fetch_add(1, Ordering::Relaxed);
        }
        clear_ipi();
    }
}

/// 届いたIPIのpending（`sip.SSIP`）を下ろす。idleの外、U-modeの実行中に
/// 届いたIPIは、trap handlerがこれを呼んで同じprocessへ戻る。
pub(crate) fn clear_ipi() {
    // Safety: S-modeで、このhartの`sip.SSIP`だけを下ろす。
    unsafe { core::arch::asm!("csrci sip, 2", options(nomem, nostack)) };
}

/// BKLを持って呼ぶ。自分以外にidleで眠っているhartがあり、`has_work`が
/// `true`を返せば、そのうちslotの若い一つをIPIで起こす。同じ眠りへ二度
/// 送らないよう、送ったら印を下ろす。眠っているhartがなければ`has_work`は
/// 呼ばない。
///
/// 起きたhartは、dispatch loopの先頭からtableを見直す。processを選んだ後も
/// 仕事が残っていれば、`dispatch`がまたここを呼んで次のidleのhartを起こす。
/// 仕事が一度に増えても、起こすhartは一回に一つで足り、仕事より多くの
/// hartを起こして空振りさせない。
pub(crate) fn wake_idle_hart(has_work: impl FnOnce() -> bool) {
    let this = super::hart::current().slot();
    let Some(sleeper) = super::hart::all()
        .iter()
        .find(|local| local.slot() != this && IDLE[local.slot()].load(Ordering::Relaxed))
    else {
        return;
    };
    if !has_work() {
        return;
    }
    IDLE[sleeper.slot()].store(false, Ordering::Relaxed);
    // SBIがIPIを拒んでも、眠っているhartは遅くとも次のtickで起きて
    // tableを見直すため、payloadは止めない。
    send_ipi(sleeper);
}

/// `local`のhartへsupervisor software割り込みを送る。hart maskの基点を
/// 送り先のhart idに置き、mask 1でそのhartだけを指す。
fn send_ipi(local: &HartLocal) {
    let _ = arch::riscv64::sbi::send_ipi(1, local.hart_id());
}

/// idleのhartが、次のtickより先にIPIで起きた回数。
#[cfg(feature = "qemu-test-smp-wake")]
pub(crate) fn ipi_wakes() -> usize {
    IPI_WAKES.load(Ordering::Relaxed)
}

/// BKLを持って呼ぶ。killした`process`を別のhartが実行中なら、そのhartへ
/// IPIを送る。U-modeで計算を続けていたhartはすぐにtrapし、trap handlerが
/// killを見つけてdispatch loopへ戻る。送らなければ、syscallを呼ばずに計算を
/// 続けるprocessは、次のtick（10 ms）まで走り続ける。kernelの中にいたhartでは
/// IPIがpendingのまま残り、次にU-modeへ入った直後に届いて同じ確認を通る。
///
/// 送り先は、`HartLocal`の実行中processが`process`と同じaddressのhartである。
/// processはspawnから回収まで同じ`Box`の中にあり、実行中は回収されないため、
/// addressでhartを特定できる。どのhartも実行していなければ何もしない。
pub(crate) fn kick_hart_running(process: *const Process) {
    let this = super::hart::current().slot();
    let Some(runner) = super::hart::all().iter().find(|local| {
        local.slot() != this && core::ptr::eq(local.current_process().cast_const(), process)
    }) else {
        return;
    };
    // SBIがIPIを拒んでも、対象のhartは遅くとも次のtickでkillを見つける。
    send_ipi(runner);
}

/// killされたprocessのtrapが、次のtickより先に届いたIPIによるものだった回数。
/// `smp-kill`検査が観測する。
#[cfg(feature = "qemu-test-smp-kill")]
static KILL_KICKS: AtomicUsize = AtomicUsize::new(0);

/// killされたprocessのsoftware割り込みのtrapで、pendingを下ろす前に呼ぶ。
/// tickもpendingなら、どちらでkernelへ戻ったかを見分けられないため数えない。
#[cfg(feature = "qemu-test-smp-kill")]
pub(crate) fn note_kill_kick() {
    if arch::riscv64::csr::read_sip() & TIMER_INTERRUPT == 0 {
        KILL_KICKS.fetch_add(1, Ordering::Relaxed);
    }
}

/// killされたprocessが、次のtickより先にIPIでkernelへ戻った回数。
#[cfg(feature = "qemu-test-smp-kill")]
pub(crate) fn kill_kicks() -> usize {
    KILL_KICKS.load(Ordering::Relaxed)
}

/// secondary hartの専用stack。slot `n`のhartが`[n - 1]`を使う。HSM entryが
/// `sp`をここへ切り替えるまでRustのコードは走らせられないため、bssの領域を
/// そのまま使う。boot stackと同じ64 KiBで、`u128`要素で16 byte整列を担保する。
const SECONDARY_STACK_LEN: usize = 64 * 1024;
static mut SECONDARY_STACKS: [[u128; SECONDARY_STACK_LEN / 16]; MAX_HARTS - 1] =
    [[0; SECONDARY_STACK_LEN / 16]; MAX_HARTS - 1];

/// secondary hart側で走らせるRust関数へのentry。`start`と`start_all`が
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
#[cfg(any(
    feature = "qemu-test-smp-boot",
    feature = "qemu-test-smp-timer",
    feature = "qemu-test-smp-ipi",
    feature = "qemu-test-smp-irq",
    feature = "qemu-test-smp-heap"
))]
pub(crate) fn secondary_of(boot_hart: usize) -> usize {
    if boot_hart == 0 { 1 } else { 0 }
}

/// QEMU `virt`でboot側でないhartを一つ起動し、`a0`=hart idを保ったまま
/// `main`へ入らせる。戻り値は起動したhart id。`-smp 1`ではSBIが
/// 存在しないhartとしてerrorを返す。secondary hartを一つだけ使うprobeが呼ぶ。
#[cfg(any(
    feature = "qemu-test-smp-boot",
    feature = "qemu-test-smp-timer",
    feature = "qemu-test-smp-ipi",
    feature = "qemu-test-smp-irq",
    feature = "qemu-test-smp-heap"
))]
pub(crate) fn start(
    boot_hart: usize,
    main: extern "C" fn(usize) -> !,
) -> Result<usize, arch::riscv64::sbi::SbiError> {
    SECONDARY_MAIN.store(main as usize, Ordering::Release);
    let secondary = secondary_of(boot_hart);
    start_slot(1, secondary).map(|()| secondary)
}

/// boot側でないhartを、hart idの小さい順に`MAX_HARTS - 1`個まで起動し、
/// それぞれ`a0`=hart idを保ったまま`main`へ入らせる。戻り値は起動した
/// secondary hartの数。
///
/// QEMU `virt`のhart idは0から`-smp`の数まで続くため、boot hartを飛ばして
/// 0から順に試し、SBIが拒んだ最初のhart id（存在しないhart）で止める。
/// `-smp 1`では一つも起動せず0を返す。
pub(crate) fn start_all(boot_hart: usize, main: extern "C" fn(usize) -> !) -> usize {
    SECONDARY_MAIN.store(main as usize, Ordering::Release);
    let mut started = 0;
    let candidates = (0..).filter(|&hart_id| hart_id != boot_hart);
    for (slot, hart_id) in (1..MAX_HARTS).zip(candidates) {
        if start_slot(slot, hart_id).is_err() {
            break;
        }
        started += 1;
    }
    started
}

/// `slot`を`hart_id`へ割り当て、そのslotの専用stackでhartを起動する。
/// 起動できなければ割り当てを取り消す。
fn start_slot(slot: usize, hart_id: usize) -> Result<(), arch::riscv64::sbi::SbiError> {
    super::hart::reserve_secondary(slot, hart_id);
    // Safety: `SECONDARY_STACKS[slot - 1]`は`slot`のsecondary hartだけが
    // stackとして使う静的領域である。参照は作らずraw pointerで渡す。
    let stack_top = unsafe { (&raw mut SECONDARY_STACKS[slot - 1]) }
        .cast::<u8>()
        .wrapping_add(SECONDARY_STACK_LEN) as usize;
    arch::riscv64::sbi::hart_start(hart_id, secondary_entry as *const () as usize, stack_top)
        .map(|_| ())
        .inspect_err(|_| super::hart::release_secondary(slot))
}
