//! `ControlSource`のtrait defaultだけを使うsourceで、sourceへ委譲する
//! 全syscallがguestへ`ENOSYS`を返すことを1つの表で確かめる。syscallを
//! 足したときは、この表にも1行足す。

use minios_abi::syscall::{F_GETFD, F_SETFD, FD_CLOEXEC};

use super::*;

// Catches a ControlSource default that stops reporting ENOSYS: a source
// without storage, processes or a network stack must make every syscall
// that needs one return ENOSYS to the guest and keep it running, without
// consuming stdin or writing to the console.
#[test]
fn every_source_backed_syscall_reports_enosys_by_default() {
    // page先頭に1個目のpath、offset 256にrenameの2個目のpath、
    // offset 0x800にsockaddrを置き、出力先はoffset 0x400を使う。
    let mut page = vec![0u8; PAGE_SIZE];
    page[..9].copy_from_slice(b"HELLO.TXT");
    page[256..263].copy_from_slice(b"NEW.TXT");
    let path = MESSAGE_PAGE;
    let out = MESSAGE_PAGE + 0x400;
    let sockaddr = MESSAGE_PAGE + 0x800;
    let fd = FIRST_FILE_FD;

    for (number, [a0, a1, a2, a3]) in [
        (SyscallNumber::ReadFile, [path, 9, out, 64]),
        (SyscallNumber::Open, [path, 9, 0, 0]),
        (SyscallNumber::Create, [path, 9, 0, 0]),
        (SyscallNumber::Read, [fd, out, 8, 0]),
        (SyscallNumber::Write, [fd, path, 3, 0]),
        (SyscallNumber::Close, [fd, 0, 0, 0]),
        (SyscallNumber::Unlink, [path, 9, 0, 0]),
        (SyscallNumber::Lseek, [fd, 0, 0, 0]),
        (SyscallNumber::Pread, [fd, out, 4, 0]),
        (SyscallNumber::Pwrite, [fd, path, 3, 0]),
        (SyscallNumber::Rename, [path, 9, path + 256, 7]),
        (SyscallNumber::Mkdir, [path, 9, 0, 0]),
        (SyscallNumber::Rmdir, [path, 9, 0, 0]),
        (SyscallNumber::Chdir, [path, 9, 0, 0]),
        (SyscallNumber::Getcwd, [out, 64, 0, 0]),
        (SyscallNumber::Getpid, [0, 0, 0, 0]),
        (SyscallNumber::Spawn, [path, 9, 0, 0]),
        (SyscallNumber::Waitpid, [1, 0, 0, 0]),
        (SyscallNumber::Kill, [1, 0, 0, 0]),
        (SyscallNumber::Fcntl, [fd, F_GETFD, 0, 0]),
        (SyscallNumber::Fcntl, [fd, F_SETFD, FD_CLOEXEC, 0]),
        (SyscallNumber::Stat, [path, 9, out, 0]),
        (SyscallNumber::Fstat, [fd, out, 0, 0]),
        (SyscallNumber::Readdir, [path, 9, 0, out]),
        (SyscallNumber::Procinfo, [0, out, 0, 0]),
        (SyscallNumber::Exec, [path, 9, 0, 0]),
        (SyscallNumber::Pipe, [out, 0, 0, 0]),
        (SyscallNumber::Sbrk, [PAGE_SIZE, 0, 0, 0]),
        (SyscallNumber::Clock, [0, 0, 0, 0]),
        (SyscallNumber::Realtime, [0, 0, 0, 0]),
        // `sleep(0)`はsourceへ届かずyieldになるため、0以外を渡す。
        (SyscallNumber::Sleep, [5, 0, 0, 0]),
        (SyscallNumber::Dup2, [fd, fd + 1, 0, 0]),
        (SyscallNumber::Socket, [0, 0, 0, 0]),
        (SyscallNumber::SendTo, [0, path, 3, sockaddr]),
        (SyscallNumber::RecvFrom, [0, out, 16, sockaddr]),
    ] {
        let mut sink = FakeSink::default();
        let mut source = FakeSource::scripted(b"stdin only");
        let (context, flow) = dispatch_numbered_file_fixture(
            number as usize,
            a0,
            a1,
            a2,
            a3,
            &page,
            &mut sink,
            &mut source,
            &mut scratch(),
        );

        assert_eq!(flow, SyscallFlow::Resume, "{number:?}");
        assert_eq!(context.register(10), ENOSYS as usize, "{number:?}");
        assert_eq!(source.reads, 0, "{number:?}");
        assert!(sink.frames.is_empty(), "{number:?}");
    }
}
