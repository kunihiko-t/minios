//! processごとのfd tableと、process横断のopen file tableの割り当て・継承・
//! `dup2`・close-on-execのtest。

use super::*;

/// `table`の`pid`へ`desc`を指す記述とfdを割り当てる。
fn open(table: &mut ProcessTable, pid: usize, desc: FileDesc, writable: bool) -> usize {
    table
        .alloc_file_fd(pid, desc, writable)
        .expect("fd slot must be free")
}

/// `pid`の`fd`が指すopen file descriptionのid。
fn file_id(table: &ProcessTable, pid: usize, fd: usize) -> usize {
    table
        .get(pid)
        .and_then(|process| process.fd(fd))
        .and_then(FdEntry::file_id)
        .expect("fd must point to an open file")
}

/// `pid`の`fd`が指す記述のcopy。fdが閉じていれば`None`。
fn file_of(table: &ProcessTable, pid: usize, fd: usize) -> Option<FileFd> {
    let id = table.get(pid)?.fd(fd)?.file_id()?;
    table.files.get(id).copied()
}

/// `id`の記述が全processのfd tableのどこかから参照されているか。
fn is_live(table: &ProcessTable, id: usize) -> bool {
    table.live_files()[id]
}

// Catches fd numbering or capacity drifting: a fresh process must
// allocate fds upward from FIRST_FILE_FD and reject the allocation past
// MAX_OPEN_FILES with EMFILE, and an unknown pid must not get a slot.
#[test]
fn process_allocates_fds_up_to_the_table_limit() {
    use minios_abi::syscall::{EMFILE, ENOSYS, FIRST_FILE_FD, MAX_OPEN_FILES};

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let pid = table.insert(fixture.spawn("fd-proc")).expect("insert");

    for index in 0..MAX_OPEN_FILES {
        let fd = open(&mut table, pid, FileDesc::for_test(9, index as u32), false);
        assert_eq!(fd, FIRST_FILE_FD + index);
    }
    assert_eq!(
        table.alloc_file_fd(pid, FileDesc::for_test(9, 99), false),
        Err(EMFILE)
    );
    assert_eq!(
        table.alloc_file_fd(pid + 1, FileDesc::for_test(9, 0), false),
        Err(ENOSYS)
    );
}

// Catches fd state leaking between processes: each process must see only
// its own table, so the same fd number resolves to different descriptions
// and one process's allocation must not occupy another's slots.
#[test]
fn fd_tables_are_isolated_per_process() {
    use minios_abi::syscall::FIRST_FILE_FD;

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let p0 = table.insert(fixture.spawn("fd-a")).expect("insert p0");
    let p1 = table.insert(fixture.spawn("fd-b")).expect("insert p1");

    let fd0 = open(&mut table, p0, FileDesc::for_test(9, 0), false);
    let fd1 = open(&mut table, p1, FileDesc::for_test(8, 7), true);
    assert_eq!(fd0, FIRST_FILE_FD);
    assert_eq!(fd1, FIRST_FILE_FD);
    assert_ne!(file_id(&table, p0, fd0), file_id(&table, p1, fd1));

    let file = file_of(&table, p0, fd0).expect("p0 fd is live");
    assert_eq!(file.desc().dir_location(), (9, 0));
    let file = file_of(&table, p1, fd1).expect("p1 fd is live");
    assert_eq!(file.desc().dir_location(), (8, 7));
    assert!(file.writable());
    assert!(table.get(p1).unwrap().fd(fd1 + 1).is_none());
}

// Catches spawn handing the child a private copy of a file: like POSIX
// fork, the inherited fd must share the parent's open file description,
// so I/O through either moves one offset, and the description must stay
// usable until the last fd that points to it closes.
#[test]
fn spawn_shares_open_file_descriptions_with_the_parent() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let parent = table.insert(fixture.spawn("fd-parent")).expect("insert");
    let fd = open(&mut table, parent, FileDesc::for_test(5, 0), false);
    let id = file_id(&table, parent, fd);
    table.with_open_file(id, |file| file.set_offset(4));

    let snapshot = table.get(parent).unwrap().file_fds_snapshot();
    let child = table
        .insert(fixture.spawn_with_fds("fd-child", snapshot))
        .expect("insert child");
    assert_eq!(file_id(&table, child, fd), id);
    let inherited = file_of(&table, child, fd).expect("child inherits the fd");
    assert_eq!(inherited.desc().dir_location(), (5, 0));
    assert_eq!(inherited.offset(), 4);
    assert!(!inherited.writable());

    // childのreadで進んだoffsetはparentからも見える。
    table.with_open_file(file_id(&table, child, fd), |file| file.advance(13));
    assert_eq!(
        file_of(&table, parent, fd).map(|file| file.offset()),
        Some(17)
    );

    // parentが閉じてもchildの参照で記述は生き続け、最後のcloseで死ぬ。
    assert!(table.get_mut(parent).unwrap().close_fd(fd));
    assert!(is_live(&table, id));
    assert_eq!(
        file_of(&table, child, fd).map(|file| file.offset()),
        Some(17)
    );
    assert!(table.get_mut(child).unwrap().close_fd(fd));
    assert!(!is_live(&table, id));
}

// Catches dup2 copying the description instead of sharing it: both fds
// must move one offset, and closing the original must leave the copy open.
#[test]
fn dup2_shares_the_file_offset() {
    use minios_abi::syscall::STDOUT;

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let pid = table.insert(fixture.spawn("fd-dup")).expect("insert");
    let fd = open(&mut table, pid, FileDesc::for_test(5, 0), true);
    let replaced = table.get_mut(pid).unwrap().dup2(fd, STDOUT).expect("dup2");
    assert_eq!(
        replaced.as_ref().and_then(FdEntry::console),
        Some(ConsoleFd::Stdout)
    );
    let id = file_id(&table, pid, fd);
    assert_eq!(file_id(&table, pid, STDOUT), id);

    table.with_open_file(id, |file| file.advance(6));
    assert_eq!(
        file_of(&table, pid, STDOUT).map(|file| file.offset()),
        Some(6)
    );
    assert!(table.get_mut(pid).unwrap().close_fd(fd));
    assert_eq!(
        file_of(&table, pid, STDOUT).map(|file| file.offset()),
        Some(6)
    );
    assert!(is_live(&table, id));
}

// Catches dead descriptions never being reclaimed or live ones being
// reused: a slot no fd points to must be handed out again, while a slot a
// child still holds must not.
#[test]
fn open_file_slots_are_reused_only_after_the_last_reference_closes() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let parent = table.insert(fixture.spawn("fd-reuse")).expect("insert");
    let first = open(&mut table, parent, FileDesc::for_test(5, 0), false);
    let id = file_id(&table, parent, first);
    assert!(table.get_mut(parent).unwrap().close_fd(first));
    assert!(!is_live(&table, id));

    let again = open(&mut table, parent, FileDesc::for_test(6, 0), false);
    assert_eq!(file_id(&table, parent, again), id);
    let snapshot = table.get(parent).unwrap().file_fds_snapshot();
    let child = table
        .insert(fixture.spawn_with_fds("fd-holder", snapshot))
        .expect("insert child");
    assert!(table.get_mut(parent).unwrap().close_fd(again));

    let other = open(&mut table, parent, FileDesc::for_test(7, 0), false);
    assert_ne!(file_id(&table, parent, other), id);
    let held = file_of(&table, child, again).expect("the child still holds it");
    assert_eq!(held.desc().dir_location(), (6, 0));
}

// Catches separate opens of one file drifting apart: after a write grows
// the chain through one description, every other description of the same
// entry must see the new first cluster and size, or a second writer would
// allocate a fresh chain and orphan the first one. Other files and the
// offsets stay as they were.
#[test]
fn writes_through_one_open_reach_other_opens_of_the_same_file() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let p0 = table.insert(fixture.spawn("fd-w0")).expect("insert p0");
    let p1 = table.insert(fixture.spawn("fd-w1")).expect("insert p1");
    let reader = open(&mut table, p0, FileDesc::for_test(4, 2), false);
    let other = open(&mut table, p0, FileDesc::for_test(9, 1), false);
    let writer = open(&mut table, p1, FileDesc::for_test(4, 2), true);
    table.with_open_file(file_id(&table, p0, reader), |file| file.set_offset(3));

    let grown = FileDesc::for_test(4, 2).with_content_for_test(7, 600);
    table.with_open_file(file_id(&table, p1, writer), |file| {
        *file.desc_mut() = grown;
        file.advance(600);
    });

    let seen = file_of(&table, p0, reader).expect("the reader stays open");
    assert_eq!((*seen.desc(), seen.offset()), (grown, 3));
    let untouched = file_of(&table, p0, other).expect("another file stays open");
    assert_eq!(*untouched.desc(), FileDesc::for_test(9, 1));
}

// Catches close leaving a slot stuck or double-close reporting success:
// closed fds must fail lookup, report false on re-close, free the slot
// for reuse, and reject out-of-range numbers.
#[test]
fn close_fd_frees_the_slot_and_rejects_unknown_fds() {
    use minios_abi::syscall::FIRST_FILE_FD;

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let pid = table.insert(fixture.spawn("fd-close")).expect("insert");

    let fd = open(&mut table, pid, FileDesc::for_test(9, 0), false);
    let process = table.get_mut(pid).unwrap();
    assert!(process.close_fd(fd));
    assert!(!process.close_fd(fd));
    assert!(process.fd_mut(fd).is_none());
    assert!(!process.close_fd(FIRST_FILE_FD + 100));

    // fd 0..2は普通のslotなので閉じられ、二度目は未割当になる。
    assert!(process.close_fd(0));
    assert!(!process.close_fd(0));

    let again = open(&mut table, pid, FileDesc::for_test(9, 1), false);
    assert_eq!(again, fd);
}

// Catches description bookkeeping losing the position or direction:
// offset must advance by I/O counts, lseek must overwrite it, and the
// writable flag must survive.
#[test]
fn fd_tracks_offset_and_direction() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let pid = table.insert(fixture.spawn("fd-io")).expect("insert");
    let fd = open(&mut table, pid, FileDesc::for_test(9, 0), true);
    let id = file_id(&table, pid, fd);

    table.with_open_file(id, |file| {
        assert!(file.writable());
        assert_eq!(file.offset(), 0);
        file.advance(5);
        assert_eq!(file.offset(), 5);
        file.set_offset(100);
        assert_eq!(file.offset(), 100);
        assert_eq!(file.desc().dir_location(), (9, 0));
    });
    assert_eq!(table.with_open_file(id + 1, |file| file.offset()), None);
}

// Catches unlink revoking only the caller's table or skipping writable
// fds: revocation must cross every live process and every direction,
// while descriptions of other entries stay open.
#[test]
fn revoke_file_fds_crosses_process_boundaries() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let p0 = table.insert(fixture.spawn("fd-r0")).expect("insert p0");
    let p1 = table.insert(fixture.spawn("fd-r1")).expect("insert p1");

    let keep0 = open(&mut table, p0, FileDesc::for_test(9, 1), false);
    let gone0 = open(&mut table, p0, FileDesc::for_test(4, 2), false);
    let gone1 = open(&mut table, p1, FileDesc::for_test(4, 2), true);
    let keep1 = open(&mut table, p1, FileDesc::for_test(9, 3), false);
    let gone_id = file_id(&table, p0, gone0);

    table.revoke_file_fds(4, 2);

    let p0 = table.get(p0).expect("p0 is live");
    assert!(p0.fd(gone0).is_none());
    assert!(p0.fd(keep0).is_some());
    let p1 = table.get(p1).expect("p1 is live");
    assert!(p1.fd(gone1).is_none());
    assert!(p1.fd(keep1).is_some());
    assert!(!is_live(&table, gone_id));
}

// Catches create's truncation closing other descriptors or leaving them
// on the freed chain: every description of the truncated entry must stay
// open at its offset but see an empty file, while descriptions of other
// entries keep their content.
#[test]
fn truncate_file_fds_empties_matching_descriptions() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let p0 = table.insert(fixture.spawn("fd-t0")).expect("insert p0");
    let p1 = table.insert(fixture.spawn("fd-t1")).expect("insert p1");
    let content = |cluster, index| FileDesc::for_test(cluster, index).with_content_for_test(7, 600);

    let reader = open(&mut table, p0, content(4, 2), false);
    let keep = open(&mut table, p0, content(9, 1), false);
    let writer = open(&mut table, p1, content(4, 2), true);
    table.with_open_file(file_id(&table, p0, reader), |file| file.set_offset(100));

    table.truncate_file_fds(4, 2);

    let file = file_of(&table, p0, reader).expect("the reader stays open");
    assert_eq!((file.desc().size(), file.offset()), (0, 100));
    let file = file_of(&table, p0, keep).expect("another file stays open");
    assert_eq!(file.desc().size(), 600);
    let file = file_of(&table, p1, writer).expect("the writer stays open");
    assert!(file.writable());
    assert_eq!(file.desc().size(), 0);
}

// Catches a cross-directory move stranding open fds on the old slot:
// every description of the moved entry must write back to the new dir
// location, while descriptions of other entries stay where they were.
#[test]
fn relocate_file_fds_moves_every_description_of_the_entry() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let p0 = table.insert(fixture.spawn("fd-m0")).expect("insert p0");
    let p1 = table.insert(fixture.spawn("fd-m1")).expect("insert p1");
    let moved0 = open(&mut table, p0, FileDesc::for_test(4, 2), false);
    let moved1 = open(&mut table, p1, FileDesc::for_test(4, 2), true);
    let other = open(&mut table, p1, FileDesc::for_test(4, 3), false);

    table.relocate_file_fds(4, 2, 11, 5);

    let location = |pid, fd| file_of(&table, pid, fd).map(|file| file.desc().dir_location());
    assert_eq!(location(p0, moved0), Some((11, 5)));
    assert_eq!(location(p1, moved1), Some((11, 5)));
    assert_eq!(location(p1, other), Some((4, 3)));
}

// Catches the fd table outliving its process: a process spawned after a
// predecessor exited must start with an empty table, and the
// predecessor's descriptions must become reusable.
#[test]
fn fresh_process_starts_with_empty_fd_table() {
    use minios_abi::syscall::{FIRST_FILE_FD, MAX_OPEN_FILES};

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let old = table.insert(fixture.spawn("fd-old")).expect("insert p0");
    open(&mut table, old, FileDesc::for_test(9, 0), false);
    open(&mut table, old, FileDesc::for_test(9, 1), false);

    let mut exited = table.take(old).expect("pid 0 is live");
    exited
        .reclaim(&mut fixture.frames)
        .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));
    assert!(!table.live_files().contains(&true));

    let pid = table.insert(fixture.spawn("fd-new")).expect("insert p1");
    let fresh = table.get_mut(pid).expect("p1 is live");
    for fd in FIRST_FILE_FD..FIRST_FILE_FD + MAX_OPEN_FILES {
        assert!(fresh.fd_mut(fd).is_none());
    }
}

// Catches dup2 losing an end or the console: a fresh table must hold
// console entries at 0..2, a duplicated pipe end must count as a live
// end until every copy closes, and bad fds must fail before any change.
#[test]
fn dup2_copies_entries_and_duplicated_pipe_ends_stay_live() {
    use minios_abi::syscall::{EBADF, STDIN, STDOUT};

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    table.insert(fixture.spawn("dup")).expect("insert");
    let id = table.pipe_alloc().expect("slot is free");
    let process = table.get_mut(0).unwrap();
    assert_eq!(
        process.fd(STDIN).and_then(FdEntry::console),
        Some(ConsoleFd::Stdin)
    );
    let read_fd = process.alloc_pipe_fd(id, false).expect("read end");
    let write_fd = process.alloc_pipe_fd(id, true).expect("write end");

    let replaced = process.dup2(write_fd, STDOUT).expect("dup2 succeeds");
    assert_eq!(
        replaced.as_ref().and_then(FdEntry::console),
        Some(ConsoleFd::Stdout)
    );
    assert!(matches!(process.dup2(read_fd, read_fd), Ok(None)));
    assert_eq!(process.dup2(write_fd + 1, STDOUT).err(), Some(EBADF));
    assert_eq!(process.dup2(write_fd, FD_TABLE_LEN).err(), Some(EBADF));
    assert_eq!(table.pipe_ends(id), (1, 2));

    // 片方を閉じてもwrite端は残り、両方を閉じて初めて0になる。
    let process = table.get_mut(0).unwrap();
    assert!(process.close_fd(write_fd));
    assert_eq!(table.pipe_ends(id), (1, 1));
    assert!(table.get_mut(0).unwrap().close_fd(STDOUT));
    assert_eq!(table.pipe_ends(id), (1, 0));
}

// Catches close-on-exec leaking through spawn or exec: a marked slot
// must vanish from the spawn snapshot and be closed by close_on_exec,
// while unmarked slots (and the parent's own table) stay untouched.
#[test]
fn cloexec_slots_skip_spawn_and_close_on_exec() {
    use minios_abi::syscall::{EBADF, STDOUT};

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    table.insert(fixture.spawn("cloexec")).expect("insert");
    let id = table.pipe_alloc().expect("slot is free");
    let file_fd = open(&mut table, 0, FileDesc::for_test(5, 0), false);
    let process = table.get_mut(0).unwrap();
    let read_fd = process.alloc_pipe_fd(id, false).expect("read end");
    let write_fd = process.alloc_pipe_fd(id, true).expect("write end");

    assert_eq!(process.cloexec(read_fd), Ok(false));
    process.set_cloexec(read_fd, true).expect("mark read end");
    process.set_cloexec(file_fd, true).expect("mark file");
    process.set_cloexec(file_fd, false).expect("unmark file");
    assert_eq!(process.cloexec(read_fd), Ok(true));
    assert_eq!(process.cloexec(file_fd), Ok(false));
    assert_eq!(process.set_cloexec(write_fd + 1, true), Err(EBADF));
    assert_eq!(process.cloexec(FD_TABLE_LEN), Err(EBADF));

    // spawnのsnapshotは印のないslotだけを写し、印も持ち越さない。
    let mut child = fixture.spawn_with_fds("child", process.file_fds_snapshot());
    assert!(child.fd(read_fd).is_none());
    assert!(child.fd(file_fd).is_some());
    assert_eq!(child.cloexec(write_fd), Ok(false));
    assert!(table.get(0).unwrap().fd(read_fd).is_some());

    // execは印のslotだけを閉じて返し、残したslotは使い続けられる。
    let process = table.get_mut(0).unwrap();
    let closed = process.close_on_exec();
    let closed: Vec<_> = closed
        .iter()
        .enumerate()
        .filter_map(|(fd, entry)| entry.as_ref().map(|entry| (fd, entry.pipe_id())))
        .collect();
    assert_eq!(closed, [(read_fd, Some(id))]);
    assert!(process.fd(read_fd).is_none());
    assert!(process.fd(write_fd).is_some());
    assert!(process.fd(file_fd).is_some());
    assert_eq!(table.pipe_ends(id), (0, 1));
    assert!(child.close_fd(STDOUT));
}

// Catches the cloexec bit sticking to a slot after its entry changes:
// dup2 into a marked slot, close, revocation, and reallocation must all
// yield an unmarked fd, matching POSIX where FD_CLOEXEC belongs to the fd.
#[test]
fn cloexec_resets_on_dup2_close_and_reuse() {
    use minios_abi::syscall::STDOUT;

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let pid = table
        .insert(fixture.spawn("cloexec-reset"))
        .expect("insert");
    let fd = open(&mut table, pid, FileDesc::for_test(5, 0), false);

    let process = table.get_mut(pid).unwrap();
    process.set_cloexec(STDOUT, true).expect("mark stdout");
    process.dup2(fd, STDOUT).expect("dup2 succeeds");
    assert_eq!(process.cloexec(STDOUT), Ok(false));

    process.set_cloexec(fd, true).expect("mark fd");
    assert!(process.dup2(fd, fd).expect("same fd").is_none());
    assert_eq!(process.cloexec(fd), Ok(true));
    assert!(process.close_fd(fd));
    let reused = open(&mut table, pid, FileDesc::for_test(6, 0), false);
    assert_eq!(reused, fd);
    let process = table.get_mut(pid).unwrap();
    assert_eq!(process.cloexec(reused), Ok(false));

    process.set_cloexec(reused, true).expect("mark again");
    table.revoke_file_fds(6, 0);
    let again = open(&mut table, pid, FileDesc::for_test(7, 0), false);
    assert_eq!(again, reused);
    assert_eq!(table.get(pid).unwrap().cloexec(again), Ok(false));
}

// Catches an open file table smaller than the fd slots of every process:
// each slot, the console fds included, may point at a description of its
// own, so opening a file must never run out of descriptions while the
// process still has a free fd slot.
#[test]
fn every_fd_slot_of_every_process_can_hold_its_own_description() {
    use minios_abi::syscall::{EMFILE, FIRST_FILE_FD, MAX_OPEN_FILES};

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let mut opened = 0u32;
    for index in 0..MAX_PROCS as u32 {
        let pid = table.insert(fixture.spawn("fd-full")).expect("insert");
        // console fdも、それぞれ専用の記述を指すfdで置き換える。
        for console in 0..FIRST_FILE_FD {
            let fd = open(&mut table, pid, FileDesc::for_test(index, opened), false);
            opened += 1;
            let process = table.get_mut(pid).unwrap();
            process.dup2(fd, console).expect("dup2 onto a console fd");
            assert!(process.close_fd(fd));
        }
        for _ in 0..MAX_OPEN_FILES {
            open(&mut table, pid, FileDesc::for_test(index, opened), false);
            opened += 1;
        }
        // 断るのはfd tableが埋まったときだけである。
        assert_eq!(
            table.alloc_file_fd(pid, FileDesc::for_test(index, opened), false),
            Err(EMFILE)
        );
    }
    let live = table.live_files().iter().filter(|&&live| live).count();
    assert_eq!(live, MAX_PROCS * FD_TABLE_LEN);
    assert_eq!(opened as usize, live);
}

// Catches a cloexec update that rewrites the other slots' marks: opening,
// closing, or revoking one fd must leave every other fd's mark as it was.
#[test]
fn changing_one_fd_keeps_the_other_cloexec_marks() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let pid = table.insert(fixture.spawn("cloexec-keep")).expect("insert");
    let marked = open(&mut table, pid, FileDesc::for_test(5, 0), false);
    let plain = open(&mut table, pid, FileDesc::for_test(5, 1), false);
    let process = table.get_mut(pid).unwrap();
    process.set_cloexec(marked, true).expect("mark fd");
    let marks = |table: &ProcessTable| {
        let process = table.get(pid).unwrap();
        (process.cloexec(marked), process.cloexec(plain))
    };

    // 新しいfdの割り当ては、ほかのfdの印に触れない。
    let opened = open(&mut table, pid, FileDesc::for_test(6, 0), false);
    assert_eq!(marks(&table), (Ok(true), Ok(false)));
    // closeとrevokeも、閉じたfdの印だけを消す。
    assert!(table.get_mut(pid).unwrap().close_fd(opened));
    assert_eq!(marks(&table), (Ok(true), Ok(false)));
    open(&mut table, pid, FileDesc::for_test(7, 0), false);
    table.revoke_file_fds(7, 0);
    assert_eq!(marks(&table), (Ok(true), Ok(false)));
}

// Catches an FdEntry accessor answering for another kind: each accessor
// must return its own kind's value and None for the other two kinds.
#[test]
fn fd_entry_accessors_answer_only_for_their_own_kind() {
    let console = FdEntry::Console(ConsoleFd::Stderr);
    let file = FdEntry::File { id: 4 };
    let pipe = FdEntry::Pipe { id: 3, write: true };

    assert_eq!(
        [console.console(), file.console(), pipe.console()],
        [Some(ConsoleFd::Stderr), None, None]
    );
    assert_eq!(
        [console.file_id(), file.file_id(), pipe.file_id()],
        [None, Some(4), None]
    );
    assert_eq!(
        [console.pipe_id(), file.pipe_id(), pipe.pipe_id()],
        [None, None, Some(3)]
    );
}

// Catches fd_mut lending nothing or the wrong slot: the control layer
// reads every fd's entry through it, so it must lend the entry the slot
// holds and None only for a closed or out-of-range fd.
#[test]
fn fd_mut_lends_the_entry_the_slot_holds() {
    use minios_abi::syscall::STDERR;

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let pid = table.insert(fixture.spawn("fd-mut")).expect("insert");
    let id = table.pipe_alloc().expect("slot is free");
    let file = open(&mut table, pid, FileDesc::for_test(9, 0), false);
    let file_id = file_id(&table, pid, file);
    let process = table.get_mut(pid).unwrap();
    let write = process.alloc_pipe_fd(id, true).expect("write end");

    assert_eq!(
        process.fd_mut(STDERR).and_then(|entry| entry.console()),
        Some(ConsoleFd::Stderr)
    );
    assert_eq!(
        process.fd_mut(file).and_then(|entry| entry.file_id()),
        Some(file_id)
    );
    assert_eq!(
        process.fd_mut(write).and_then(|entry| entry.pipe_id()),
        Some(id)
    );
    assert!(process.close_fd(write));
    assert!(process.fd_mut(write).is_none());
    assert!(process.fd_mut(FD_TABLE_LEN).is_none());
}
