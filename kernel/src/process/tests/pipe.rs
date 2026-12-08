//! pipeの確保・共有・EOFとbroken pipe・blockとwakeのtest。

use super::*;

// Catches pipe_alloc leaking slots or ignoring dead pipes: slots must be
// handed out while any end is live, and a slot whose ends all closed
// must be reusable for the next pipe.
#[test]
fn pipe_alloc_reuses_slots_whose_ends_all_closed() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let process = fixture.spawn("pipe-proc");
    table.insert(process).expect("insert");

    let id = table.pipe_alloc().expect("slot is free");
    let read_fd = table
        .get_mut(0)
        .unwrap()
        .alloc_pipe_fd(id, false)
        .expect("slot is free");
    let write_fd = table
        .get_mut(0)
        .unwrap()
        .alloc_pipe_fd(id, true)
        .expect("slot is free");

    // 端がliveな間はそのslotは再利用されない。
    assert_ne!(table.pipe_alloc(), Some(id));
    assert!(table.get_mut(0).unwrap().close_fd(read_fd));
    assert!(table.get_mut(0).unwrap().close_fd(write_fd));

    // 両端が消えたslotは再利用される。
    assert_eq!(table.pipe_alloc(), Some(id));
}

// Catches pipe exhaustion reporting the wrong error: with MAX_PIPES
// live pipes, pipe_alloc must return None rather than recycle a slot
// that still has ends.
#[test]
fn pipe_alloc_refuses_when_every_slot_has_live_ends() {
    use crate::pipe::MAX_PIPES;

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let process = fixture.spawn("pipe-full");
    table.insert(process).expect("insert");

    for _ in 0..MAX_PIPES {
        let id = table.pipe_alloc().expect("slot is free");
        table
            .get_mut(0)
            .unwrap()
            .alloc_pipe_fd(id, true)
            .expect("slot is free");
    }
    assert_eq!(table.pipe_alloc(), None);
}

// Catches the shared-buffer contract breaking across inherited fds: a
// child spawned with the parent's snapshot must write into the same
// pipe the parent's read end drains, and the write must wake a
// pipe-blocked reader.
#[test]
fn inherited_pipe_ends_share_the_buffer_and_wake_readers() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    let mut parent = fixture.spawn("pipe-parent");
    let id = table.pipe_alloc().expect("slot is free");
    parent.alloc_pipe_fd(id, false).expect("read end");
    parent.alloc_pipe_fd(id, true).expect("write end");
    table.insert(parent).expect("insert parent");

    // childはparentのfd snapshotを継承し、両端がlivenessに計上される。
    let snapshot = table.get(0).unwrap().file_fds_snapshot();
    let child = fixture.spawn_with_fds("pipe-child", snapshot);
    table.insert(child).expect("insert child");
    assert_eq!(table.pipe_ends(id), (2, 2));

    // 空なのでparentのreadはblockし、BlockedOnPipeへmarkされる。
    let mut out = [0u8; 8];
    assert_eq!(
        table.pipe_read(0, id, &mut out),
        Some(PipeReadOutcome::Blocked)
    );
    assert_eq!(table.get(0).unwrap().waiting_on_pipe(), Some(id));
    assert_eq!(table.pick_next(), Some(1));

    // childのwriteはbufferを共有し、blockしたreaderを起こす。
    assert_eq!(
        table.pipe_write(1, id, b"ping"),
        Some(PipeWriteOutcome::Wrote(4))
    );
    assert!(table.get(0).unwrap().is_runnable());
    assert_eq!(
        table.pipe_read(0, id, &mut out),
        Some(PipeReadOutcome::Read(4))
    );
    assert_eq!(&out[..4], b"ping");
}

// Catches EOF and broken-pipe polarity flipping: reads must block only
// while a write end is live and report EOF once all writers close,
// while writes must report Broken once all readers close.
#[test]
fn pipe_read_eof_and_write_broken_follow_open_ends() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let process = fixture.spawn("pipe-ends");
    table.insert(process).expect("insert");

    let id = table.pipe_alloc().expect("slot is free");
    let read_fd = table
        .get_mut(0)
        .unwrap()
        .alloc_pipe_fd(id, false)
        .expect("read end");
    let write_fd = table
        .get_mut(0)
        .unwrap()
        .alloc_pipe_fd(id, true)
        .expect("write end");
    assert_eq!(write_fd, read_fd + 1);
    assert_eq!(table.pipe_ends(id), (1, 1));

    let mut out = [0u8; 4];
    assert_eq!(
        table.pipe_read(0, id, &mut out),
        Some(PipeReadOutcome::Blocked)
    );
    table.get_mut(0).unwrap().wake();

    // write端を閉じるとreadはEOFへ転じる。
    assert!(table.get_mut(0).unwrap().close_fd(write_fd));
    assert_eq!(table.pipe_read(0, id, &mut out), Some(PipeReadOutcome::Eof));

    // read端を閉じるとwriteはBrokenへ転じる。
    let id2 = table.pipe_alloc().expect("fresh slot");
    let read_fd2 = table
        .get_mut(0)
        .unwrap()
        .alloc_pipe_fd(id2, false)
        .expect("read end");
    table
        .get_mut(0)
        .unwrap()
        .alloc_pipe_fd(id2, true)
        .expect("write end");
    assert_eq!(
        table.pipe_write(0, id2, b"x"),
        Some(PipeWriteOutcome::Wrote(1))
    );
    assert!(table.get_mut(0).unwrap().close_fd(read_fd2));
    assert_eq!(
        table.pipe_write(0, id2, b"x"),
        Some(PipeWriteOutcome::Broken)
    );
    // 0 byte writeはEPIPEにならない。
    assert_eq!(
        table.pipe_write(0, id2, b""),
        Some(PipeWriteOutcome::Wrote(0))
    );
}

// Catches a writer blocking forever on a full pipe: a full buffer must
// mark the caller BlockedOnPipe, and a read draining it must wake the
// writer so the retried write succeeds.
#[test]
fn full_pipe_blocks_the_writer_until_a_read_drains_it() {
    use crate::pipe::PIPE_CAPACITY;

    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let process = fixture.spawn("pipe-full-io");
    table.insert(process).expect("insert");

    let id = table.pipe_alloc().expect("slot is free");
    table
        .get_mut(0)
        .unwrap()
        .alloc_pipe_fd(id, false)
        .expect("read end");
    table
        .get_mut(0)
        .unwrap()
        .alloc_pipe_fd(id, true)
        .expect("write end");

    let data = alloc::vec![0xAAu8; PIPE_CAPACITY];
    assert_eq!(
        table.pipe_write(0, id, &data),
        Some(PipeWriteOutcome::Wrote(PIPE_CAPACITY))
    );
    assert_eq!(
        table.pipe_write(0, id, b"x"),
        Some(PipeWriteOutcome::Blocked)
    );
    assert_eq!(table.get(0).unwrap().waiting_on_pipe(), Some(id));
    assert_eq!(table.pick_next(), None);

    let mut out = alloc::vec![0u8; PIPE_CAPACITY];
    assert_eq!(
        table.pipe_read(0, id, &mut out),
        Some(PipeReadOutcome::Read(PIPE_CAPACITY))
    );
    assert!(table.get(0).unwrap().is_runnable());
    assert_eq!(
        table.pipe_write(0, id, b"x"),
        Some(PipeWriteOutcome::Wrote(1))
    );
}

// Catches pipe waiters being stranded by a peer's exit: wake_on_exit
// must release BlockedOnPipe processes too, since the exiting process's
// ends disappear and the waiter's EOF/EPIPE verdict may flip.
#[test]
fn wake_on_exit_releases_pipe_waiters() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();

    let mut writer = fixture.spawn("pipe-writer");
    let id = table.pipe_alloc().expect("slot is free");
    writer.alloc_pipe_fd(id, true).expect("write end");
    table.insert(writer).expect("insert writer");

    let mut reader = fixture.spawn("pipe-reader");
    reader.alloc_pipe_fd(id, false).expect("read end");
    table.insert(reader).expect("insert reader");

    let mut out = [0u8; 4];
    assert_eq!(
        table.pipe_read(1, id, &mut out),
        Some(PipeReadOutcome::Blocked)
    );
    assert_eq!(table.get(1).unwrap().waiting_on_pipe(), Some(id));

    table.wake_on_exit(0);
    assert!(table.get(1).unwrap().is_runnable());
}

// Catches a stale block_on_stdin clobbering a pipe wait: like the
// waitpid guard, the run loop's Blocked handling must leave the
// control-marked BlockedOnPipe state alone.
#[test]
fn pipe_block_survives_the_run_loop_stdin_fallback() {
    let mut fixture = SpawnFixture::new();
    let mut table = ProcessTable::new();
    let process = fixture.spawn("pipe-state");
    table.insert(process).expect("insert");

    let id = table.pipe_alloc().expect("slot is free");
    table
        .get_mut(0)
        .unwrap()
        .alloc_pipe_fd(id, true)
        .expect("write end");

    let mut out = [0u8; 4];
    assert_eq!(
        table.pipe_read(0, id, &mut out),
        Some(PipeReadOutcome::Blocked)
    );
    table.get_mut(0).unwrap().block_on_stdin();
    assert_eq!(table.get(0).unwrap().waiting_on_pipe(), Some(id));
    assert!(!table.get(0).unwrap().is_runnable());
}
