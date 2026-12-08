//! hartごとのkernel状態。
//!
//! user processを実行するhartは、自分の`HartLocal`を`tp`（thread pointer）
//! で指す。`tp`はRISC-VのABIがcompilerに割り当てさせないregisterであり、
//! kernelはhartの入口で一度だけ設定する。U-mode実行中の`tp`はguestの値に
//! なるため、user trap入口（`arch/riscv64/user.S`）は`__run_user`が
//! kernel stackの固定headerへ保存したkernelの`tp`を読み戻してから
//! handlerを呼ぶ。
//!
//! ここに置くのは、dispatch loopが`__run_user`の直前に書いてそのhartの
//! trap handlerが読む値と、handlerが書いてdispatch loopが読む値である。
//! 二つのhartが同時にuser processを実行しても、互いの値を上書きしない。
//! slot 0はboot hart、slot 1は`smp::start`で起こすsecondary hartである。

use core::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

use minios_kernel::process::Process;

use super::{USER_RUN_OUTCOME_EXIT, USER_RUN_OUTCOME_FATAL_TRAP, USER_RUN_OUTCOME_NONE};

/// kernelが`HartLocal`を持てるhartの数。boot hartとsecondary hart一つ。
pub(crate) const MAX_HARTS: usize = 2;

/// hart 1個分のuser実行状態。各fieldはそのhart自身だけが読み書きするため、
/// atomicは`static`へ置くためのinterior mutabilityとしてだけ使う。
/// dispatchの回数だけは、payloadの終わりにboot hartが全slotを読む。
/// smp-stack検査は、もう一方のhartのdispatch回数とkernel stack topも読む。
pub(crate) struct HartLocal {
    /// `HARTS`内の位置。0がboot hart。
    slot: usize,
    /// SBIが渡したhart id。boot hartの値から、起こすsecondary hartを決める。
    hart_id: AtomicUsize,
    /// このhartが`__run_user`でprocessを実行した回数。
    dispatches: AtomicUsize,
    /// 直前にdispatchしたpid。`usize::MAX`はまだ一度もない。
    last_pid: AtomicUsize,
    /// このhartが直近の`run_user`で`__run_user`へ渡したkernel stack top。
    /// 0はまだ一度もない。実行窓のS-mode trap診断が、溢れたstackのguard pageを
    /// この値から求める。hartごとに持つため、もう一方のhartが後から別のstackで
    /// 入っても上書きされない。
    kernel_stack_top: AtomicUsize,
    /// 実行中imageのaddress space（`AddressSpace`のaddress）。0は実行窓の外。
    user_space: AtomicUsize,
    /// handlerがuser memoryの読み書きに使う`IdentityFrameStore`のaddress。
    user_memory: AtomicUsize,
    /// payloadのdispatch loopが実行中のprocess。nullはprobe経路か実行窓の外。
    current_process: AtomicPtr<Process>,
    /// 現在のquantumを始めた`time` CSRの値。
    quantum_start: AtomicU64,
    /// handlerが`ReturnToKernel`の理由として書く`USER_RUN_OUTCOME_*`。
    run_outcome: AtomicUsize,
    /// `exit`の終了code。`run_outcome`が`USER_RUN_OUTCOME_EXIT`のときだけ有効。
    exit_code: AtomicUsize,
    /// 致命的なuser trapの`scause`と`stval`。
    fatal_scause: AtomicUsize,
    fatal_stval: AtomicUsize,
}

impl HartLocal {
    const fn new(slot: usize) -> Self {
        Self {
            slot,
            hart_id: AtomicUsize::new(usize::MAX),
            dispatches: AtomicUsize::new(0),
            last_pid: AtomicUsize::new(usize::MAX),
            kernel_stack_top: AtomicUsize::new(0),
            user_space: AtomicUsize::new(0),
            user_memory: AtomicUsize::new(0),
            current_process: AtomicPtr::new(core::ptr::null_mut()),
            quantum_start: AtomicU64::new(0),
            run_outcome: AtomicUsize::new(USER_RUN_OUTCOME_NONE),
            exit_code: AtomicUsize::new(usize::MAX),
            fatal_scause: AtomicUsize::new(0),
            fatal_stval: AtomicUsize::new(0),
        }
    }

    /// `HARTS`内の位置。BKLの所有者の記録などに使う。
    pub(crate) const fn slot(&self) -> usize {
        self.slot
    }

    /// timer tickを数えるboot hartなら`true`。
    pub(crate) const fn is_boot(&self) -> bool {
        self.slot == 0
    }

    /// SBIが渡したhart id。
    pub(crate) fn hart_id(&self) -> usize {
        self.hart_id.load(Ordering::Relaxed)
    }

    /// `pid`のdispatchを数え、このhartが直前と別のprocessへ切り替えたなら
    /// `true`を返す。最初のdispatchは切り替えに数えない。
    pub(crate) fn record_dispatch(&self, pid: usize) -> bool {
        self.dispatches.fetch_add(1, Ordering::Relaxed);
        let last = self.last_pid.swap(pid, Ordering::Relaxed);
        last != usize::MAX && last != pid
    }

    /// このhartが`__run_user`でprocessを実行した回数。
    #[cfg(any(feature = "qemu-test-smp-sched", feature = "qemu-test-smp-stack"))]
    pub(crate) fn dispatches(&self) -> usize {
        self.dispatches.load(Ordering::Relaxed)
    }

    /// `run_user`が`__run_user`へ入る直前に、このhartのkernel stack topを記録する。
    pub(crate) fn set_kernel_stack_top(&self, top: usize) {
        self.kernel_stack_top.store(top, Ordering::Relaxed);
    }

    /// このhartが直近の`run_user`で`__run_user`へ渡したkernel stack top。
    pub(crate) fn kernel_stack_top(&self) -> usize {
        self.kernel_stack_top.load(Ordering::Relaxed)
    }

    /// `__run_user`の直前に、handlerが使うaddress spaceとframe storeの
    /// addressを置く。handlerだけが解参照し、kernelへ戻ったら
    /// `clear_user_image`で消す。
    pub(crate) fn set_user_image(&self, space: usize, memory: usize) {
        self.user_space.store(space, Ordering::Relaxed);
        self.user_memory.store(memory, Ordering::Relaxed);
    }

    /// danglingになり得るaddressを、kernelへ戻った直後に消す。
    pub(crate) fn clear_user_image(&self) {
        self.set_user_image(0, 0);
    }

    /// 実行中imageの`AddressSpace`のaddress。実行窓の外では0。
    pub(crate) fn user_space(&self) -> usize {
        self.user_space.load(Ordering::Relaxed)
    }

    /// handlerがuser memoryへ書くための`IdentityFrameStore`のaddress。
    pub(crate) fn user_memory(&self) -> usize {
        self.user_memory.load(Ordering::Relaxed)
    }

    /// dispatch loopがこのhartで実行中のprocess。
    pub(crate) fn current_process(&self) -> *mut Process {
        self.current_process.load(Ordering::Relaxed)
    }

    pub(crate) fn set_current_process(&self, process: *mut Process) {
        self.current_process.store(process, Ordering::Relaxed);
    }

    /// dispatchした時刻（`time` CSR）からquantumを始める。
    pub(crate) fn start_quantum(&self, now: u64) {
        self.quantum_start.store(now, Ordering::Relaxed);
    }

    pub(crate) fn quantum_start(&self) -> u64 {
        self.quantum_start.load(Ordering::Relaxed)
    }

    /// `__run_user`の前に、前回の実行が残した終了理由を消す。
    pub(crate) fn reset_outcome(&self) {
        self.run_outcome
            .store(USER_RUN_OUTCOME_NONE, Ordering::Relaxed);
        self.exit_code.store(usize::MAX, Ordering::Relaxed);
        self.fatal_scause.store(0, Ordering::Relaxed);
        self.fatal_stval.store(0, Ordering::Relaxed);
    }

    /// handlerが`ReturnToKernel`の理由を書く。
    pub(crate) fn set_outcome(&self, outcome: usize) {
        self.run_outcome.store(outcome, Ordering::Relaxed);
    }

    /// handlerが最後に書いた終了理由。
    pub(crate) fn outcome(&self) -> usize {
        self.run_outcome.load(Ordering::Relaxed)
    }

    /// `exit`の終了codeを書き、終了理由を`USER_RUN_OUTCOME_EXIT`にする。
    pub(crate) fn set_exit(&self, code: usize) {
        self.exit_code.store(code, Ordering::Relaxed);
        self.set_outcome(USER_RUN_OUTCOME_EXIT);
    }

    pub(crate) fn exit_code(&self) -> usize {
        self.exit_code.load(Ordering::Relaxed)
    }

    /// 致命的なuser trapを書き、終了理由を`USER_RUN_OUTCOME_FATAL_TRAP`にする。
    pub(crate) fn set_fatal(&self, scause: usize, stval: usize) {
        self.fatal_scause.store(scause, Ordering::Relaxed);
        self.fatal_stval.store(stval, Ordering::Relaxed);
        self.set_outcome(USER_RUN_OUTCOME_FATAL_TRAP);
    }

    /// 致命的なuser trapの`(scause, stval)`。
    pub(crate) fn fatal(&self) -> (usize, usize) {
        (
            self.fatal_scause.load(Ordering::Relaxed),
            self.fatal_stval.load(Ordering::Relaxed),
        )
    }
}

static HARTS: [HartLocal; MAX_HARTS] = [HartLocal::new(0), HartLocal::new(1)];

/// boot hartの`tp`を最初のslotへ向ける。`kernel_main`の最初に呼ぶ。
pub(crate) fn init_boot(hart_id: usize) {
    enter(0, hart_id);
}

/// secondary hartの`tp`を二つ目のslotへ向ける。secondary hartの入口で、
/// `current`を使う他のどの処理よりも先に呼ぶ。
pub(crate) fn init_secondary(hart_id: usize) {
    enter(1, hart_id);
}

/// 全slot。IPIの送り先のhart idを引き、payloadの終わりにはboot hartが
/// dispatchの回数を集める。
pub(crate) fn all() -> &'static [HartLocal] {
    &HARTS
}

/// 呼び出したhartの`tp`を`slot`番目の`HartLocal`へ向ける。
fn enter(slot: usize, hart_id: usize) {
    let local = &HARTS[slot];
    local.hart_id.store(hart_id, Ordering::Relaxed);
    // Safety: compilerは`tp`を割り当てず、kernelの他のcodeも書かない。
    // 以後このhartの`current`は`local`を返す。
    unsafe {
        core::arch::asm!(
            "mv tp, {local}",
            local = in(reg) local as *const HartLocal,
            options(nostack, preserves_flags)
        );
    }
}

/// 呼び出したhartの`HartLocal`。`tp`が`init_boot`などで設定したslotを
/// 指していなければ、他hartの状態を壊す前にkernelを停止する。
pub(crate) fn current() -> &'static HartLocal {
    let tp: usize;
    // Safety: `tp`を読むだけで、memoryにもflagにも触れない。
    unsafe {
        core::arch::asm!(
            "mv {tp}, tp",
            tp = out(reg) tp,
            options(nomem, nostack, preserves_flags)
        );
    }
    let first = HARTS.as_ptr() as usize;
    let index = tp.wrapping_sub(first) / core::mem::size_of::<HartLocal>();
    match HARTS.get(index) {
        Some(local) if core::ptr::eq(local, tp as *const HartLocal) => local,
        _ => super::fatal_payload_error(format_args!(
            "MiniOS hart: tp={tp:#x} does not point at a hart slot\r\n"
        )),
    }
}
