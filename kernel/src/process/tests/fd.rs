//! processごとのfd tableの割り当て・継承・`dup2`・close-on-execのtest。

use super::*;

// Catches fd numbering or capacity drifting: a fresh process must
// allocate fds upward from FIRST_FILE_FD and reject the allocation past
// MAX_OPEN_FILES with EMFILE.
#[test]
fn process_allocates_fds_up_to_the_table_limit() {
    use minios_abi::syscall::{EMFILE, FIRST_FILE_FD, MAX_OPEN_FILES};

    let mut fixture = SpawnFixture::new();
    let mut process = fixture.spawn("fd-proc");

    for index in 0..MAX_OPEN_FILES {
        let fd = process
            .alloc_fd(FileDesc::for_test(9, index as u32), false)
            .expect("slot must be free");
        assert_eq!(fd, FIRST_FILE_FD + index);
    }
    assert_eq!(
        process.alloc_fd(FileDesc::for_test(9, 99), false),
        Err(EMFILE)
    );
}

// Catches fd state leaking between processes: each process must see only
// its own table, so the same fd number resolves to different descriptors
// and one process's allocation must not occupy another's slots.
#[test]
fn fd_tables_are_isolated_per_process() {
    use minios_abi::syscall::FIRST_FILE_FD;

    let mut fixture = SpawnFixture::new();
    let mut p0 = fixture.spawn("fd-a");
    let mut p1 = fixture.spawn("fd-b");

    let fd0 = p0
        .alloc_fd(FileDesc::for_test(9, 0), false)
        .expect("p0 slot must be free");
    let fd1 = p1
        .alloc_fd(FileDesc::for_test(8, 7), true)
        .expect("p1 slot must be free");
    assert_eq!(fd0, FIRST_FILE_FD);
    assert_eq!(fd1, FIRST_FILE_FD);

    assert_eq!(
        p0.fd_mut(fd0)
            .and_then(FdEntry::file_mut)
            .map(|fd| fd.desc().dir_location()),
        Some((9, 0))
    );
    assert_eq!(
        p1.fd_mut(fd1)
            .and_then(FdEntry::file_mut)
            .map(|fd| fd.desc().dir_location()),
        Some((8, 7))
    );
    assert!(p1.fd_mut(fd1 + 1).is_none());
}

// Catches spawn losing the caller's fd snapshot: a child spawned with the
// parent's table must see the same fd numbers, descriptors, and offsets,
// while later parent-side seeks and closes leave the child's copy intact.
#[test]
fn spawn_inherits_fd_table_snapshot() {
    let mut fixture = SpawnFixture::new();
    let mut parent = fixture.spawn("fd-parent");
    let fd = parent
        .alloc_fd(FileDesc::for_test(5, 0), false)
        .expect("slot must be free");
    parent
        .fd_mut(fd)
        .and_then(FdEntry::file_mut)
        .expect("parent fd is live")
        .set_offset(4);

    let mut child = fixture.spawn_with_fds("fd-child", parent.file_fds_snapshot());

    let inherited = child
        .fd_mut(fd)
        .and_then(FdEntry::file_mut)
        .expect("child inherits the fd");
    assert_eq!(inherited.desc().dir_location(), (5, 0));
    assert_eq!(inherited.offset(), 4);
    assert!(!inherited.writable());

    parent
        .fd_mut(fd)
        .and_then(FdEntry::file_mut)
        .expect("parent fd is live")
        .set_offset(100);
    assert!(parent.close_fd(fd));
    let still = child
        .fd_mut(fd)
        .and_then(FdEntry::file_mut)
        .expect("child copy survives parent edits");
    assert_eq!(still.offset(), 4);
    assert_eq!(still.desc().dir_location(), (5, 0));
}

// Catches close leaving a slot stuck or double-close reporting success:
// closed fds must fail lookup, report false on re-close, free the slot
// for reuse, and reject out-of-range numbers.
#[test]
fn close_fd_frees_the_slot_and_rejects_unknown_fds() {
    use minios_abi::syscall::FIRST_FILE_FD;

    let mut fixture = SpawnFixture::new();
    let mut process = fixture.spawn("fd-close");

    let fd = process
        .alloc_fd(FileDesc::for_test(9, 0), false)
        .expect("slot must be free");
    assert!(process.close_fd(fd));
    assert!(!process.close_fd(fd));
    assert!(process.fd_mut(fd).is_none());
    assert!(!process.close_fd(FIRST_FILE_FD + 100));

    // fd 0..2は普通のslotなので閉じられ、二度目は未割当になる。
    assert!(process.close_fd(0));
    assert!(!process.close_fd(0));

    let again = process
        .alloc_fd(FileDesc::for_test(9, 1), false)
        .expect("closed slot must be reusable");
    assert_eq!(again, fd);
}

// Catches fd bookkeeping losing the position or direction: offset must
// advance by I/O counts, lseek must overwrite it, and the writable flag
// must survive.
#[test]
fn fd_tracks_offset_and_direction() {
    let mut fixture = SpawnFixture::new();
    let mut process = fixture.spawn("fd-io");
    let fd = process
        .alloc_fd(FileDesc::for_test(9, 0), true)
        .expect("slot must be free");

    let entry = process
        .fd_mut(fd)
        .and_then(FdEntry::file_mut)
        .expect("fd is live");
    assert!(entry.writable());
    assert_eq!(entry.offset(), 0);
    entry.advance(5);
    assert_eq!(entry.offset(), 5);
    entry.set_offset(100);
    assert_eq!(entry.offset(), 100);
    assert_eq!(entry.desc().dir_location(), (9, 0));
}

// Catches unlink revoking only the caller's table or skipping writable
// fds: revocation must cross every live process and every direction,
// while descriptors for other entries stay open.
#[test]
fn revoke_file_fds_crosses_process_boundaries() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let mut p0 = fixture.spawn("fd-r0");
    let mut p1 = fixture.spawn("fd-r1");

    let keep0 = p0
        .alloc_fd(FileDesc::for_test(9, 1), false)
        .expect("p0 slot must be free");
    let gone0 = p0
        .alloc_fd(FileDesc::for_test(4, 2), false)
        .expect("p0 slot must be free");
    let gone1 = p1
        .alloc_fd(FileDesc::for_test(4, 2), true)
        .expect("p1 slot must be free");
    let keep1 = p1
        .alloc_fd(FileDesc::for_test(9, 3), false)
        .expect("p1 slot must be free");
    table.insert(p0).expect("insert p0");
    table.insert(p1).expect("insert p1");

    table.revoke_file_fds(4, 2);

    let p0 = table.get_mut(0).expect("p0 is live");
    assert!(p0.fd_mut(gone0).is_none());
    assert!(p0.fd_mut(keep0).is_some());
    let p1 = table.get_mut(1).expect("p1 is live");
    assert!(p1.fd_mut(gone1).is_none());
    assert!(p1.fd_mut(keep1).is_some());
}

// Catches create's truncation closing other descriptors or leaving them
// on the freed chain: every process's fd on the truncated entry must stay
// open at its offset but see an empty file, while fds on other entries
// keep their content.
#[test]
fn truncate_file_fds_empties_matching_fds_across_processes() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let mut p0 = fixture.spawn("fd-t0");
    let mut p1 = fixture.spawn("fd-t1");
    let content = |cluster, index| FileDesc::for_test(cluster, index).with_content_for_test(7, 600);

    let reader = p0
        .alloc_fd(content(4, 2), false)
        .expect("p0 slot must be free");
    let keep = p0
        .alloc_fd(content(9, 1), false)
        .expect("p0 slot must be free");
    let writer = p1
        .alloc_fd(content(4, 2), true)
        .expect("p1 slot must be free");
    p0.fd_mut(reader)
        .and_then(FdEntry::file_mut)
        .expect("fd is live")
        .set_offset(100);
    table.insert(p0).expect("insert p0");
    table.insert(p1).expect("insert p1");

    table.truncate_file_fds(4, 2);

    let p0 = table.get_mut(0).expect("p0 is live");
    let entry = p0
        .fd_mut(reader)
        .and_then(FdEntry::file_mut)
        .expect("the reader stays open");
    assert_eq!((entry.desc().size(), entry.offset()), (0, 100));
    let entry = p0
        .fd_mut(keep)
        .and_then(FdEntry::file_mut)
        .expect("an fd on another entry stays open");
    assert_eq!(entry.desc().size(), 600);
    let p1 = table.get_mut(1).expect("p1 is live");
    let entry = p1
        .fd_mut(writer)
        .and_then(FdEntry::file_mut)
        .expect("the writer stays open");
    assert!(entry.writable());
    assert_eq!(entry.desc().size(), 0);
}

// Catches the fd table outliving its process: a process spawned after a
// predecessor exited must start with an empty table instead of
// inheriting the predecessor's descriptors.
#[test]
fn fresh_process_starts_with_empty_fd_table() {
    use minios_abi::syscall::{FIRST_FILE_FD, MAX_OPEN_FILES};

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let mut p0 = fixture.spawn("fd-old");
    p0.alloc_fd(FileDesc::for_test(9, 0), false)
        .expect("slot must be free");
    p0.alloc_fd(FileDesc::for_test(9, 1), false)
        .expect("slot must be free");
    table.insert(p0).expect("insert p0");

    let mut exited = table.take(0).expect("pid 0 is live");
    exited
        .reclaim(&mut fixture.frames)
        .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));

    let p1 = fixture.spawn("fd-new");
    let pid = table.insert(p1).expect("insert p1");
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
    let process = table.get_mut(0).unwrap();
    let file_fd = process
        .alloc_fd(FileDesc::for_test(5, 0), false)
        .expect("file slot");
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
// dup2 into a marked slot, close, and reallocation must all yield an
// unmarked fd, matching POSIX where FD_CLOEXEC belongs to the fd.
#[test]
fn cloexec_resets_on_dup2_close_and_reuse() {
    use minios_abi::syscall::STDOUT;

    let mut fixture = SpawnFixture::new();
    let mut process = fixture.spawn("cloexec-reset");
    let fd = process
        .alloc_fd(FileDesc::for_test(5, 0), false)
        .expect("file slot");

    process.set_cloexec(STDOUT, true).expect("mark stdout");
    process.dup2(fd, STDOUT).expect("dup2 succeeds");
    assert_eq!(process.cloexec(STDOUT), Ok(false));

    process.set_cloexec(fd, true).expect("mark fd");
    assert!(process.dup2(fd, fd).expect("same fd").is_none());
    assert_eq!(process.cloexec(fd), Ok(true));
    assert!(process.close_fd(fd));
    let reused = process
        .alloc_fd(FileDesc::for_test(6, 0), false)
        .expect("reuse slot");
    assert_eq!(reused, fd);
    assert_eq!(process.cloexec(reused), Ok(false));

    process.set_cloexec(reused, true).expect("mark again");
    process.revoke_fd_at(6, 0);
    let again = process
        .alloc_fd(FileDesc::for_test(7, 0), false)
        .expect("slot after revoke");
    assert_eq!(again, reused);
    assert_eq!(process.cloexec(again), Ok(false));
}
