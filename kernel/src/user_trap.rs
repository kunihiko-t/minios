use super::*;

#[cfg(target_arch = "riscv64")]
unsafe extern "C" {
    // Safety: `user.S`が`sret`でU-modeへ降りる唯一の入口として公開するC ABI境界である。
    // 直接は呼ばず、stack topをhartへ記録する`run_user`を通す。
    fn __run_user(
        context: *mut UserContext,
        user_satp: u64,
        kernel_satp: u64,
        kernel_stack_top: usize,
    ) -> RunExit;
    // Safety: `user.S`が公開するuser trap入口であり、4バイト境界にそろったsymbolである。
    pub(crate) fn __user_trap_entry();
}

/// `__run_user`でU-modeへ降りる。入る前に`kernel_stack_top`をこのhartの
/// `HartLocal`へ記録する。実行窓でkernel stackが溢れたとき、診断はこの値から
/// guard pageを求める。もう一方のhartが後から別のstackで入っても上書きされない。
///
/// # Safety
/// `__run_user`の契約を呼び出し側が満たす：`context`は有効な`UserContext`、
/// 両satpは有効なSv39 root、`kernel_stack_top`は連続した専用kernel stackの上端である。
#[cfg(target_arch = "riscv64")]
pub(crate) unsafe fn run_user(
    context: *mut UserContext,
    user_satp: u64,
    kernel_satp: u64,
    kernel_stack_top: usize,
) -> RunExit {
    hart::current().set_kernel_stack_top(kernel_stack_top);
    // Safety: 呼び出し側が上の契約を満たす。
    unsafe { __run_user(context, user_satp, kernel_satp, kernel_stack_top) }
}

#[cfg(target_arch = "riscv64")]
// `user.S`がシンボル名とC ABIを直接指定して呼ぶため、この名前とABIを変えてはならない。
#[unsafe(no_mangle)]
extern "C" fn rust_user_trap_handler(context: *mut UserContext) -> RunExit {
    // Safety: `user.S`がtrap frameとして組み立てた直後のkernel stack上の
    // 有効なcontextだけを渡す。
    unsafe { rust_user_trap_handler_impl(context) }
}

/// user trap入口が受けたS-mode由来のtrap。syscall処理中のkernel stack溢れは、
/// guard pageへのstore/load page faultとしてここへ届く。`fault_sp`はtrap時の
/// spである。guard pageは、このhartが直近の`run_user`へ渡したkernel stack topから
/// 求める。trap入口は`tp`をこのhartの`HartLocal`へ戻してからhandlerを呼ぶため、
/// handler中のtrapでも`hart::current`はこのhartを指す。
/// 元のstackは信用できないため、`user.S`の専用stack上で診断を出して停止する。
#[cfg(target_arch = "riscv64")]
// `user.S`がシンボル名とC ABIを直接指定して呼ぶため、この名前とABIを変えてはならない。
#[unsafe(no_mangle)]
extern "C" fn rust_kernel_trap_in_user_window(fault_sp: usize) -> ! {
    const LOAD_PAGE_FAULT: usize = 13;
    const STORE_PAGE_FAULT: usize = 15;
    let stack_top = hart::current().kernel_stack_top();
    let scause = arch::riscv64::csr::read_scause();
    let sepc = arch::riscv64::csr::read_sepc();
    let stval = arch::riscv64::csr::read_stval();
    if matches!(scause, LOAD_PAGE_FAULT | STORE_PAGE_FAULT)
        && minios_kernel::user::run::kernel_stack_guard_contains(stack_top, stval)
    {
        crate::console::emergency_print(format_args!(
            "\r\nMiniOS kernel stack overflow: sepc={sepc:#018x} stval={stval:#018x} sp={fault_sp:#018x} stack_top={stack_top:#018x}\r\n"
        ));
        finish_kernel_stack_overflow()
    }
    crate::console::emergency_print(format_args!(
        "\r\nMiniOS kernel trap: scause={scause:#018x} sepc={sepc:#018x} stval={stval:#018x} sp={fault_sp:#018x}\r\n"
    ));
    arch::riscv64::sbi::system_reset(
        arch::riscv64::sbi::ResetType::Shutdown,
        arch::riscv64::sbi::ResetReason::SystemFailure,
    )
}

#[cfg(all(
    target_arch = "riscv64",
    not(any(feature = "qemu-test-kernel-stack", feature = "qemu-test-smp-stack"))
))]
fn finish_kernel_stack_overflow() -> ! {
    arch::riscv64::sbi::system_reset(
        arch::riscv64::sbi::ResetType::Shutdown,
        arch::riscv64::sbi::ResetReason::SystemFailure,
    )
}

/// kernel-stack probeでは、guard pageで止まったことが成功条件である。
#[cfg(all(target_arch = "riscv64", feature = "qemu-test-kernel-stack"))]
fn finish_kernel_stack_overflow() -> ! {
    crate::console::emergency_print(format_args!(
        "[MINIOS_TEST] kernel-stack: overflow detected\r\n"
    ));
    successful_qemu_test_shutdown()
}

/// smp-stack検査では、もう一方のhartが別のkernel stack topで`__run_user`へ
/// 入った後に溢れても、溢れたhart自身のguard pageとして診断できたことが
/// 成功条件である。もう一方のhartがまだ入っていなければ、stack topを全hartで
/// 一つの値に置く誤りも同じ診断になり、検査の前提を満たさないため失敗とする。
#[cfg(all(target_arch = "riscv64", feature = "qemu-test-smp-stack"))]
fn finish_kernel_stack_overflow() -> ! {
    let this = hart::current();
    let other_top = hart::all()
        .iter()
        .find(|local| local.slot() != this.slot())
        .map_or(0, |local| local.kernel_stack_top());
    if other_top == 0 || other_top == this.kernel_stack_top() {
        crate::console::emergency_print(format_args!(
            "[MINIOS_TEST] smp-stack: failed other_stack_top={other_top:#x}\r\n"
        ));
        arch::riscv64::sbi::system_reset(
            arch::riscv64::sbi::ResetType::Shutdown,
            arch::riscv64::sbi::ResetReason::SystemFailure,
        )
    }
    crate::console::emergency_print(format_args!(
        "[MINIOS_TEST] smp-stack: overflow detected\r\n"
    ));
    successful_qemu_test_shutdown()
}

/// smp-stack検査：このtrapが`exit`のsyscallなら、もう一方のhartが
/// `__run_user`でprocessへ2回入るまで、BKLを取る前に待つ。2回目のdispatchが
/// 数えられた時点で、1回目の`__run_user`は終わっている。BKLを持たずに
/// 待つため、もう一方のhartはsyscallとdispatchを続けられる。来なければ
/// 待ち続け、testは期限切れで失敗する。
#[cfg(all(target_arch = "riscv64", feature = "qemu-test-smp-stack"))]
fn wait_for_other_hart_dispatch(context: &UserContext) {
    const ECALL_FROM_U: usize = 8;
    if arch::riscv64::csr::read_scause() != ECALL_FROM_U
        || context.register(17) != minios_abi::syscall::SyscallNumber::Exit as usize
    {
        return;
    }
    let this = hart::current().slot();
    let Some(other) = hart::all().iter().find(|local| local.slot() != this) else {
        return;
    };
    let start = other.dispatches();
    while other.dispatches() < start + 2 {
        core::hint::spin_loop();
    }
}

/// syscall処理中のtrap stackを、guard pageへ届くまで再帰で使い切る。
/// 一段ごとに`black_box`へ渡す配列がframeをstack上に残す。
#[cfg(all(
    target_arch = "riscv64",
    any(feature = "qemu-test-kernel-stack", feature = "qemu-test-smp-stack")
))]
#[allow(unconditional_recursion)]
#[inline(never)]
fn exhaust_kernel_stack(depth: usize) -> usize {
    let mut frame = [0u8; 256];
    frame[depth % frame.len()] = depth as u8;
    core::hint::black_box(&mut frame);
    exhaust_kernel_stack(depth + 1) + usize::from(frame[0])
}

/// stack-budget検査が`exit`の中で使うtrap stackの深さ。予算より1 page深く、
/// guard pageまでは3 pageを残す。
#[cfg(all(target_arch = "riscv64", feature = "qemu-test-stack-budget"))]
const STACK_BUDGET_PROBE_DEPTH: usize = minios_kernel::user::run::KERNEL_STACK_BUDGET + PAGE_SIZE;

/// trap stackを、`floor`以下に届くframeができるまで再帰で使ってから戻る。
/// 一段ごとに`black_box`へ渡す配列が、塗られたstackを書き換える。
#[cfg(all(target_arch = "riscv64", feature = "qemu-test-stack-budget"))]
#[inline(never)]
fn consume_kernel_stack_to(floor: usize) -> usize {
    let mut frame = [0u8; 256];
    core::hint::black_box(&mut frame);
    if frame.as_ptr() as usize <= floor {
        return usize::from(frame[0]);
    }
    consume_kernel_stack_to(floor) + usize::from(frame[0])
}

/// user trapをBKLの内側で処理する。`Resume`ではU-modeへ戻る前にBKLを
/// 手放し、`ReturnToKernel`では持ったまま`__run_user`の呼び出し元へ返す。
/// 呼び出し元（dispatch loopやprobe）は、trap窓で記録された状態を他の
/// hartに割り込まれずに引き継ぎ、次の`__run_user`の前に手放す。
#[cfg(target_arch = "riscv64")]
unsafe fn rust_user_trap_handler_impl(context: *mut UserContext) -> RunExit {
    // Safety: 呼び出し側の契約により有効なcontextである。
    #[cfg(feature = "qemu-test-smp-stack")]
    wait_for_other_hart_dispatch(unsafe { &*context });
    crate::smp::lock();
    // trap窓のfile I/Oは、device完了待ちになったら`WouldBlock`として返し、
    // callerを`BlockedOnIo`で寝かせられる。trap窓の外（dispatch loop）では
    // 待ちを返さずにpollで完了させるため、BKLを手放すか持ったまま戻る前に下げる。
    crate::storage::virtio_blk::set_io_block_allowed(true);
    // Safety: 呼び出し側の契約により有効なcontextである。
    let exit = unsafe { handle_user_trap_locked(context) };
    crate::storage::virtio_blk::set_io_block_allowed(false);
    if exit == RunExit::Resume {
        // syscallがprocessを起こしたりspawnしたりして、どのhartも手を付けて
        // いない仕事が増えていれば、idleで眠るもう一方のhartを起こす。
        // `ReturnToKernel`では、このhartのdispatch loopが同じ確認をする。
        // Safety: BKLを持つtrap handlerの実行窓である。
        unsafe { wake_idle_hart_for_waiting_work() };
        crate::smp::unlock();
    }
    exit
}

#[cfg(target_arch = "riscv64")]
unsafe fn handle_user_trap_locked(context: *mut UserContext) -> RunExit {
    let scause = arch::riscv64::csr::read_scause();
    let stval = arch::riscv64::csr::read_stval();
    // Safety: 呼び出し側の契約により有効なcontextである。
    let context = unsafe { &mut *context };
    let action = minios_kernel::user::trap::handle_user_trap(context, scause, stval);
    if current_process_killed() {
        return user_trap_killed(action);
    }
    match action {
        TrapAction::SystemCall => user_trap_system_call(context),
        TrapAction::Timer => user_trap_timer(),
        // PLICのclaim/dispatchだけを済ませ、同じuser contextへそのまま戻す。
        // stdinやdeviceの完了を待つprocessは、dispatch loopの先頭でしか
        // 起きないため、idleで眠るもう一方のhartを起こしてloopを回させる。
        TrapAction::External => {
            crate::drivers::plic::handle_external_pending();
            crate::smp::wake_idle_hart(|| true);
            RunExit::Resume
        }
        // killされていないprocessへ届いたIPI。既に起きていたhartへの
        // `wake_idle_hart`や、対象の回収後に届いた`kick_other_hart`の残りで、
        // 用がないためpendingを下ろして同じuser contextへそのまま戻す。
        TrapAction::Software => {
            crate::smp::clear_ipi();
            RunExit::Resume
        }
        TrapAction::Fatal { scause, stval } => user_trap_fatal(scause, stval),
    }
}

/// このhartが実行中のprocessを、別のhartのprocessが`kill`したなら`true`。
/// probe経路は`current_process`を設定しないため常に`false`である。
#[cfg(target_arch = "riscv64")]
fn current_process_killed() -> bool {
    let process = hart::current().current_process();
    // Safety: BKLを持っており、dispatch loopは実行中（`on_cpu`）のprocessを
    // tableから取り出さないため、pointerは生きている。
    !process.is_null() && unsafe { (*process).is_killed() }
}

/// killされたprocessのtrap。syscallもfaultも処理せず、割り込みの後始末だけを
/// 済ませてdispatch loopへ戻す。loopは`on_cpu`を下ろした後の走査で
/// `EXIT_CODE_KILLED`として回収する。
#[cfg(target_arch = "riscv64")]
fn user_trap_killed(action: TrapAction) -> RunExit {
    match action {
        TrapAction::Timer => {
            if let Err(error) = time::handle_interrupt() {
                crate::console::emergency_print(format_args!("MiniOS user timer: {error:?}\r\n"));
                hart::current().set_outcome(USER_RUN_OUTCOME_SOURCE_FAILURE);
                return RunExit::ReturnToKernel;
            }
        }
        TrapAction::External => crate::drivers::plic::handle_external_pending(),
        // killしたhartが送ったIPI（`kick_other_hart`）で、次のtickより先に戻った。
        TrapAction::Software => {
            #[cfg(feature = "qemu-test-smp-kill")]
            crate::smp::note_kill_kick();
            crate::smp::clear_ipi();
        }
        TrapAction::SystemCall | TrapAction::Fatal { .. } => {}
    }
    hart::current().set_outcome(USER_RUN_OUTCOME_PREEMPTED);
    RunExit::ReturnToKernel
}

/// `ReadComplete`の受信済みbyteをguestへ届け、`a0`へ長さを書く。
/// copyは`copy_to_user`が`check_user_writable_range`と同じpage walkで
/// U/Wを再検査しながら物理frameへ書くため、検査経路と書き込み経路が
/// ずれない。S-modeからU pageへのSUM書き込みは不要になった。
#[cfg(target_arch = "riscv64")]
fn complete_user_read(
    context: &mut UserContext,
    space: &AddressSpace,
    start: u64,
    len: usize,
    data: &[u8],
) {
    // Safety: このhartの`user_memory`を指す共有参照はdispatchの
    // 呼び出しで返却済みであり、実行窓の排他契約で`&mut`へ変換できる。
    let memory = unsafe { &mut *(hart::current().user_memory() as *mut IdentityFrameStore) };
    complete_read(context, space, memory, start, len, data);
}

#[cfg(all(
    target_arch = "riscv64",
    not(any(
        feature = "qemu-test-user-entry",
        feature = "qemu-test-user-trap",
        feature = "qemu-test-user-syscall",
        feature = "qemu-test-user-exit"
    ))
))]
fn user_trap_system_call(context: &mut UserContext) -> RunExit {
    // production payload path: dispatch staticsが設定されていない状態での
    // syscall (shell経由など) は起こり得ない。0なら早期に FAIL へ落とす。
    // Safety: 0比較のみで解参照しない。
    if hart::current().user_space() == 0 {
        crate::console::emergency_print(format_args!(
            "MiniOS user syscall without an active run\r\n"
        ));
        arch::riscv64::sbi::system_reset(
            arch::riscv64::sbi::ResetType::Shutdown,
            arch::riscv64::sbi::ResetReason::SystemFailure,
        );
    }
    // smp-stack検査は、もう一方のhartが`__run_user`を通った後の`exit`で、
    // 本物のsyscall trapの中のtrap stackを使い切る。
    #[cfg(feature = "qemu-test-smp-stack")]
    if context.register(17) == minios_abi::syscall::SyscallNumber::Exit as usize {
        core::hint::black_box(exhaust_kernel_stack(0));
    }
    // stack-budget検査は、`exit`の中でtrap stackを予算より深く使ってから戻り、
    // 溢れないまま回収時の走査で見つかることを確かめる。
    #[cfg(feature = "qemu-test-stack-budget")]
    if context.register(17) == minios_abi::syscall::SyscallNumber::Exit as usize {
        let floor = hart::current().kernel_stack_top() - STACK_BUDGET_PROBE_DEPTH;
        core::hint::black_box(consume_kernel_stack_to(floor));
    }
    // Safety: runnerが`__run_user`の直前にこのhartへ設定した参照である。
    // handlerの実行中はrunnerがassembly内で待機しているため、同時にaliasしない。
    let space = unsafe { &*(hart::current().user_space() as *const AddressSpace) };
    let memory = unsafe { &*(hart::current().user_memory() as *const IdentityFrameStore) };
    // Safety: 実行窓のhandlerが1 trapにつき1回だけ借り、外へ持ち出さない。
    let staging = unsafe { borrow_stdin_staging() };
    let mut source = control::UartControlSource::new(staging);
    let mut read_scratch = [0u8; minios_abi::syscall::MAX_READ_LEN];
    let flow = dispatch_syscall(
        context,
        space,
        memory,
        &mut control::UartControlSink,
        &mut source,
        &mut read_scratch,
    );
    match flow {
        SyscallFlow::Resume => RunExit::Resume,
        SyscallFlow::ReadComplete { start, len } => {
            complete_user_read(context, space, start, len, &read_scratch[..len]);
            RunExit::Resume
        }
        SyscallFlow::RecvComplete {
            start,
            len,
            addr_start,
        } => {
            // 先にsockaddrを書いてa0を上書きさせ、最後にpayload copyが
            // `a0 = len`を確定する。
            complete_user_read(
                context,
                space,
                addr_start,
                minios_abi::syscall::SOCKADDR_LEN,
                &read_scratch[len..len + minios_abi::syscall::SOCKADDR_LEN],
            );
            complete_user_read(context, space, start, len, &read_scratch[..len]);
            RunExit::Resume
        }
        SyscallFlow::Exit(code) => {
            hart::current().set_exit(code as usize);
            RunExit::ReturnToKernel
        }
        SyscallFlow::Blocked => {
            hart::current().set_outcome(USER_RUN_OUTCOME_BLOCKED);
            RunExit::ReturnToKernel
        }
        SyscallFlow::Exec => {
            hart::current().set_outcome(USER_RUN_OUTCOME_EXEC);
            RunExit::ReturnToKernel
        }
        // `yield`/`sleep`はtimer preemptと同じoutcomeでkernelへ戻る。
        // `sleep`のcallerはcontrol層がsleep状態へmark済みである。
        SyscallFlow::Yield => {
            hart::current().set_outcome(USER_RUN_OUTCOME_PREEMPTED);
            RunExit::ReturnToKernel
        }
        SyscallFlow::Fatal(()) => {
            hart::current().set_outcome(USER_RUN_OUTCOME_SINK_FAILURE);
            RunExit::ReturnToKernel
        }
        SyscallFlow::SourceFatal(_) => {
            hart::current().set_outcome(USER_RUN_OUTCOME_SOURCE_FAILURE);
            RunExit::ReturnToKernel
        }
    }
}

#[cfg(all(
    target_arch = "riscv64",
    not(any(
        feature = "qemu-test-user-entry",
        feature = "qemu-test-user-trap",
        feature = "qemu-test-user-syscall",
        feature = "qemu-test-user-exit"
    ))
))]
fn user_trap_fatal(scause: usize, stval: usize) -> RunExit {
    // schedulerへ戻してからmanifestの終了契約に応じた診断を送る。
    // 複数imageのuser例外をGuestErrorにすると、hostが他のタスクまで停止してしまう。
    hart::current().set_fatal(scause, stval);
    RunExit::ReturnToKernel
}

/// U-mode実行中のsupervisor timer割り込み。tickを数えて次tickを再アームし、
/// dispatchから1 tick分走っていればkernelへ戻ってschedulerが`Preempted`として
/// 中断processを再選対象へ戻す。まだ走っていなければ（dispatch直後に、前の
/// processのkernel内処理の間に期限を過ぎたtickが届いた場合）同じprocessへ戻る。
#[cfg(all(
    target_arch = "riscv64",
    not(any(
        feature = "qemu-test-user-entry",
        feature = "qemu-test-user-trap",
        feature = "qemu-test-user-syscall",
        feature = "qemu-test-user-exit"
    ))
))]
fn user_trap_timer() -> RunExit {
    if let Err(error) = time::handle_interrupt() {
        // timerの再アーム失敗はタスクのuser例外ではなくkernel側の障害である。
        // 複数imageでも正常なタスク分離として扱わず、payload全体を失敗させる。
        crate::console::emergency_print(format_args!("MiniOS user timer: {error:?}\r\n"));
        hart::current().set_outcome(USER_RUN_OUTCOME_SOURCE_FAILURE);
        return RunExit::ReturnToKernel;
    }
    if !time::quantum_expired() {
        return RunExit::Resume;
    }
    hart::current().set_outcome(USER_RUN_OUTCOME_PREEMPTED);
    RunExit::ReturnToKernel
}

/// probe経路は実行前にSTIEを落とすため、timer割り込みは到達しないはずの
/// 環境異常である。発生した場合はprobeの前提が崩れたとして失敗終了する。
#[cfg(all(
    target_arch = "riscv64",
    any(
        feature = "qemu-test-user-entry",
        feature = "qemu-test-user-trap",
        feature = "qemu-test-user-syscall",
        feature = "qemu-test-user-exit"
    )
))]
fn user_trap_timer() -> RunExit {
    crate::console::emergency_print(format_args!(
        "[MINIOS_TEST] failed: unexpected timer interrupt inside user probe\r\n"
    ));
    arch::riscv64::sbi::system_reset(
        arch::riscv64::sbi::ResetType::Shutdown,
        arch::riscv64::sbi::ResetReason::SystemFailure,
    )
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-user-entry"))]
fn user_trap_system_call(_context: &mut UserContext) -> RunExit {
    // 分類を通過した時点で、このtrapがU-modeのecallであることは確定している。
    crate::println!("[MINIOS_TEST] user-entry: reached");
    RunExit::ReturnToKernel
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-user-trap"))]
fn user_trap_system_call(_context: &mut UserContext) -> RunExit {
    // このprobeのfixtureはecallを実行しない。到達したらharness側の欠陥である。
    crate::console::emergency_print(format_args!(
        "[MINIOS_TEST] failed: user-trap unexpected ecall\r\n"
    ));
    arch::riscv64::sbi::system_reset(
        arch::riscv64::sbi::ResetType::Shutdown,
        arch::riscv64::sbi::ResetReason::SystemFailure,
    )
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-user-syscall"))]
fn user_trap_system_call(context: &mut UserContext) -> RunExit {
    // Safety: probe runnerが`__run_user`の前にこのhartへ設定した参照である。
    // handlerの実行中はrunnerがassembly内で待機しているため、同時にaliasしない。
    let space = unsafe { &*(hart::current().user_space() as *const AddressSpace) };
    let memory = unsafe { &*(hart::current().user_memory() as *const IdentityFrameStore) };
    // Safety: 実行窓のhandlerが1 trapにつき1回だけ借り、外へ持ち出さない。
    let staging = unsafe { borrow_stdin_staging() };
    let mut source = control::UartControlSource::new(staging);
    let mut read_scratch = [0u8; minios_abi::syscall::MAX_READ_LEN];
    let flow = dispatch_syscall(
        context,
        space,
        memory,
        &mut control::UartControlSink,
        &mut source,
        &mut read_scratch,
    );
    match flow {
        SyscallFlow::Resume => RunExit::Resume,
        SyscallFlow::ReadComplete { start, len } => {
            complete_user_read(context, space, start, len, &read_scratch[..len]);
            RunExit::Resume
        }
        SyscallFlow::RecvComplete {
            start,
            len,
            addr_start,
        } => {
            complete_user_read(
                context,
                space,
                addr_start,
                minios_abi::syscall::SOCKADDR_LEN,
                &read_scratch[len..len + minios_abi::syscall::SOCKADDR_LEN],
            );
            complete_user_read(context, space, start, len, &read_scratch[..len]);
            RunExit::Resume
        }
        SyscallFlow::Exit(code) => {
            // このprobeのExit経路はsinkへ直接frameを1回載せる。
            use minios_kernel::user::syscall::ControlSink as _;
            let mut sink = control::UartControlSink;
            let _ = sink.frame(minios_abi::control::FrameKind::Exit, &code.to_le_bytes());
            RunExit::ReturnToKernel
        }
        SyscallFlow::Blocked => {
            // probe fixtureはhost scriptが入力を同期済みであり、readで
            // 待つ設計ではない。到達したらharness側の欠陥である。
            crate::console::emergency_print(format_args!(
                "[MINIOS_TEST] failed: user-syscall blocked read\r\n"
            ));
            arch::riscv64::sbi::system_reset(
                arch::riscv64::sbi::ResetType::Shutdown,
                arch::riscv64::sbi::ResetReason::SystemFailure,
            )
        }
        SyscallFlow::Exec => {
            // probe fixtureはexecを呼ばない。到達したらharness側の欠陥。
            crate::console::emergency_print(format_args!(
                "[MINIOS_TEST] failed: user-syscall exec\r\n"
            ));
            arch::riscv64::sbi::system_reset(
                arch::riscv64::sbi::ResetType::Shutdown,
                arch::riscv64::sbi::ResetReason::SystemFailure,
            )
        }
        // probeにはschedulerがないため、自分へ戻るyieldとしてそのまま再開する。
        SyscallFlow::Yield => RunExit::Resume,
        SyscallFlow::Fatal(()) => {
            crate::console::emergency_print(format_args!(
                "[MINIOS_TEST] failed: user-syscall sink failure\r\n"
            ));
            arch::riscv64::sbi::system_reset(
                arch::riscv64::sbi::ResetType::Shutdown,
                arch::riscv64::sbi::ResetReason::SystemFailure,
            )
        }
        SyscallFlow::SourceFatal(_) => {
            crate::console::emergency_print(format_args!(
                "[MINIOS_TEST] failed: user-syscall source failure\r\n"
            ));
            arch::riscv64::sbi::system_reset(
                arch::riscv64::sbi::ResetType::Shutdown,
                arch::riscv64::sbi::ResetReason::SystemFailure,
            )
        }
    }
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-user-exit"))]
fn user_trap_system_call(context: &mut UserContext) -> RunExit {
    // kernel-stack probeは本物のsyscall trapの中でtrap stackを使い切る。
    #[cfg(feature = "qemu-test-kernel-stack")]
    core::hint::black_box(exhaust_kernel_stack(0));
    // Safety: user-exit runnerが`__run_user`の直前にこのhartへ設定し、
    // assemblyがkernelへ戻るまで所有する参照である。
    let space = unsafe { &*(hart::current().user_space() as *const AddressSpace) };
    let memory = unsafe { &*(hart::current().user_memory() as *const IdentityFrameStore) };
    // Safety: 実行窓のhandlerが1 trapにつき1回だけ借り、外へ持ち出さない。
    let staging = unsafe { borrow_stdin_staging() };
    let mut source = control::UartControlSource::new(staging);
    let mut read_scratch = [0u8; minios_abi::syscall::MAX_READ_LEN];
    let flow = dispatch_syscall(
        context,
        space,
        memory,
        &mut control::UartControlSink,
        &mut source,
        &mut read_scratch,
    );
    match flow {
        SyscallFlow::Resume => RunExit::Resume,
        SyscallFlow::ReadComplete { start, len } => {
            complete_user_read(context, space, start, len, &read_scratch[..len]);
            RunExit::Resume
        }
        SyscallFlow::RecvComplete {
            start,
            len,
            addr_start,
        } => {
            complete_user_read(
                context,
                space,
                addr_start,
                minios_abi::syscall::SOCKADDR_LEN,
                &read_scratch[len..len + minios_abi::syscall::SOCKADDR_LEN],
            );
            complete_user_read(context, space, start, len, &read_scratch[..len]);
            RunExit::Resume
        }
        SyscallFlow::Exit(code) => {
            hart::current().set_exit(code as usize);
            RunExit::ReturnToKernel
        }
        SyscallFlow::Blocked => {
            // このprobeのfixtureはreadを呼ばない。blocked readはharness欠陥。
            crate::console::emergency_print(format_args!(
                "[MINIOS_TEST] failed: user-exit blocked read\r\n"
            ));
            arch::riscv64::sbi::system_reset(
                arch::riscv64::sbi::ResetType::Shutdown,
                arch::riscv64::sbi::ResetReason::SystemFailure,
            )
        }
        SyscallFlow::Exec => {
            // このprobeのfixtureはexecを呼ばない。到達したらharness欠陥。
            crate::console::emergency_print(format_args!(
                "[MINIOS_TEST] failed: user-exit exec\r\n"
            ));
            arch::riscv64::sbi::system_reset(
                arch::riscv64::sbi::ResetType::Shutdown,
                arch::riscv64::sbi::ResetReason::SystemFailure,
            )
        }
        // probeにはschedulerがないため、自分へ戻るyieldとしてそのまま再開する。
        SyscallFlow::Yield => RunExit::Resume,
        SyscallFlow::Fatal(()) => {
            hart::current().set_outcome(USER_RUN_OUTCOME_SINK_FAILURE);
            RunExit::ReturnToKernel
        }
        SyscallFlow::SourceFatal(_) => {
            hart::current().set_outcome(USER_RUN_OUTCOME_SOURCE_FAILURE);
            RunExit::ReturnToKernel
        }
    }
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-user-entry"))]
fn user_trap_fatal(scause: usize, stval: usize) -> RunExit {
    crate::console::emergency_print(format_args!(
        "[MINIOS_TEST] failed: user-entry expected U-mode ecall, scause={scause:#018x} stval={stval:#018x}\r\n"
    ));
    arch::riscv64::sbi::system_reset(
        arch::riscv64::sbi::ResetType::Shutdown,
        arch::riscv64::sbi::ResetReason::SystemFailure,
    )
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-user-trap"))]
fn user_trap_fatal(scause: usize, stval: usize) -> RunExit {
    const STORE_PAGE_FAULT: usize = 15;
    // fixtureがstoreを試すのはmachine記述が発見したUART pageである。
    let supervisor_uart_page = machine::spec().uart_base;
    if scause != STORE_PAGE_FAULT || stval != supervisor_uart_page {
        crate::console::emergency_print(format_args!(
            "[MINIOS_TEST] failed: user-trap expected supervisor UART denial, scause={scause:#018x} stval={stval:#018x}\r\n"
        ));
        arch::riscv64::sbi::system_reset(
            arch::riscv64::sbi::ResetType::Shutdown,
            arch::riscv64::sbi::ResetReason::SystemFailure,
        )
    }
    // 期待markerは独立した正確な一行で出す。成功marker (`user-trap: ok`) は
    // 決して出力しない。診断は次の行へ置く。
    crate::console::emergency_print(format_args!(
        "[MINIOS_TEST] user-trap: rejected\r\nMiniOS user trap: scause={scause:#018x} stval={stval:#018x}\r\n"
    ));
    // 拒否自体はこのprobeの成功条件であるため、正常shutdownでharnessへ検証を委ねる。
    successful_qemu_test_shutdown()
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-user-syscall"))]
fn user_trap_fatal(scause: usize, stval: usize) -> RunExit {
    if scause == 3 {
        // fixtureの全検査を通した後のebreak。成功markerを出して正常shutdownする。
        // 直前のUART出力はframe byte列 (改行を含まない) のため、markerを
        // 必ず新しい行から始める。
        crate::println!("\r\n[MINIOS_TEST] user-syscall: ok");
        successful_qemu_test_shutdown()
    }
    crate::console::emergency_print(format_args!(
        "[MINIOS_TEST] failed: user-syscall unexpected fatal, scause={scause:#018x} stval={stval:#018x}\r\n"
    ));
    arch::riscv64::sbi::system_reset(
        arch::riscv64::sbi::ResetType::Shutdown,
        arch::riscv64::sbi::ResetReason::SystemFailure,
    )
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-user-exit"))]
fn user_trap_fatal(scause: usize, stval: usize) -> RunExit {
    hart::current().set_fatal(scause, stval);
    RunExit::ReturnToKernel
}
