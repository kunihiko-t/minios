//! `ProcessTable`のscheduling・exit ledger・`waitpid`・`kill`・pid採番のtest。

use super::*;

// Catches round-robin order drifting: picks must cycle over live slots and
// resume after the last dispatched pid rather than restarting at slot 0.
#[test]
fn table_cycles_over_live_slots() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    let p0 = fixture.spawn("p0");
    let p1 = fixture.spawn("p1");
    let p2 = fixture.spawn("p2");
    assert_eq!(table.insert(p0).expect("insert p0"), 0);
    assert_eq!(table.insert(p1).expect("insert p1"), 1);
    assert_eq!(table.insert(p2).expect("insert p2"), 2);

    let sequence: Vec<usize> = (0..7).map(|_| table.pick_next().unwrap()).collect();
    assert_eq!(sequence, [0, 1, 2, 0, 1, 2, 0]);

    // slot 1を除くと順序は0,2,0,2…へ縮む。
    let mut removed = table.take(1).expect("slot 1 is live");
    removed
        .reclaim(&mut fixture.frames)
        .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));

    let sequence: Vec<usize> = (0..4).map(|_| table.pick_next().unwrap()).collect();
    assert_eq!(sequence, [2, 0, 2, 0]);
    assert_eq!(table.len(), 2);
}

// Catches the table accepting more processes than the manifest limit or
// losing the rejected process's ownership on overflow.
#[test]
fn table_rejects_overflow_and_returns_process() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    for index in 0..MAX_PROCS {
        let process = fixture.spawn("slot");
        assert_eq!(table.insert(process).expect("insert process"), index);
    }
    assert_eq!(table.len(), MAX_PROCS);

    let extra = fixture.spawn("extra");
    let extra_address = &raw const *extra;
    let mut rejected = table
        .insert(extra)
        .expect_err("table must reject a fifth process");
    assert_eq!(&raw const *rejected, extra_address);
    rejected
        .reclaim(&mut fixture.frames)
        .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));
}

// Catches the table copying a process body on insert or take: the Box
// from spawn must stay at one heap address until take hands it back, or
// every debug-build frame on the spawn path grows by the 1 KiB body.
#[test]
fn insert_and_take_keep_the_spawned_box_in_place() {
    let mut fixture = SpawnFixture::new();
    let baseline = fixture.baseline();
    let mut table = ProcessTable::new();

    let process = fixture.spawn("boxed");
    let address = &raw const *process;
    let pid = table.insert(process).expect("insert boxed");
    assert_eq!(
        table.get(pid).map(|process| &raw const *process),
        Some(address)
    );
    assert_eq!(
        table.get_mut(pid).map(|process| &raw const *process),
        Some(address)
    );

    let mut taken = table.take(pid).expect("boxed is live");
    assert_eq!(&raw const *taken, address);
    assert_eq!(taken.pid(), pid);
    taken
        .reclaim(&mut fixture.frames)
        .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));
    assert_eq!(fixture.frames.stats(), baseline);
}

// Catches the scheduler running a process after its slot was taken, or
// spinning forever once every process has exited.
#[test]
fn table_reports_empty_after_all_exit() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    let p0 = fixture.spawn("p0");
    let p1 = fixture.spawn("p1");
    table.insert(p0).expect("insert p0");
    table.insert(p1).expect("insert p1");

    for pid in [0, 1] {
        let mut process = table.take(pid).expect("slot is live");
        process
            .reclaim(&mut fixture.frames)
            .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));
    }

    assert!(table.is_empty());
    assert_eq!(table.pick_next(), None);
}

// Catches the scheduler dispatching a stdin-blocked process, or failing
// to wake it when input arrives: blocked slots must be skipped by
// pick_next, and wake_all_blocked must return them to the rotation.
#[test]
fn blocked_slots_are_skipped_and_woken() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    let p0 = fixture.spawn("p0");
    let p1 = fixture.spawn("p1");
    table.insert(p0).expect("insert p0");
    table.insert(p1).expect("insert p1");

    table.get_mut(0).expect("slot 0 is live").block_on_stdin();

    let sequence: Vec<usize> = (0..3).map(|_| table.pick_next().unwrap()).collect();
    assert_eq!(sequence, [1, 1, 1]);

    table.wake_all_blocked();
    let sequence: Vec<usize> = (0..4).map(|_| table.pick_next().unwrap()).collect();
    assert_eq!(sequence, [0, 1, 0, 1]);
}

// Catches a sleeper waking early: wake_sleepers must release it only
// once the tick reaches its deadline, and stdin's wake_all_blocked must
// leave it asleep because the syscall already returned 0.
#[test]
fn sleepers_wake_only_at_their_deadline() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    table.insert(fixture.spawn("p0")).expect("insert p0");
    table.insert(fixture.spawn("p1")).expect("insert p1");

    table.get_mut(0).expect("slot 0 is live").block_until(5);
    table.wake_all_blocked();
    table.wake_sleepers(4);
    assert_eq!(table.pick_next(), Some(1));
    assert_eq!(table.pick_next(), Some(1));

    table.wake_sleepers(5);
    assert_eq!(table.pick_next(), Some(0));
}

// Catches treating a pid/pipe-only idle as waitable, or treating an
// empty table or a pending Killed slot as a deadlock: only stdin,
// device I/O, and timer sleepers can produce progress from outside,
// and the run loop collects Killed slots before the next pick.
#[test]
fn deadlock_is_only_reported_without_a_wake_source() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    table.insert(fixture.spawn("p0")).expect("insert p0");
    table.insert(fixture.spawn("p1")).expect("insert p1");

    table.get_mut(0).expect("slot 0 is live").block_on_pipe(0);
    table.get_mut(1).expect("slot 1 is live").block_on_pid(0);
    assert!(table.deadlocked());

    table.get_mut(1).expect("slot 1 is live").block_until(5);
    assert!(!table.deadlocked());

    // block_on_stdinはrunnableからだけ遷移するため、いったん起こす。
    let p1 = table.get_mut(1).expect("slot 1 is live");
    p1.wake();
    p1.block_on_stdin();
    assert!(!table.deadlocked());

    table.get_mut(1).expect("slot 1 is live").block_on_io();
    assert!(!table.deadlocked());

    // Killedはrun loopが回収する待ちであり、deadlockではない。
    table.get_mut(1).expect("slot 1 is live").mark_killed();
    assert!(!table.deadlocked());

    assert!(!ProcessTable::new().deadlocked());
}

// Catches the all-blocked case collapsing into an empty-table verdict:
// with live but blocked slots the table must stay non-empty so the
// scheduler can distinguish "wait for stdin" from "all exited".
#[test]
fn all_blocked_slots_still_report_live() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    let p0 = fixture.spawn("p0");
    table.insert(p0).expect("insert p0");
    table.get_mut(0).expect("slot 0 is live").block_on_stdin();

    assert_eq!(table.pick_next(), None);
    assert!(!table.is_empty());
}

// Catches the exit ledger losing a status or letting one be reaped
// twice: record_exit must make exactly one take_exit succeed per exit,
// and unknown or already-reaped pids must come back empty.
#[test]
fn exit_ledger_records_and_reaps_each_status_once() {
    let mut table = ProcessTable::new();

    table.record_exit(7, 42);
    table.record_exit(8, 3);

    assert_eq!(table.take_exit(7), Some(42));
    assert_eq!(table.take_exit(7), None);
    assert_eq!(table.take_exit(9), None);
    assert_eq!(table.take_exit(8), Some(3));
}

// Catches the ledger growing without bound or evicting the wrong entry:
// past MAX_PROCS records the oldest status must be dropped so a waiter
// on it sees ECHILD, while newer statuses stay reapable.
#[test]
fn exit_ledger_is_bounded_and_drops_the_oldest() {
    let mut table = ProcessTable::new();

    for index in 0..MAX_PROCS + 1 {
        table.record_exit(index, index as u32);
    }

    assert_eq!(table.take_exit(0), None);
    assert_eq!(table.take_exit(MAX_PROCS), Some(MAX_PROCS as u32));
}

// Catches waitpid blocking the caller before checking the target, or
// failing to skip a pid-blocked slot: block_waitpid must mark the
// caller BlockedOnPid only for a live, distinct target, pick_next
// must skip it, and a stale block_on_stdin must not clobber the wait.
#[test]
fn waitpid_blocks_the_caller_and_survives_stdin_wakeup() {
    use minios_abi::syscall::ECHILD;

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    let p0 = fixture.spawn("parent");
    let p1 = fixture.spawn("child");
    table.insert(p0).expect("insert parent");
    table.insert(p1).expect("insert child");

    table.block_waitpid(0, 1).expect("live child must block");
    assert_eq!(table.get(0).unwrap().waiting_on(), Some(1));
    assert_eq!(table.pick_next(), Some(1));

    // dispatchが`Blocked`を返した後にrun loopが呼ぶblock_on_stdinは、
    // controlが先にmarkしたpid待ちをstdin待ちへ書き換えてはならない。
    table.get_mut(0).unwrap().block_on_stdin();
    assert_eq!(table.get(0).unwrap().waiting_on(), Some(1));

    // stdin到着の疑似wakeはpid待ちも一度runnableへ戻すが、再実行された
    // waitpidがlive targetを見て再びBlockedOnPidへmarkするため許容する。
    table.wake_all_blocked();
    assert!(table.get(0).unwrap().is_runnable());
    table.block_waitpid(0, 1).expect("retry must re-block");
    assert_eq!(table.get(0).unwrap().waiting_on(), Some(1));

    // 自分自身や存在しないpidへのwaitはblockせずECHILDを返す。
    assert_eq!(table.block_waitpid(0, 0), Err(ECHILD));
    assert_eq!(table.block_waitpid(0, 99), Err(ECHILD));
    assert_eq!(table.get(0).unwrap().waiting_on(), Some(1));
}

// Catches kill taking the slot out inside the trap window (invalidating
// a hart's current_process pointer) or leaving it pickable: mark_killed must
// only flag the victim, keep it in the table for the run loop to drain,
// and reject self-kills and unknown pids.
#[test]
fn kill_marks_the_victim_and_reports_errno_rules() {
    use minios_abi::syscall::{ECHILD, EINVAL};

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    table
        .insert(fixture.spawn("killer"))
        .expect("insert killer");
    table
        .insert(fixture.spawn("victim"))
        .expect("insert victim");

    // 自分自身はEINVAL（exitの役目）、不在pidはECHILD。
    assert_eq!(table.mark_killed(0, 0), Err(EINVAL));
    assert_eq!(table.mark_killed(0, 99), Err(ECHILD));

    // 受理されたkillはmarkだけを残し、対象はtableに残る。
    assert_eq!(table.mark_killed(0, 1), Ok(()));
    assert!(table.get(1).unwrap().is_killed());
    // 回収前の再killは冪等に成功する。
    assert_eq!(table.mark_killed(0, 1), Ok(()));
    assert!(table.get(1).is_some());

    // killed processはpick対象外で、run loopはkilled_pidsで回収対象を得る。
    assert_eq!(table.killed_pids().collect::<Vec<_>>(), [1]);
    assert_eq!(table.pick_next(), Some(0));
}

// Catches a blocked victim surviving its kill: any wait state must yield
// to Killed so stdin/pid/pipe/timer waiters can all be terminated.
#[test]
fn kill_terminates_blocked_processes() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    table
        .insert(fixture.spawn("killer"))
        .expect("insert killer");
    table
        .insert(fixture.spawn("reader"))
        .expect("insert reader");
    table
        .insert(fixture.spawn("waiter"))
        .expect("insert waiter");

    table.get_mut(1).unwrap().block_on_stdin();
    table.get_mut(2).unwrap().block_until(100);

    assert_eq!(table.mark_killed(0, 1), Ok(()));
    assert_eq!(table.mark_killed(0, 2), Ok(()));
    assert_eq!(table.killed_pids().count(), 2);
    assert_eq!(table.pick_next(), Some(0));

    // stdin到着やsleep deadlineが重なってもKilledは起きない。
    table.wake_all_blocked();
    table.wake_sleepers(100);
    assert_eq!(table.killed_pids().count(), 2);
    assert_eq!(table.pick_next(), Some(0));
}

// Catches `ps` listing processes out of pid order, skipping a slot or
// reporting a stale state: summaries must follow the table in pid order,
// carry each process's current state as its ABI code, and end after the
// last live process — also after an earlier process was taken.
#[test]
fn summaries_list_live_processes_in_pid_order_with_abi_states() {
    use minios_abi::syscall::{PROC_STATE_KILLED, PROC_STATE_RUNNABLE, PROC_STATE_WAITING};

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    for name in ["sh", "sleep", "ps"] {
        table.insert(fixture.spawn(name)).expect("insert process");
    }
    table.get_mut(0).unwrap().block_on_pid(2);
    table.mark_killed(0, 1).expect("kill sleep");
    let listed = |table: &ProcessTable| {
        (0..)
            .map_while(|index| table.summary_at(index))
            .map(|(pid, state, name)| (pid, state.abi_code(), String::from(name)))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        listed(&table),
        [
            (0, PROC_STATE_WAITING, String::from("sh")),
            (1, PROC_STATE_KILLED, String::from("sleep")),
            (2, PROC_STATE_RUNNABLE, String::from("ps")),
        ]
    );
    let mut taken = table.take(1).expect("take sleep");
    taken
        .reclaim(&mut fixture.frames)
        .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));
    assert_eq!(
        listed(&table)
            .into_iter()
            .map(|(pid, _, _)| pid)
            .collect::<Vec<_>>(),
        [0, 2]
    );
}

// Catches a killed waiter being resurrected by peer exit or pipe events:
// wake_on_exit and wake_pipe_waiters match only the live BlockedOn*
// variants, so a Killed process must stay Killed and reach the drain.
#[test]
fn killed_waiters_are_not_revived_by_exit_or_pipe_wakes() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    table
        .insert(fixture.spawn("killer"))
        .expect("insert killer");
    table
        .insert(fixture.spawn("pid_waiter"))
        .expect("insert pid waiter");
    table
        .insert(fixture.spawn("pipe_waiter"))
        .expect("insert pipe waiter");

    table.get_mut(1).unwrap().block_on_pid(9);
    table.get_mut(2).unwrap().block_on_pipe(7);
    table.mark_killed(0, 1).expect("kill pid waiter");
    table.mark_killed(0, 2).expect("kill pipe waiter");

    // 待っていた条件が成立してもKilledは起きない。
    table.wake_on_exit(9);
    table.wake_pipe_waiters(7);
    assert_eq!(table.killed_pids().count(), 2);
    assert_eq!(table.pick_next(), Some(0));
}

// Catches a waiter never being released: when the target exits,
// wake_on_exit must return every BlockedOnPid waiter to the rotation.
#[test]
fn waiters_wake_when_the_target_exits() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    for name in ["w0", "w1", "child"] {
        let process = fixture.spawn(name);
        table.insert(process).expect("insert");
    }
    table.block_waitpid(0, 2).expect("live child must block");
    table.block_waitpid(1, 2).expect("live child must block");
    assert_eq!(table.pick_next(), Some(2));

    table.wake_on_exit(2);
    let sequence: Vec<usize> = (0..3).map(|_| table.pick_next().unwrap()).collect();
    assert_eq!(sequence, [0, 1, 2]);
}

// Catches a wait cycle deadlocking the whole table: if following the
// target's wait chain returns to the caller, block_waitpid must reject
// with EINVAL and leave the caller runnable instead of blocking forever.
#[test]
fn waitpid_rejects_wait_cycles() {
    use minios_abi::syscall::EINVAL;

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    for name in ["a", "b", "c"] {
        let process = fixture.spawn(name);
        table.insert(process).expect("insert");
    }
    table.block_waitpid(0, 1).expect("a waits b");
    table.block_waitpid(1, 2).expect("b waits c");

    assert_eq!(table.block_waitpid(2, 0), Err(EINVAL));
    assert!(table.get(2).unwrap().is_runnable());
    assert_eq!(table.block_waitpid(2, 1), Err(EINVAL));
    assert!(table.get(2).unwrap().is_runnable());
}

// Catches pid reuse sneaking back in: a process inserted after another
// exited must get a fresh monotonic pid, so an exit frame's pid can
// never name a different live process.
#[test]
fn insert_assigns_fresh_monotonic_pids() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    let p0 = fixture.spawn("mono-a");
    let p1 = fixture.spawn("mono-b");
    assert_eq!(table.insert(p0).expect("insert p0"), 0);
    assert_eq!(table.insert(p1).expect("insert p1"), 1);
    assert_eq!(table.get(0).expect("p0 is live").pid(), 0);

    let mut exited = table.take(0).expect("pid 0 is live");
    exited
        .reclaim(&mut fixture.frames)
        .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));

    let p2 = fixture.spawn("mono-c");
    let pid = table.insert(p2).expect("insert p2");
    assert_eq!(pid, 2);
    assert_eq!(table.get(2).expect("p2 is live").pid(), 2);
    assert!(table.get(0).is_none());
}

// Catches the drain path skipping live processes: take_oldest must pop
// the earliest-spawned process each time until the table is empty.
#[test]
fn take_oldest_drains_in_spawn_order() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    for name in ["d0", "d1", "d2"] {
        let process = fixture.spawn(name);
        table.insert(process).expect("insert process");
    }

    for expected_pid in 0..3usize {
        let mut process = table.take_oldest().expect("process must be live");
        assert_eq!(process.pid(), expected_pid);
        process
            .reclaim(&mut fixture.frames)
            .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));
    }
    assert!(table.take_oldest().is_none());
    assert!(table.is_empty());
}

// Catches live processes moving while the table fills: the scheduler
// keeps a raw pointer to the dispatched process across a syscall that may
// itself insert a spawned process, so filling the table must not move
// existing entries.
#[test]
fn table_fill_never_moves_live_processes() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let mut pointers = Vec::new();

    for index in 0..MAX_PROCS {
        let name = ["fill-", "0123456789abcdef".get(index..index + 1).unwrap()].concat();
        let process = fixture.spawn(Box::leak(name.into_boxed_str()));
        table.insert(process).expect("insert process");
        pointers.push(table.get(index).expect("process is live") as *const Process);
    }

    for (pid, pointer) in pointers.iter().enumerate() {
        let process = table.get(pid).expect("process is live");
        assert_eq!(process as *const Process, *pointer);
    }
}

// Catches taking one process moving the others: a hart keeps a raw pointer
// to the process it dispatched while another hart reaps an older process,
// so removing an earlier slot must leave every remaining process in place.
#[test]
fn taking_a_process_keeps_the_others_in_place() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    for name in ["p0", "p1", "p2"] {
        table.insert(fixture.spawn(name)).expect("insert process");
    }
    let p1 = table.get(1).expect("p1 is live") as *const Process;
    let p2 = table.get(2).expect("p2 is live") as *const Process;

    let mut taken = table.take(0).expect("p0 is live");
    taken
        .reclaim(&mut fixture.frames)
        .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));

    assert_eq!(table.get(1).expect("p1 stays") as *const Process, p1);
    assert_eq!(table.get(2).expect("p2 stays") as *const Process, p2);
    // Safety: p1とp2はtableに残っており、`Box`の確保先は動かない。
    assert_eq!(unsafe { (*p1).pid() }, 1);
    assert_eq!(unsafe { (*p2).pid() }, 2);
}

// Catches two harts dispatching the same process: a process running on one
// hart must not be picked by the other, and it rejoins the rotation once
// its hart hands it back.
#[test]
fn pick_next_skips_processes_running_on_a_hart() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    for name in ["p0", "p1", "p2"] {
        table.insert(fixture.spawn(name)).expect("insert process");
    }

    table.get_mut(0).unwrap().set_on_cpu(true);
    let sequence: Vec<usize> = (0..4).map(|_| table.pick_next().unwrap()).collect();
    assert_eq!(sequence, [1, 2, 1, 2]);

    table.get_mut(1).unwrap().set_on_cpu(true);
    table.get_mut(2).unwrap().set_on_cpu(true);
    assert_eq!(table.pick_next(), None);
    // 実行中のprocessはRunnableのままなので、deadlockではない。
    assert!(!table.deadlocked());

    table.get_mut(0).unwrap().set_on_cpu(false);
    assert_eq!(table.pick_next(), Some(0));
}

// Catches the IPI path waking the idle hart for nothing, or missing work
// it should pick up: only runnable, reapable or due work that no hart is
// running counts.
#[test]
fn waiting_work_counts_only_what_no_hart_is_running() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    assert!(!table.has_waiting_work(0));

    for name in ["running", "blocked", "sleeper"] {
        table.insert(fixture.spawn(name)).expect("insert process");
    }
    table.get_mut(0).unwrap().set_on_cpu(true);
    table.get_mut(1).unwrap().block_on_stdin();
    table.get_mut(2).unwrap().block_until(10);
    // 実行中、stdin待ち、期限前のsleepだけなら、起こす理由はない。
    assert!(!table.has_waiting_work(9));
    // 期限に達したsleepは、loop先頭の`wake_sleepers`が拾う仕事である。
    assert!(table.has_waiting_work(10));

    table.get_mut(1).unwrap().wake();
    assert!(table.has_waiting_work(0));
    table.get_mut(1).unwrap().set_on_cpu(true);
    assert!(!table.has_waiting_work(0));

    // 実行中のprocessがkillされても、そのhartが戻るまでは回収できない。
    table.mark_killed(1, 0).expect("kill the running process");
    assert!(!table.has_waiting_work(0));
    table.get_mut(0).unwrap().set_on_cpu(false);
    assert!(table.has_waiting_work(0));
}

// Catches a hart reaping a process that another hart is still running:
// a kill that lands while the victim is dispatched must wait for the
// victim's hart to hand it back before the run loop collects it.
#[test]
fn killed_processes_are_reaped_only_after_their_hart_returns() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    table
        .insert(fixture.spawn("killer"))
        .expect("insert killer");
    table
        .insert(fixture.spawn("victim"))
        .expect("insert victim");

    table.get_mut(1).unwrap().set_on_cpu(true);
    assert_eq!(table.mark_killed(0, 1), Ok(()));
    assert!(table.get(1).unwrap().is_killed());
    assert_eq!(table.killed_pids().count(), 0);

    table.get_mut(1).unwrap().set_on_cpu(false);
    assert_eq!(table.killed_pids().collect::<Vec<_>>(), [1]);
}

// Catches a running victim escaping its kill: when another hart kills a
// process that is still inside its own syscall, the block that syscall
// records afterwards must not overwrite Killed, and no wake revives it.
#[test]
fn killed_is_terminal_for_every_block_and_wake() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    table
        .insert(fixture.spawn("killer"))
        .expect("insert killer");
    table
        .insert(fixture.spawn("victim"))
        .expect("insert victim");
    table.mark_killed(0, 1).expect("kill victim");

    let victim = table.get_mut(1).unwrap();
    victim.block_on_io();
    victim.block_on_pid(0);
    victim.block_on_pipe(3);
    victim.block_until(5);
    victim.block_on_stdin();
    victim.wake();
    assert!(victim.is_killed());
    assert_eq!(table.killed_pids().collect::<Vec<_>>(), [1]);
    assert_eq!(table.pick_next(), Some(0));
}

// Catches the run loop freeing a process that a hart is still running on:
// `take` must refuse a dispatched process instead of handing its kernel
// stack and context back to the allocator.
#[test]
#[should_panic(expected = "still running on a hart")]
fn take_refuses_a_process_running_on_a_hart() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    table.insert(fixture.spawn("p0")).expect("insert p0");
    table.get_mut(0).unwrap().set_on_cpu(true);
    let _ = table.take(0);
}
