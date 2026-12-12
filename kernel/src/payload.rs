use core::sync::atomic::{AtomicPtr, Ordering};

use super::*;
use crate::proc_runtime::*;
use crate::user_trap::*;

/// 終了したprocessをtableから取り出して全所有frameを回収する。
/// fd tableはprocess内に閉じるため`take`とともに死ぬ。socket tableは
/// process外の共有resourceなので、所有者をpidで引いてここで解放する。
/// 回収に失敗した場合は一回だけ再試行し、それでも駄目ならpayload全体を中止する。
/// debug buildでは、回収の前にkernel trap stackの最大使用量を予算と比べる。
#[cfg(target_arch = "riscv64")]
fn reclaim_process_slot(
    table: &mut ProcessTable,
    pid: usize,
    frames: &mut dyn FrameSource,
    memory: *const IdentityFrameStore,
) {
    let Some(mut process) = table.take(pid) else {
        return;
    };
    if cfg!(debug_assertions) {
        // Safety: `memory`は`Scheduler::memory`であり、payloadの間ずっと生きる。
        // trap handlerと同じく共有参照から読むだけである。
        check_kernel_stack_budget(pid, &process, unsafe { &*memory });
    }
    // Safety: BKLを持つdispatch loopから呼ばれ、どのhartのtrap handlerも
    // socket tableを借用していない。
    unsafe { close_net_sockets_for(pid) };
    if process.reclaim(frames).is_err() && process.reclaim(frames).is_err() {
        fatal_payload_error(format_args!("MiniOS payload: reclaim pid={pid} failed\r\n"));
    }
}

/// 回収するprocessのkernel trap stackの最大使用量が`KERNEL_STACK_BUDGET`を
/// 超えていれば、guard pageへ届く前に余裕が減ったことを知らせてpayloadを止める。
#[cfg(target_arch = "riscv64")]
fn check_kernel_stack_budget(pid: usize, process: &Process, memory: &IdentityFrameStore) {
    use minios_kernel::user::run::{KERNEL_STACK_BUDGET, KERNEL_STACK_PAGES};
    let used = match process.kernel_stack_high_water(memory) {
        Ok(used) => used,
        Err(error) => fatal_payload_error(format_args!(
            "MiniOS payload: kernel stack scan pid={pid} failed: {error:?}\r\n"
        )),
    };
    if used > KERNEL_STACK_BUDGET {
        crate::console::emergency_print(format_args!(
            "MiniOS payload: kernel stack pid={pid} used {used} of {} bytes, over the {KERNEL_STACK_BUDGET}-byte budget\r\n",
            KERNEL_STACK_PAGES * PAGE_SIZE
        ));
        finish_kernel_stack_budget()
    }
}

#[cfg(all(target_arch = "riscv64", not(feature = "qemu-test-stack-budget")))]
fn finish_kernel_stack_budget() -> ! {
    arch::riscv64::sbi::system_reset(
        arch::riscv64::sbi::ResetType::Shutdown,
        arch::riscv64::sbi::ResetReason::SystemFailure,
    )
}

/// stack-budget検査では、予算を超えたstackを回収時に見つけたことが成功条件である。
#[cfg(all(target_arch = "riscv64", feature = "qemu-test-stack-budget"))]
fn finish_kernel_stack_budget() -> ! {
    crate::console::emergency_print(format_args!(
        "[MINIOS_TEST] stack-budget: over budget detected\r\n"
    ));
    successful_qemu_test_shutdown()
}

/// statusを台帳へ記録して終了を通知し、waiterの起床後に所有resourceを回収する。
/// statusなしは単一imageのfatalやkernel側障害であり、成功のExitを送らない。
#[cfg(target_arch = "riscv64")]
fn complete_process(
    table: &mut ProcessTable,
    pid: usize,
    code: Option<u32>,
    multi: bool,
    sink: &mut control::UartControlSink,
    frames: &mut dyn FrameSource,
    memory: *const IdentityFrameStore,
) {
    if let Some(code) = code {
        table.record_exit(pid, code);
        use minios_kernel::user::syscall::ControlSink as _;
        if multi {
            let payload = minios_abi::control::ProcExitPayload {
                pid: pid as u32,
                code,
            }
            .encode();
            let _ = sink.frame(minios_abi::control::FrameKind::ProcExit, &payload);
        } else {
            let _ = sink.frame(minios_abi::control::FrameKind::Exit, &code.to_le_bytes());
        }
    }
    table.wake_on_exit(pid);
    reclaim_process_slot(table, pid, frames, memory);
}

/// tableに残る全processを回収する。spawn途中の失敗経路で使う。
#[cfg(target_arch = "riscv64")]
fn reclaim_process_table(table: &mut ProcessTable, frames: &mut dyn FrameSource) {
    while let Some(mut process) = table.take_oldest() {
        let _ = process.reclaim(frames);
    }
}

/// 全hartが共有するscheduler状態。BKLを持つhartだけが読み書きする。
/// 戻らない`run_boot_payload`のframeに置き、`SCHEDULER`から指す。
#[cfg(target_arch = "riscv64")]
struct Scheduler {
    table: ProcessTable,
    /// handlerがuser memoryの読み書きに使うframe store。`kernel_main`の
    /// localで、payloadの間ずっと生きている。
    memory: *mut IdentityFrameStore,
    /// secondary hartが最初に有効にするkernel address spaceのroot。
    kernel_root: PhysPageNum,
    kernel_satp: u64,
    multi: bool,
    sink: control::UartControlSink,
    /// 各hartが直前と別のprocessをdispatchした回数の合計。
    switches: usize,
    failed: usize,
    last_code: u32,
    /// `__run_user`でprocessを実行中のhartの数と、その最大値。
    running: usize,
    max_running: usize,
}

/// secondary hartが`run_boot_payload`の`Scheduler`を見つけるためのpointer。
/// boot hartが`hart_start`の前にReleaseで公開する。
#[cfg(target_arch = "riscv64")]
static SCHEDULER: AtomicPtr<Scheduler> = AtomicPtr::new(core::ptr::null_mut());

/// production payload path: Ready frameを送り、予約窓の全imageをprocessとして
/// spawnし、timerプリエンプションのround-robinで全processが終了するまで回す。
/// QEMUがhartを複数持てば、`hart::MAX_HARTS`個までをschedulerへ参加させる。
///
/// `read`は入力未到着のとき`Blocked`としてkernelへ戻り、processはstdin待ち
/// 状態で再選対象から外れる。入力が届くとecallがやり直されて完了する。
/// Stdin frameの受信は`StdinStaging`の再開可能なdecoderがbyte単位で蓄積し、
/// frame途中でbyteが尽きても`WouldBlock`として再び`Blocked`へ戻るため、
/// 受信途中の間も他processが進み続ける。
#[cfg(target_arch = "riscv64")]
pub(crate) fn run_boot_payload(
    kernel_space: &AddressSpace,
    plan: &KernelMapPlan,
    memory: &mut IdentityFrameStore,
    payload: BootPayload<'static>,
) -> ! {
    let mut frames = GlobalFrames;
    let before = frames.stats();
    let kernel_root = PhysPageNum::from_start(kernel_space.root().as_u64())
        .expect("kernel root page number is valid");
    let kernel_satp = arch::riscv64::csr::sv39_satp_bits(kernel_root);
    let image_count = payload.images().count();
    // manifest v2ではProcExit frameでprocess個別の終了を通知し、v1互換の
    // 単一imageでは従来のExit frameを送る。
    let multi = payload.manifest().version() >= 2;

    // image宣言順にspawnし、slot index (=pid) をmanifest順と一致させる。
    // 所有権台帳は各processが内部所有する。静的arenaは要らない。
    let mut table = ProcessTable::new();
    for (index, spec) in payload.images().enumerate() {
        let mut argv: [&str; minios_abi::manifest::ARG_MAX_COUNT] =
            [""; minios_abi::manifest::ARG_MAX_COUNT];
        let mut argc = 0usize;
        for argument in spec.args() {
            argv[argc] = argument;
            argc += 1;
        }
        match Process::spawn(
            spec.name(),
            payload.image_elf(&spec),
            &argv[..argc],
            minios_kernel::process::FileFdTable::new(),
            &mut frames,
            memory,
            plan.blocks(),
        ) {
            Ok(process) => {
                let pid = table
                    .insert(process)
                    .expect("manifest caps image count below MAX_PROCS");
                if pid != index {
                    fatal_payload_error(format_args!(
                        "MiniOS payload: unexpected pid {pid} for image {index}\r\n"
                    ));
                }
            }
            Err(failure) => {
                // 回収しきれなかったimageが残っていればdestroyを一度試す。
                if let Some(image) = failure.image {
                    let _ = image.destroy(&mut frames);
                }
                reclaim_process_table(&mut table, &mut frames);
                fatal_payload_error(format_args!(
                    "MiniOS payload: spawn {index}, {:?}\r\n",
                    failure.error
                ));
            }
        }
    }

    // user trap入口を指し直し、Supervisor timer割り込みを有効化する。
    // `time::init`が立てたsstatus.SIEはboot以降1のままなので、このまま
    // `stvec`をuser入口へ向けるとS-mode実行中に届いたtickがsscratch未設定の
    // `__user_trap_entry`へ飛び、context保存先がアドレス0付近へずれて壊れる。
    // U-mode中の割り込み配送はsstatus.SIEに依らないため、実行窓ではS-mode側を
    // 遮断してから`stvec`と`sie`を設定する。dispatch loop中のS-modeでは
    // trap時にSIEが落ちるため、この後に再び立つことはない。
    const SIE_STIE: usize = 1 << 5;
    const SIE_SEIE: usize = 1 << 9;
    // Safety: S-modeで`sstatus`、`stvec`、`sie`を書く。
    unsafe {
        let sstatus = arch::riscv64::csr::read_sstatus();
        arch::riscv64::csr::write_sstatus(sstatus & !SSTATUS_SIE);
        arch::riscv64::csr::write_stvec(__user_trap_entry as *const () as usize);
        // timer割り込みに加えてexternal割り込みもU-mode実行窓へ配送する。
        // 届いたIRQは`handle_user_trap`のExternal分岐がclaimする。software
        // 割り込みは、idleで眠るこのhartを別のhartがIPIで起こすために許可する。
        let sie = arch::riscv64::csr::read_sie();
        arch::riscv64::csr::write_sie(sie | SIE_STIE | SIE_SEIE | crate::smp::SOFTWARE_INTERRUPT);
        USER_STDIN_STAGING = StdinStaging::new();
    }

    // boot中に積み上がったtick債務を精算する。S-mode側を遮断したためSTIPは
    // pendingのまま残り得て、そのままU-modeへ落ちると最初のprocessがほぼ
    // 進まずpreemptされる。ここでdeadlineを張り直し、最初のdispatchへ
    // 満タンのquantumを渡す。
    if let Err(error) = time::handle_interrupt() {
        fatal_payload_error(format_args!("MiniOS payload: timer, {error:?}\r\n"));
    }

    // network stackはここでprobeする。lazyにすると最初の`socket`呼び出しに
    // device initのコストが乗り、そのprocessのquantumを使い切って途中で
    // preemptされ得る。deviceが無ければ失敗を捨て、`socket`側のlazy probe
    // がそのまま再試行する。
    // Safety: dispatch前で借用は残っていない。
    unsafe {
        init_net_stack();
    }

    // Ready frameを最後のplain text出力の後に送り、以降のUARTをcontrol frame
    // へ限定する。
    control::send_ready();
    for process in table.iter() {
        crate::println!(
            "MiniOS sched: spawned pid={} name={}",
            process.pid(),
            process.name()
        );
    }

    let mut scheduler = Scheduler {
        table,
        memory: memory as *mut IdentityFrameStore,
        kernel_root,
        kernel_satp,
        multi,
        sink: control::UartControlSink,
        switches: 0,
        failed: 0,
        last_code: 0,
        running: 0,
        max_running: 0,
    };
    let scheduler_ptr = &raw mut scheduler;
    // Safety: fd失効の走査と`spawn`のplan参照はdispatchのtrap窓からのみ
    // 行われ、loop終了時にnullへ戻す。tableは戻らないこの関数のframeにある。
    unsafe {
        set_process_table(&raw mut (*scheduler_ptr).table);
        set_kernel_map_plan(plan);
    }
    SCHEDULER.store(scheduler_ptr, Ordering::Release);

    // 最初のdispatchまでBKLを持ったままsecondary hartを起こす。secondaryは
    // boot hartが最初のprocessをU-modeへ送り出してから、BKLを待った順に
    // 次のprocessを選ぶ。`-smp 1`ではSBIが存在しないhartとして拒み、
    // boot hartだけで回す。
    crate::smp::lock();
    let harts = 1 + crate::smp::start_all(hart::current().hart_id(), secondary_main);
    // Safety: BKLを持ち、`scheduler_ptr`はこのframeの生きた状態を指す。
    unsafe { schedule(scheduler_ptr) };

    // tableが空になり、BKLを持ったまま戻った。secondary hartはloopを抜けて
    // 眠るかBKLを待っており、共有状態へは触れない。
    // Safety: BKLを持っている。
    let scheduler = unsafe { &mut *scheduler_ptr };
    // guestが開いたstorage sessionとnetwork stackを閉じ、queue/rx frameを
    // poolへ返す。全processが終了済みでhandlerからの借用は残っていない。
    unsafe {
        set_process_table(core::ptr::null_mut());
        set_kernel_map_plan(core::ptr::null());
        close_file_storage();
        close_net_stack();
    }

    #[cfg(feature = "qemu-test-irq-uart")]
    {
        // UART受信byteがPLIC claim経由で観測されたことのmarker。評価点を
        // 終了時に置くのは、入力がreaderのblock前にstagingへ届いたrunでは
        // blocked-loop自体に入らず評価がskipされるため。byte供給経路は全て
        // claim-firstなので、受信があればclaimは必ず観測される。
        if crate::drivers::plic::uart_irq_claims() > 0 {
            crate::println!("[MINIOS_TEST] irq-uart: ok");
        }
    }
    #[cfg(feature = "qemu-test-irq-blk")]
    {
        // disk I/Oの完了がpollingではなくPLIC claim経由だったことの観測
        // marker。used-buffer割り込みが一度もclaimされなければmarkerを出さず、
        // test側のtimeoutで検出する。
        if crate::drivers::plic::virtio_irq_claims() > 0 {
            crate::println!("[MINIOS_TEST] irq-blk: ok");
        }
    }
    #[cfg(feature = "qemu-test-smp-sched")]
    {
        // 起こした全hartが同時にprocessを実行した（`__run_user`中のhartが
        // hart数に達した）ことと、どのhartもdispatchしたことの観測marker。
        // dispatchの回数は、slotの順にcommaで区切って出す。
        let started = &hart::all()[..harts];
        let parallel = scheduler.max_running;
        let verdict = if harts >= 2
            && parallel == harts
            && started.iter().all(|local| local.dispatches() > 0)
        {
            "ok"
        } else {
            "failed"
        };
        crate::println!(
            "[MINIOS_TEST] smp-sched: {verdict} harts={harts} parallel={parallel} dispatches={}",
            DispatchCounts(started)
        );
    }
    #[cfg(feature = "qemu-test-smp-wake")]
    {
        // idleで眠っていたhartが、仕事を見つけた別のhartのIPIで、次の
        // tickより先に起きたことの観測marker。tickでしか起きない実装では
        // 0のままになる。
        let wakes = crate::smp::ipi_wakes();
        if harts >= 2 && wakes > 0 {
            crate::println!("[MINIOS_TEST] smp-wake: ok harts={harts} ipi_wakes={wakes}");
        } else {
            crate::println!("[MINIOS_TEST] smp-wake: failed harts={harts} ipi_wakes={wakes}");
        }
    }
    #[cfg(feature = "qemu-test-smp-kill")]
    {
        // 別のhartで計算を続けていたprocessへのkillが、次のtickを待たずに
        // IPIで届いたことの観測marker。IPIを送らない実装では、killされた
        // processはtickでしかkernelへ戻らず、0のままになる。
        let kicks = crate::smp::kill_kicks();
        if harts >= 2 && kicks > 0 {
            crate::println!("[MINIOS_TEST] smp-kill: ok harts={harts} kicks={kicks}");
        } else {
            crate::println!("[MINIOS_TEST] smp-kill: failed harts={harts} kicks={kicks}");
        }
    }
    #[cfg(not(any(
        feature = "qemu-test-smp-sched",
        feature = "qemu-test-smp-wake",
        feature = "qemu-test-smp-kill"
    )))]
    let _ = harts;
    let after = frames.stats();
    if after != before {
        fatal_payload_error(format_args!(
            "MiniOS payload: recovery, allocator expected={before:?} actual={after:?}\r\n"
        ));
    }
    if scheduler.failed > 0 {
        fatal_payload_error(format_args!(
            "MiniOS payload: failed processes={}\r\n",
            scheduler.failed
        ));
    }
    if multi {
        crate::println!(
            "\r\nMiniOS payload: ok processes={image_count} switches={}",
            scheduler.switches
        );
    } else {
        crate::println!("\r\nMiniOS payload: ok code={}", scheduler.last_code);
    }
    successful_payload_shutdown()
}

/// smp-sched検査のmarkerで、各hartのdispatch回数をslotの順にcommaで区切って書く。
#[cfg(feature = "qemu-test-smp-sched")]
struct DispatchCounts<'a>(&'a [hart::HartLocal]);

#[cfg(feature = "qemu-test-smp-sched")]
impl core::fmt::Display for DispatchCounts<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for (index, local) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str(",")?;
            }
            write!(formatter, "{}", local.dispatches())?;
        }
        Ok(())
    }
}

/// secondary hartのentry。`smp::start_all`のstubが専用stackを立ててから入る。
/// kernel address spaceとtrap入口を整え、boot hartと同じdispatch loopを回す。
/// tableが空になったら割り込みを止めて眠り、boot hartのshutdownを待つ。
#[cfg(target_arch = "riscv64")]
extern "C" fn secondary_main(hart_id: usize) -> ! {
    hart::init_secondary(hart_id);
    const SIE_STIE: usize = 1 << 5;
    // Safety: HSMが起こした直後のS-modeで、このhartだけのCSRを書く。
    // sscratch=0はS-mode実行中を示し、S-modeのtrapをuser trap入口の
    // kernel trap経路へ送る。sstatus.SIEはHSMの規約で0のままであり、
    // U-mode実行窓のtimer割り込みと、idleを起こすIPIだけを許可する。
    unsafe {
        core::arch::asm!("csrw sscratch, zero", options(nomem, nostack));
        arch::riscv64::csr::write_stvec(__user_trap_entry as *const () as usize);
        arch::riscv64::csr::write_sie(SIE_STIE | crate::smp::SOFTWARE_INTERRUPT);
    }
    crate::smp::lock();
    let scheduler = SCHEDULER.load(Ordering::Acquire);
    // Safety: boot hartが`hart_start`の前に公開した、payloadの終わりまで
    // 生きる状態であり、BKLを持っている。kernel spaceはこのhartのstack、
    // kernel text、trap入口、MMIO窓をidentityでmapしている。
    unsafe { arch::riscv64::csr::activate_sv39((*scheduler).kernel_root) };
    if let Err(error) = time::start_secondary() {
        fatal_payload_error(format_args!(
            "MiniOS payload: secondary timer, {error:?}\r\n"
        ));
    }
    // Safety: BKLを持ち、`scheduler`は生きた状態を指す。
    unsafe { schedule(scheduler) };
    crate::smp::unlock();
    // Safety: 割り込みの許可を全て落とし、`wfi`が二度と起きないようにする。
    unsafe { arch::riscv64::csr::write_sie(0) };
    loop {
        // Safety: `sie`が0なので、このhartはshutdownまで眠り続ける。
        unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
    }
}

/// BKLを持って呼び、tableが空になるまでprocessを選んで実行する。boot hartと
/// secondary hartの両方がこのloopを回す。tableが空になると、BKLを持ったまま
/// 戻る。
///
/// # Safety
/// 呼び出したhartがBKLを持ち、`scheduler`が生きた`Scheduler`を指すこと。
#[cfg(target_arch = "riscv64")]
unsafe fn schedule(scheduler: *mut Scheduler) {
    let mut frames = GlobalFrames;
    loop {
        // Safety: BKLを持つ間だけ参照を作り、`dispatch`は手放す前に捨てる。
        let state = unsafe { &mut *scheduler };
        // stdinへbyteが届いていればblocked processを選対象へ戻す。
        // virtioのused-buffer割り込みも同様に、`BlockedOnIo`で寝ている
        // processを起こすedgeを消費する。
        if console::stdin_pending() || crate::drivers::plic::take_blk_io_notified() {
            state.table.wake_all_blocked();
        }
        // deadlineに達したsleep中processを選対象へ戻す。
        state.table.wake_sleepers(time::ticks());
        // `kill`がmarkしたprocessをdispatchの外で回収する。trap窓は対象を
        // 別のhartが実行中であり得るため`Killed`のmarkだけを残し、終了code
        // `EXIT_CODE_KILLED`の台帳記録・frame送信・waiter起床・resource回収を
        // ここへ委ねる。実行中のprocessは、そのhartが戻ってから回収する。
        let killed = state
            .table
            .killed_pids()
            .collect::<alloc::vec::Vec<usize>>();
        for killed_pid in killed {
            complete_process(
                &mut state.table,
                killed_pid,
                Some(minios_abi::syscall::EXIT_CODE_KILLED),
                state.multi,
                &mut state.sink,
                &mut frames,
                state.memory,
            );
        }
        if state.table.is_empty() {
            return;
        }
        let Some(pid) = state.table.pick_next() else {
            // stdin・device・timerのどれも起床源にならないなら、残りは
            // pid待ちかpipe待ちの閉路であり、`wfi`で待っても状態は変わらない。
            // 別のhartが実行中のprocessはRunnableなので、閉路には数えない。
            if state.table.deadlocked() {
                fatal_payload_error(format_args!(
                    "MiniOS payload: deadlock: processes={} blocked on pid or pipe with no wake source\r\n",
                    state.table.len()
                ));
            }
            idle();
            continue;
        };
        // Safety: BKLを持ち、`pid`はいま選んだlive processである。
        unsafe { dispatch(scheduler, pid, &mut frames) };
    }
}

/// `pid`をこのhartで1 quantum実行し、戻った理由に応じて後始末する。
/// `__run_user`の間だけBKLを手放し、handlerが`ReturnToKernel`で持ったまま
/// 戻ったlockで後始末を続ける。
///
/// # Safety
/// 呼び出したhartがBKLを持ち、`pid`が実行中でないrunnable processであること。
#[cfg(target_arch = "riscv64")]
unsafe fn dispatch(scheduler: *mut Scheduler, pid: usize, frames: &mut GlobalFrames) {
    let hart = hart::current();
    let (context, user_satp, kernel_satp, kernel_stack_top) = {
        // Safety: BKLを持つ。この参照は`__run_user`の前に捨てる。
        let state = unsafe { &mut *scheduler };
        let memory = state.memory;
        let kernel_satp = state.kernel_satp;
        if hart.record_dispatch(pid) {
            state.switches += 1;
        }
        state.running += 1;
        state.max_running = state.max_running.max(state.running);
        let process = state.table.get_mut(pid).expect("picked pid is live");
        // 戻るまで他のhartの`pick_next`が選ばず、killされても回収を待たせる。
        process.set_on_cpu(true);
        hart.set_user_image(
            process.address_space() as *const _ as usize,
            memory as usize,
        );
        hart.reset_outcome();
        // Safety: このhartのhandlerだけがdispatch中に読む値であり、kernelへ
        // 戻るたびに消す。processは`on_cpu`の間このhartだけが実行し、
        // `Box`の確保先はtableの詰め直しで動かない。
        unsafe { set_current_process(process) };
        let entry = (
            process.context_ptr(),
            process.user_satp(),
            kernel_satp,
            process.kernel_stack_top(),
        );
        // このhartが選んだ後も仕事が残り、idleで眠るhartがあれば、その一つを
        // IPIで起こして拾わせる。起きたhartも選んだ後にここを通るため、
        // 仕事が残る限り次のidleのhartへ起床がつながる。
        crate::smp::wake_idle_hart(|| state.table.has_waiting_work(time::ticks()));
        entry
    };
    time::start_quantum();
    crate::smp::unlock();
    // Safety: processがuser address space・連続した専用kernel stack・保存済み
    // contextを所有する。assemblyはkernel satpとこのhartのstackを復元して戻る。
    let exit = unsafe { run_user(context, user_satp, kernel_satp, kernel_stack_top) };
    // handlerは`ReturnToKernel`でBKLを持ったまま戻る。
    // Safety: BKLを持つ。
    let state = unsafe { &mut *scheduler };
    state.running -= 1;
    let process = state
        .table
        .get_mut(pid)
        .expect("a running process stays in the table");
    // Safety: `ReturnToKernel`の時点でこのprocessのtrap frame slotに
    // 中断contextが書き込まれている。
    unsafe {
        process.reload_context();
        set_current_process(core::ptr::null_mut());
    }
    hart.clear_user_image();
    process.set_on_cpu(false);
    match (exit, hart.outcome()) {
        (RunExit::ReturnToKernel, USER_RUN_OUTCOME_PREEMPTED) => {}
        (RunExit::ReturnToKernel, USER_RUN_OUTCOME_BLOCKED) => {
            process.block_on_stdin();
        }
        (RunExit::ReturnToKernel, USER_RUN_OUTCOME_EXEC) => {
            // kernel satpへ戻ったため旧imageのpage tableはinactive。
            // `reload_context`はtrap slotの新初期contextを拾い済みで、
            // processはrunnableのまま残り、次のdispatchで新imageを走る。
            // 解放失敗はreclaimと同じく一回だけ再試行する。
            if let Some(retired) = process.take_retired_image()
                && let Err(error) = retired.destroy(frames)
            {
                let (_, image) = error.into_parts();
                if image.destroy(frames).is_err() {
                    fatal_payload_error(format_args!(
                        "MiniOS payload: exec reclaim pid={pid} failed\r\n"
                    ));
                }
            }
        }
        (RunExit::ReturnToKernel, USER_RUN_OUTCOME_EXIT) => {
            let code = hart.exit_code() as u32;
            state.last_code = code;
            complete_process(
                &mut state.table,
                pid,
                Some(code),
                state.multi,
                &mut state.sink,
                frames,
                state.memory,
            );
        }
        (RunExit::ReturnToKernel, USER_RUN_OUTCOME_FATAL_TRAP) => {
            let (scause, stval) = hart.fatal();
            if state.multi {
                // 故障したタスクだけを終了し、待っているタスクへstatusを渡す。
                crate::println!(
                    "MiniOS sched: fault pid={pid} code={USER_FAULT_EXIT_CODE} scause={scause:#018x} stval={stval:#018x}"
                );
                complete_process(
                    &mut state.table,
                    pid,
                    Some(USER_FAULT_EXIT_CODE),
                    state.multi,
                    &mut state.sink,
                    frames,
                    state.memory,
                );
            } else {
                // 既存の単一image契約ではGuestErrorと異常shutdownを維持する。
                state.failed += 1;
                crate::console::emergency_print(format_args!(
                    "MiniOS user trap: scause={scause:#018x} stval={stval:#018x}\r\n"
                ));
                complete_process(
                    &mut state.table,
                    pid,
                    None,
                    state.multi,
                    &mut state.sink,
                    frames,
                    state.memory,
                );
            }
        }
        (
            RunExit::ReturnToKernel,
            USER_RUN_OUTCOME_SINK_FAILURE | USER_RUN_OUTCOME_SOURCE_FAILURE,
        ) => {
            state.failed += 1;
            complete_process(
                &mut state.table,
                pid,
                None,
                state.multi,
                &mut state.sink,
                frames,
                state.memory,
            );
        }
        // `ReturnToKernel`以外の戻りや、handlerがoutcomeを記録しないまま
        // 戻った場合は実装不変条件の破綻であり、静かに続行しない。
        _ => fatal_payload_error(format_args!(
            "MiniOS payload: internal, exit={exit:?} outcome={}\r\n",
            hart.outcome()
        )),
    }
}

/// 選べるprocessがないとき、BKLを手放して`wfi`で一度眠り、取り直して戻る。
/// 起床の理由は問わず、呼び出し元のloopが先頭でtableを見直す。
///
/// dispatch loopはS-mode割り込みを遮断したまま回るため、timer割り込みは
/// trapせず`sip.STIP`がpendingになるだけでtickは進まない。external割り込みも
/// 同様にSEIPへ積まれ、loop先頭の`console::stdin_pending`がclaimする。
/// `wfi`はsstatus.SIEに依らずsieで許可されたpending割り込みで起床するため、
/// UART受信（boot hartだけ）、別のhartのIPI、次のtickのどれかで必ず戻る。
/// 別のhartは、どのhartも手を付けていない仕事を見つけるとIPIを送るため、
/// 次のtickを待たずに起きる。
///
/// 起床源がpendingのまま残っても、眠る前に必ずBKLを手放す。stdinのbyteを
/// 別のhartで実行中のprocessが読むまで待つ間、lockを持ったまま回り続けると、
/// そのprocessのtrapがlockを取れずに止まってしまう。
#[cfg(target_arch = "riscv64")]
fn idle() {
    crate::smp::enter_idle();
    crate::smp::unlock();
    // Safety: STIEとSSIE（boot hartはSEIEも）を立てた`wfi`であり、timer、
    // 別のhartのIPI、externalのいずれかのpending割り込みが起床させる。
    // PLIC未初期化のmachineではexternalは起床源にならない。
    unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
    crate::smp::lock();
    crate::smp::leave_idle();
    if time::interrupt_pending()
        && let Err(error) = time::handle_interrupt()
    {
        fatal_payload_error(format_args!("MiniOS payload: timer, {error:?}\r\n"));
    }
}

#[cfg(target_arch = "riscv64")]
fn successful_payload_shutdown() -> ! {
    arch::riscv64::sbi::system_reset(
        arch::riscv64::sbi::ResetType::Shutdown,
        arch::riscv64::sbi::ResetReason::NoReason,
    )
}
