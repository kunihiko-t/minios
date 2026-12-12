use std::{
    fmt,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::cargo;
use minios_abi::control::{FRAME_HEADER_LEN, FrameHeader, FrameKind, ProcExitPayload};

const QEMU_PROGRAM: &str = "qemu-system-riscv64";
const BOOT_MARKER: &str = "[MINIOS_TEST] boot: ok";
const TIMER_MARKER: &str = "[MINIOS_TEST] timer: ok";
const TRAP_MARKER: &str = "[MINIOS_TEST] trap: ok";
const MEMORY_MARKER: &str = "[MINIOS_TEST] memory: ok";
const VM_MARKER: &str = "[MINIOS_TEST] vm: ok";
const ELF_MARKER: &str = "[MINIOS_TEST] elf: ok";
const USER_ENTRY_MARKER: &str = "[MINIOS_TEST] user-entry: reached";
const USER_TRAP_REJECTED_MARKER: &str = "[MINIOS_TEST] user-trap: rejected";
const USER_TRAP_OK_MARKER: &str = "[MINIOS_TEST] user-trap: ok";
const USER_TRAP_FAULT_DIAGNOSTIC: &str =
    "MiniOS user trap: scause=0x000000000000000f stval=0x0000000010000000";
const USER_SYSCALL_MARKER: &str = "[MINIOS_TEST] user-syscall: ok";
const USER_EXIT_MARKER: &str = "[MINIOS_TEST] user-exit: ok code=42";
const KERNEL_STACK_MARKER: &str = "[MINIOS_TEST] kernel-stack: overflow detected";
// QEMU `virt` -m 128Mが渡すDTBからkernelが発見するmachine記述の期待値。
const FDT_MARKER: &str =
    "[MINIOS_TEST] fdt: ram=0x80000000..0x88000000 uart=0x10000000 timebase=10000000";
// `-m 128M`ではヒープ領域は`0x8770_0000..0x8780_0000`の1 MiBである。
const HEAP_MARKER: &str = "[MINIOS_TEST] heap: ok";
const VIRTIO_MARKER: &str = "[MINIOS_TEST] virtio: ok";
const NET_ARP_MARKER: &str = "[MINIOS_TEST] net-arp: ok";
const NET_PING_MARKER: &str = "[MINIOS_TEST] net-ping: ok";
/// net-arp/net-pingでQEMUがvirtio-netへ与えるMAC。QEMUが最初のNICへ
/// 割り当てる既定値と同じだが、kernelが読んだ値と照合するため明示する。
const NET_GUEST_MAC: &str = "52:54:00:12:34:56";
/// net deviceをprobeしたkernelが表示する行。`<base>`はslotのaddressで、
/// 照合では前後の固定部分だけを比べる。
const NET_GUEST_MAC_LINE: &str =
    "[MINIOS_TEST] net: virtio-net at <base> mac=[52, 54, 00, 12, 34, 56]";
const SMP_BOOT_MARKER: &str = "[MINIOS_TEST] smp-boot: ok";
const SMP_TIMER_MARKER: &str = "[MINIOS_TEST] smp-timer: ok";
const SMP_IPI_MARKER: &str = "[MINIOS_TEST] smp-ipi: ok";
const SMP_IRQ_MARKER: &str = "[MINIOS_TEST] smp-irq: ok";
const SMP_HEAP_MARKER: &str = "[MINIOS_TEST] smp-heap: ok";
const PAYLOAD_READY_FRAME: &[u8] = b"MCF1\x01\0\0\0\x04\0\0\0\x01\0\x03\0";
/// Ready frameと同じbyte列の`&str`。live出力のwindow照合で待つ。
const PAYLOAD_READY_TEXT: &str = "MCF1\x01\0\0\0\x04\0\0\0\x01\0\x03\0";
/// payload-stdin検査の入力。2 frameのbyte列とEOFのStdin frameである。
const STDIN_TEST_FRAMES: &[u8] =
    b"MCF1\x07\0\0\0\x02\0\0\0abMCF1\x07\0\0\0\x04\0\0\0cdefMCF1\x07\0\0\0\0\0\0\0";
const STDIN_STDOUT_AB_FRAME: &[u8] = b"MCF1\x02\0\0\0\x02\0\0\0ab";
const STDIN_STDOUT_CDEF_FRAME: &[u8] = b"MCF1\x02\0\0\0\x04\0\0\0cdef";
const PAYLOAD_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x03\0\0\0MK6";
const PAYLOAD_STDERR_FRAME: &[u8] = b"MCF1\x03\0\0\0\x03\0\0\0MK6";
const PAYLOAD_EXIT_FRAME: &[u8] = b"MCF1\x04\0\0\0\x04\0\0\0\x2a\0\0\0";
const PAYLOAD_DIAGNOSTIC_FRAME: &[u8] = b"MCF1\x06\0\0\0\x1d\0\0\0\r\nMiniOS payload: ok code=42\n";
const PAYLOAD_SPAWNED_HELLO_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x27\0\0\0MiniOS sched: spawned pid=0 name=hello\n";
const PAYLOAD_SPAWNED_STDIN_CAT_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2b\0\0\0MiniOS sched: spawned pid=0 name=stdin-cat\n";
const FILE_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2b\0\0\0MiniOS sched: spawned pid=0 name=file-read\n";
const FILE_FD_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x29\0\0\0MiniOS sched: spawned pid=0 name=file-fd\n";
const FILE_WRITE_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2c\0\0\0MiniOS sched: spawned pid=0 name=file-write\n";
const FILE_UNLINK_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2d\0\0\0MiniOS sched: spawned pid=0 name=file-unlink\n";
const FILE_SEEK_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2b\0\0\0MiniOS sched: spawned pid=0 name=file-seek\n";
const FILE_RENAME_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2d\0\0\0MiniOS sched: spawned pid=0 name=file-rename\n";
const FILE_MKDIR_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2c\0\0\0MiniOS sched: spawned pid=0 name=file-mkdir\n";
const FILE_SPAWN_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2c\0\0\0MiniOS sched: spawned pid=0 name=file-spawn\n";
const FILE_WAITPID_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2e\0\0\0MiniOS sched: spawned pid=0 name=file-waitpid\n";
const FILE_STAT_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2b\0\0\0MiniOS sched: spawned pid=0 name=file-stat\n";
const FILE_READDIR_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2e\0\0\0MiniOS sched: spawned pid=0 name=file-readdir\n";
const FILE_EXEC_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2b\0\0\0MiniOS sched: spawned pid=0 name=file-exec\n";
const FILE_FDINHERIT_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x30\0\0\0MiniOS sched: spawned pid=0 name=file-fdinherit\n";
const FILE_PIPE_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2b\0\0\0MiniOS sched: spawned pid=0 name=file-pipe\n";
const USER_HEAP_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2b\0\0\0MiniOS sched: spawned pid=0 name=user-heap\n";
const USER_SLEEP_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2c\0\0\0MiniOS sched: spawned pid=0 name=user-sleep\n";
const USER_DUP_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2a\0\0\0MiniOS sched: spawned pid=0 name=user-dup\n";
const SPAWN_ARGS_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x2c\0\0\0MiniOS sched: spawned pid=0 name=spawn-args\n";
const NET_UDP_SPAWNED_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x29\0\0\0MiniOS sched: spawned pid=0 name=net-udp\n";
const NET_UDP_STDOUT_FRAME: &[u8] =
    b"MCF1\x02\0\0\0\x2a\0\0\0net-udp: echo 16 bytes from 10.0.2.2:7777\n";
const FILE_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x11\0\0\0note inside docs\n";
const FILE_WRITE_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x11\0\0\0written by guest\n";
const FILE_UNLINK_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0d\0\0\0file removed\n";
const FILE_SEEK_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0e\0\0\0seek verified\n";
const FILE_RENAME_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x10\0\0\0rename verified\n";
const FILE_MKDIR_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0f\0\0\0mkdir verified\n";
const FILE_SPAWN_PARENT_STDOUT: &[u8] = b"spawn verified\n";
const FILE_SPAWN_CHILD_STDOUT: &[u8] = b"spawn-child\n";
const FILE_WAITPID_CHILD_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0c\0\0\0spawn-child\n";
const FILE_WAITPID_PARENT_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x11\0\0\0waitpid verified\n";
const FILE_STAT_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0e\0\0\0stat verified\n";
const FILE_READDIR_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x11\0\0\0readdir verified\n";
/// `exec`先のCHILD.ELFが発行するExit frame。pid 0を保持したまま
/// `getpid()+41`で終了するためcodeは41になる。
const FILE_EXEC_EXIT_FRAME: &[u8] = b"MCF1\x04\0\0\0\x04\0\0\0\x29\0\0\0";
/// file-execの回収診断。最後のexit codeは41である。
const FILE_EXEC_DIAGNOSTIC_FRAME: &[u8] =
    b"MCF1\x06\0\0\0\x1d\0\0\0\r\nMiniOS payload: ok code=41\n";
/// fd継承したchildが`DOCS/NOTE.TXT`のoffset 4以降13 byteを写すstdout frame。
const FILE_FDINHERIT_CHILD_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0d\0\0\0 inside docs\n";
/// close-on-execでfd 3を継承しなかったchildの`exit(70)`。
const FILE_FDINHERIT_CLOEXEC_CHILD_EXIT_FRAME: &[u8] = b"MCF1\x04\0\0\0\x04\0\0\0\x46\0\0\0";
const FILE_FDINHERIT_PARENT_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x14\0\0\0fd-inherit verified\n";
/// pipeを継承したchildがfd 3から読んだ11 byteを写すstdout frame。
const FILE_PIPE_CHILD_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0b\0\0\0pipe-bytes\n";
const FILE_PIPE_PARENT_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0e\0\0\0pipe verified\n";
/// user_heap guestが`alloc::format!`で組んだStringのstdout frame。
const USER_HEAP_STRING_FRAME: &[u8] = b"MCF1\x02\0\0\0\x1f\0\0\0heap vec len=4096 sum=25163776\n";
const USER_HEAP_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0e\0\0\0heap verified\n";
/// user_sleep guestが経過時間の検査を通した後のstdout frame。測った差は
/// 実行ごとに揺れるため、guestは出力しない。
const USER_SLEEP_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0f\0\0\0sleep verified\n";
/// user_dup guestがpipeから読んだchildの出力を自分のstdoutへ写したframe。
const USER_DUP_RELAYED_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0c\0\0\0spawn-child\n";
const USER_DUP_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0d\0\0\0dup verified\n";
/// argc=0で起動した`DOCS/ECHO.ELF`のargv[0]。pathのbasenameである。
const SPAWN_ARGS_BASENAME_FRAME: &[u8] = b"MCF1\x02\0\0\0\x08\0\0\0ECHO.ELF";
/// argc=3で起動した`DOCS/ECHO.ELF`が書くargvの3 frame。
const SPAWN_ARGS_ECHOARGS_FRAME: &[u8] = b"MCF1\x02\0\0\0\x08\0\0\0echoargs";
const SPAWN_ARGS_ALPHA_FRAME: &[u8] = b"MCF1\x02\0\0\0\x05\0\0\0alpha";
const SPAWN_ARGS_BETA_GAMMA_FRAME: &[u8] = b"MCF1\x02\0\0\0\x0a\0\0\0beta gamma";
const SPAWN_ARGS_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x14\0\0\0spawn args verified\n";
const ARGS_STDOUT_HELLO_FRAME: &[u8] = b"MCF1\x02\0\0\0\x05\0\0\0hello";
const ARGS_STDOUT_ALPHA_FRAME: &[u8] = b"MCF1\x02\0\0\0\x05\0\0\0alpha";
const ARGS_STDOUT_BRAVO_FRAME: &[u8] = b"MCF1\x02\0\0\0\x05\0\0\0bravo";
const USER_EXIT_STDOUT_FRAME: &[u8] = b"MCF1\x02\0\0\0\x03\0\0\0MK5";
const USER_EXIT_STDERR_FRAME: &[u8] = b"MCF1\x03\0\0\0\x03\0\0\0MK5";
const USER_EXIT_CONTROL_FRAME: &[u8] = b"MCF1\x04\0\0\0\x04\0\0\0\x2a\0\0\0";
const SHELL_PROMPT: &str = "minios> ";
const SHELL_SCRIPT: &[u8] =
    b"help\ninfo\nuptime\nmemory\nls\nls DOCS\ncat DOCS/NOTE.TXT\ncat Long File Name.txt\nrm Long File Name.txt\nls\ncat Long File Name.txt\nmkdir NEWDIR\nls\nrmdir DOCS\nrmdir NEWDIR\nls\nmv HELLO.TXT WORLD.TXT\nls\nmv WORLD.TXT HELLO.TXT\nmv DOCS NOTESD\nls\ncat NOTESD/NOTE.TXT\nmv NOTESD DOCS\nmv HELLO.TXT DOCS/MOVED.TXT\nls\ncat DOCS/MOVED.TXT\nmv DOCS/MOVED.TXT HELLO.TXT\nnot-a-command\nshutdown\n";
const SHELL_UPTIME_FORMAT: &str = "uptime: <number> ms";
const SHELL_TICKS_FORMAT: &str = "ticks: <number>";
const SHELL_MEMORY_FORMAT: &str = "memory: total=<number> allocated=<number> free=<number> pages";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestKind {
    Boot,
    Timer,
    Trap,
    Memory,
    Vm,
    Elf,
    UserEntry,
    UserTrap,
    UserSyscall,
    UserExit,
    KernelStack,
    Fdt,
    Heap,
    Virtio,
    Payload,
    File,
    FileFd,
    FileWrite,
    FileUnlink,
    FileSeek,
    FileRename,
    FileMkdir,
    FileSpawn,
    FileWaitpid,
    FileStat,
    FileReaddir,
    FileExec,
    FileFdinherit,
    FilePipe,
    UserHeap,
    UserSleep,
    UserDup,
    SpawnArgs,
    UserShell,
    PayloadArgs,
    PayloadStdin,
    Sched,
    SchedIo,
    SchedIoPartial,
    IrqUart,
    IrqBlk,
    NetArp,
    NetPing,
    NetUdp,
    NetSock,
    ProcFault,
    ProcKill,
    StackBudget,
    Shell,
    SmpBoot,
    SmpTimer,
    SmpIpi,
    SmpIrq,
    SmpHeap,
    SmpSched,
    SmpWake,
    SmpStack,
    SmpKill,
    SmpFour,
}

impl TestKind {
    /// QEMU実行の期限。起動遅延は許容しつつ、停止したguestを早期に診断する。
    /// QEMU起動とguest build直後のkernel起動はhost負荷で揺れるため、5秒で
    /// 踏んだ観測済みflakeを避けて10秒にする。全検査で同じ値である。
    pub fn deadline(self) -> Duration {
        let _ = self;
        Duration::from_secs(10)
    }

    /// hart数が検査の前提になっている`smp-*`の、そのhart数。これらは`--smp`の
    /// 指定に依らず常にこのhart数で起動する。`smp-four`は4、他の`smp-*`は2で
    /// ある。他の検査は`None`で、`--smp`のhart数で起動し、複数のhartでも同じ
    /// 結果になることを確かめる。
    pub fn fixed_harts(self) -> Option<usize> {
        match self {
            Self::SmpBoot
            | Self::SmpTimer
            | Self::SmpIpi
            | Self::SmpIrq
            | Self::SmpHeap
            | Self::SmpSched
            | Self::SmpWake
            | Self::SmpStack
            | Self::SmpKill => Some(2),
            Self::SmpFour => Some(4),
            _ => None,
        }
    }

    fn feature(self) -> &'static str {
        match self {
            Self::Boot => "qemu-test-boot",
            Self::Timer => "qemu-test-timer",
            Self::Trap => "qemu-test-trap",
            Self::Memory => "qemu-test-memory",
            Self::Vm => "qemu-test-vm",
            Self::Elf => "qemu-test-elf",
            Self::UserEntry => "qemu-test-user-entry",
            Self::UserTrap => "qemu-test-user-trap",
            Self::UserSyscall => "qemu-test-user-syscall",
            Self::UserExit => "qemu-test-user-exit",
            Self::KernelStack => "qemu-test-kernel-stack",
            Self::Fdt => "qemu-test-fdt",
            Self::Heap => "qemu-test-heap",
            Self::Virtio => "qemu-test-virtio",
            Self::Payload => unreachable!("the payload test boots the normal kernel"),
            Self::File => unreachable!("the file test boots the normal kernel"),
            Self::FileFd => unreachable!("the file-fd test boots the normal kernel"),
            Self::FileWrite => unreachable!("the file-write test boots the normal kernel"),
            Self::FileUnlink => {
                unreachable!("the file-unlink test boots the normal kernel")
            }
            Self::FileSeek => {
                unreachable!("the file-seek test boots the normal kernel")
            }
            Self::FileRename => {
                unreachable!("the file-rename test boots the normal kernel")
            }
            Self::FileMkdir => {
                unreachable!("the file-mkdir test boots the normal kernel")
            }
            Self::FileSpawn => {
                unreachable!("the file-spawn test boots the normal kernel")
            }
            Self::FileWaitpid => {
                unreachable!("the file-waitpid test boots the normal kernel")
            }
            Self::FileStat => {
                unreachable!("the file-stat test boots the normal kernel")
            }
            Self::FileReaddir => {
                unreachable!("the file-readdir test boots the normal kernel")
            }
            Self::FileExec => {
                unreachable!("the file-exec test boots the normal kernel")
            }
            Self::FileFdinherit => {
                unreachable!("the file-fdinherit test boots the normal kernel")
            }
            Self::FilePipe => {
                unreachable!("the file-pipe test boots the normal kernel")
            }
            Self::UserHeap => unreachable!("the user-heap test boots the normal kernel"),
            Self::UserSleep => unreachable!("the user-sleep test boots the normal kernel"),
            Self::UserDup => unreachable!("the user-dup test boots the normal kernel"),
            Self::SpawnArgs => unreachable!("the spawn-args test boots the normal kernel"),
            Self::UserShell => unreachable!("the user-shell test boots the normal kernel"),
            Self::PayloadArgs => unreachable!("the payload-args test boots the normal kernel"),
            Self::PayloadStdin => unreachable!("the payload-stdin test boots the normal kernel"),
            Self::Sched => unreachable!("the sched test boots the normal kernel"),
            Self::SchedIo => unreachable!("the sched-io test boots the normal kernel"),
            Self::SchedIoPartial => {
                unreachable!("the sched-io-partial test boots the normal kernel")
            }
            Self::IrqUart => "qemu-test-irq-uart",
            Self::IrqBlk => "qemu-test-irq-blk",
            Self::NetArp => "qemu-test-net-arp",
            Self::NetPing => "qemu-test-net-ping",
            Self::NetUdp | Self::NetSock => {
                unreachable!("net-udp/net-sock tests boot the normal kernel")
            }
            Self::ProcFault => unreachable!("proc-faultは通常kernelを使う"),
            Self::ProcKill => unreachable!("proc-killは通常kernelを使う"),
            Self::StackBudget => "qemu-test-stack-budget",
            Self::SmpBoot => "qemu-test-smp-boot",
            Self::SmpTimer => "qemu-test-smp-timer",
            Self::SmpIpi => "qemu-test-smp-ipi",
            Self::SmpIrq => "qemu-test-smp-irq",
            Self::SmpHeap => "qemu-test-smp-heap",
            Self::SmpSched => "qemu-test-smp-sched",
            Self::SmpWake => "qemu-test-smp-wake",
            Self::SmpStack => "qemu-test-smp-stack",
            Self::SmpKill => "qemu-test-smp-kill",
            // smp-schedと同じkernelで、4 hartと4 processにして同じmarkerを要求する。
            Self::SmpFour => "qemu-test-smp-sched",
            Self::Shell => unreachable!("the shell test boots the normal kernel"),
        }
    }

    fn marker(self) -> &'static str {
        match self {
            Self::Boot => BOOT_MARKER,
            Self::Timer => TIMER_MARKER,
            Self::Trap => TRAP_MARKER,
            Self::Memory => MEMORY_MARKER,
            Self::Vm => VM_MARKER,
            Self::Elf => ELF_MARKER,
            Self::UserEntry => USER_ENTRY_MARKER,
            Self::UserTrap => USER_TRAP_REJECTED_MARKER,
            Self::UserSyscall => USER_SYSCALL_MARKER,
            Self::UserExit => USER_EXIT_MARKER,
            Self::KernelStack => KERNEL_STACK_MARKER,
            Self::Fdt => FDT_MARKER,
            Self::Heap => HEAP_MARKER,
            Self::Virtio => VIRTIO_MARKER,
            Self::Payload => unreachable!("the payload test verifies raw control frames"),
            Self::File => unreachable!("the file test verifies raw control frames"),
            Self::FileFd => unreachable!("the file-fd test verifies raw control frames"),
            Self::FileWrite => {
                unreachable!("the file-write test verifies raw control frames")
            }
            Self::FileUnlink => {
                unreachable!("the file-unlink test verifies raw control frames")
            }
            Self::FileSeek => {
                unreachable!("the file-seek test verifies raw control frames")
            }
            Self::FileRename => {
                unreachable!("the file-rename test verifies raw control frames")
            }
            Self::FileMkdir => {
                unreachable!("the file-mkdir test verifies raw control frames")
            }
            Self::FileSpawn => {
                unreachable!("the file-spawn test verifies interleaved control frames")
            }
            Self::FileWaitpid => {
                unreachable!("the file-waitpid test verifies interleaved control frames")
            }
            Self::FileStat => {
                unreachable!("the file-stat test verifies raw control frames")
            }
            Self::FileReaddir => {
                unreachable!("the file-readdir test verifies raw control frames")
            }
            Self::FileExec => {
                unreachable!("the file-exec test verifies raw control frames")
            }
            Self::FileFdinherit => {
                unreachable!("the file-fdinherit test verifies interleaved control frames")
            }
            Self::FilePipe => {
                unreachable!("the file-pipe test verifies interleaved control frames")
            }
            Self::UserHeap => unreachable!("the user-heap test verifies raw control frames"),
            Self::UserSleep => unreachable!("the user-sleep test verifies raw control frames"),
            Self::UserDup => unreachable!("the user-dup test verifies raw control frames"),
            Self::SpawnArgs => unreachable!("the spawn-args test verifies raw control frames"),
            Self::UserShell => unreachable!("the user-shell test verifies raw control frames"),
            Self::PayloadArgs => unreachable!("the payload-args test verifies raw control frames"),
            Self::PayloadStdin => {
                unreachable!("the payload-stdin test verifies raw control frames")
            }
            Self::Sched => unreachable!("the sched test verifies interleaved control frames"),
            Self::SchedIo => {
                unreachable!("the sched-io test verifies a blocked reader's control frames")
            }
            Self::SchedIoPartial => {
                unreachable!("the sched-io-partial test verifies a split frame's control frames")
            }
            Self::IrqUart => {
                unreachable!("the irq-uart test verifies control frames and the irq marker")
            }
            Self::IrqBlk => {
                unreachable!("the irq-blk test verifies control frames and the irq marker")
            }
            Self::NetArp => NET_ARP_MARKER,
            Self::NetPing => NET_PING_MARKER,
            Self::NetUdp | Self::NetSock => {
                unreachable!("net-udp/net-sock verify raw control frames")
            }
            Self::ProcFault => unreachable!("proc-faultはcontrol frameを検証する"),
            Self::ProcKill => unreachable!("proc-killはcontrol frameを検証する"),
            Self::StackBudget => unreachable!("stack-budgetはcontrol frameとmarkerを検証する"),
            Self::Shell => unreachable!("the shell test verifies an interactive transcript"),
            Self::SmpBoot => SMP_BOOT_MARKER,
            Self::SmpTimer => SMP_TIMER_MARKER,
            Self::SmpIpi => SMP_IPI_MARKER,
            Self::SmpIrq => SMP_IRQ_MARKER,
            Self::SmpHeap => SMP_HEAP_MARKER,
            Self::SmpSched => unreachable!("smp-schedはcontrol frameとmarkerを検証する"),
            Self::SmpWake => unreachable!("smp-wakeはcontrol frameとmarkerを検証する"),
            Self::SmpStack => unreachable!("smp-stackはcontrol frameとmarkerを検証する"),
            Self::SmpKill => unreachable!("smp-killはcontrol frameとmarkerを検証する"),
            Self::SmpFour => unreachable!("smp-fourはcontrol frameとmarkerを検証する"),
        }
    }

    /// A marker that must never appear, proving a rejection test cannot
    /// masquerade as its success counterpart.
    fn forbidden_marker(self) -> Option<&'static str> {
        match self {
            Self::UserTrap => Some(USER_TRAP_OK_MARKER),
            // probeはsyscallの途中で止まるため、user-exitの完了markerは出ない。
            Self::KernelStack => Some(USER_EXIT_MARKER),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QemuError {
    Build(cargo::CargoError),
    Spawn {
        command: String,
        error: String,
    },
    Wait {
        command: String,
        error: String,
    },
    Failed {
        command: String,
        status: Option<i32>,
        output: String,
    },
    Bundle {
        stage: &'static str,
        error: String,
    },
    /// net-udpとnet-sockが使うhost側のUDP echoを立てられなかった。
    UdpEcho {
        address: String,
        stage: &'static str,
        error: String,
    },
    TimedOut {
        command: String,
        deadline: Duration,
        output: String,
    },
    MissingMarker {
        command: String,
        expected: &'static str,
        output: String,
    },
    ForbiddenMarker {
        command: String,
        forbidden: &'static str,
        output: String,
    },
    PayloadFrames {
        command: String,
        output: String,
    },
    MissingControlFrame {
        command: String,
        expected: &'static str,
        output: String,
    },
    MissingShellOutput {
        command: String,
        expected: &'static str,
        output: String,
    },
    /// QEMU検査が使い終えたdisk imageを、`fsck.fat`が問題として報告した。
    /// imageは調べられるよう`image`に残す。
    DiskCheck {
        command: String,
        image: PathBuf,
        report: String,
        output: String,
    },
}

impl fmt::Display for QemuError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Build(error) => error.fmt(formatter),
            Self::Spawn { command, error } => write!(
                formatter,
                "could not start QEMU:\ncommand: {command}\n{error}"
            ),
            Self::Wait { command, error } => write!(
                formatter,
                "could not wait for QEMU:\ncommand: {command}\n{error}"
            ),
            Self::Failed {
                command,
                status,
                output,
            } => write!(
                formatter,
                "QEMU exited with status {}:\ncommand: {command}\n{}",
                status
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "unknown".to_owned()),
                output.trim_end()
            ),
            Self::Bundle { stage, error } => write!(
                formatter,
                "could not build the QEMU test bundle ({stage}):\n{}",
                error.trim_end()
            ),
            Self::UdpEcho {
                address,
                stage,
                error,
            } => write!(
                formatter,
                "could not start the host UDP echo on {address} ({stage}):\n{}",
                error.trim_end()
            ),
            Self::TimedOut {
                command,
                deadline,
                output,
            } => write!(
                formatter,
                "QEMU test timed out after {:.3} seconds:\ncommand: {command}\n{}",
                deadline.as_secs_f64(),
                output.trim_end()
            ),
            Self::MissingMarker {
                command,
                expected,
                output,
            } => write!(
                formatter,
                "QEMU exited successfully but did not print {expected}:\ncommand: {command}\n{}",
                output.trim_end()
            ),
            Self::ForbiddenMarker {
                command,
                forbidden,
                output,
            } => write!(
                formatter,
                "QEMU test printed the forbidden marker {forbidden}:\ncommand: {command}\n{}",
                output.trim_end()
            ),
            Self::PayloadFrames { command, output } => write!(
                formatter,
                "QEMU payload run did not emit the expected control-frame sequence:\ncommand: {command}\n{}",
                output.trim_end()
            ),
            Self::MissingControlFrame {
                command,
                expected,
                output,
            } => write!(
                formatter,
                "QEMU user-exit output did not contain the ordered {expected}:\ncommand: {command}\n{}",
                output.trim_end()
            ),
            Self::MissingShellOutput {
                command,
                expected,
                output,
            } => write!(
                formatter,
                "QEMU shell transcript did not match expected line/position {expected:?}:\ncommand: {command}\n{}",
                output.trim_end()
            ),
            Self::DiskCheck {
                command,
                image,
                report,
                output,
            } => write!(
                formatter,
                "fsck.fat reported problems in the disk image the QEMU test used (kept at {}):\ncommand: {command}\n{}\nQEMU output:\n{}",
                image.display(),
                report.trim_end(),
                output.trim_end()
            ),
        }
    }
}

impl std::error::Error for QemuError {}

/// QEMU検査が使い終えたdisk imageを`fsck.fat -n`で確かめてから消す。kernelが
/// virtio-blk越しに書いたFAT32の構造を、kernelとは別の実装で照合する。
/// `fsck.fat`が問題を報告したimageは、後から調べられるよう消さずに残す。
fn finish_disk(
    disk: crate::disk::DiskImage,
    command: &str,
    output: &[u8],
) -> Result<(), QemuError> {
    match crate::disk::fsck(disk.path()) {
        Ok(()) => {
            disk.remove();
            Ok(())
        }
        Err(report) => Err(QemuError::DiskCheck {
            command: command.to_owned(),
            image: disk.keep(),
            report,
            output: output_text(output),
        }),
    }
}

pub fn run_kernel() -> Result<(), QemuError> {
    let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
    let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
        stage: "disk image",
        error,
    })?;
    let (mut command, command_line) = qemu_command_with_disk(&kernel, 1, disk.path());
    let status = command.status().map_err(|error| QemuError::Spawn {
        command: command_line.clone(),
        error: error.to_string(),
    })?;
    disk.remove();
    if status.success() {
        Ok(())
    } else {
        Err(QemuError::Failed {
            command: command_line,
            status: status.code(),
            output: String::new(),
        })
    }
}

/// user shellのdiskへ置くfileを`(disk上のpath, 中身)`で返す。`BIN/`には
/// `SHELL_TOOLS`の全toolのELFを、`DOCS/`には`head`と`tail`で先頭と末尾だけを読む
/// 100行の`LINES.TXT`と、`sh`で実行するscriptの`DEMO.SH`を置く。
fn shell_tool_files() -> Result<Vec<(&'static str, Vec<u8>)>, QemuError> {
    let mut files = crate::guest::SHELL_TOOLS
        .iter()
        .map(|&(path, bin)| Ok((path, built_bin_elf_bytes(bin)?)))
        .collect::<Result<Vec<_>, QemuError>>()?;
    files.push(("DOCS/LINES.TXT", crate::disk::lines_txt()));
    files.push(("DOCS/DEMO.SH", crate::disk::DEMO_SH.to_vec()));
    Ok(files)
}

/// user shellの`BIN/`へ`SHELL_TOOLS`の全toolを、`DOCS/`へ`LINES.TXT`と`DEMO.SH`を置いたdisk imageを作る。
/// `persist`が`Some(path)`なら、そのpathのimageを使うか新しく作り、終了後も
/// 残す。無ければtemp dirへ作り、終了時に消す。`cargo xtask sh`とuser-shell
/// 検査が同じ中身のimageを使う。
fn shell_tool_disk(persist: Option<&Path>) -> Result<crate::disk::DiskImage, QemuError> {
    let tools = shell_tool_files()?;
    let files: Vec<(&str, &[u8])> = tools
        .iter()
        .map(|(path, elf)| (*path, elf.as_slice()))
        .collect();
    let disk_error = |error| QemuError::Bundle {
        stage: "disk image",
        error,
    };
    let Some(path) = persist else {
        return crate::disk::DiskImage::create_with_files(&files).map_err(disk_error);
    };
    let (disk, created) =
        crate::disk::DiskImage::open_or_create(path, &files).map_err(disk_error)?;
    if created {
        eprintln!("created disk image {}", path.display());
    } else {
        eprintln!("using disk image {}", path.display());
    }
    Ok(disk)
}

/// user shell（`SH.ELF`）をboot payloadにしてQEMUを起動し、host端末とつなぐ。
///
/// shellは`-i`でpromptを出し、disk imageの`BIN`には`SHELL_TOOLS`を置く。
/// 端末から読んだbyte列は`Stdin` frameへ包んでUARTへ送り（端末のEOFは長さ0の
/// frame）、UARTから届く`Stdout`/`Stderr` frameのpayloadを端末の標準出力と
/// 標準エラーへ書く。Ready frameより前のfirmwareとkernelのboot logは表示せず、
/// Readyが来ないままQEMUが終わった場合だけ標準エラーへ出す。`Diagnostic`は
/// 標準エラーへ流す。shellがEOFか`exit`で終わるとkernelがQEMUを止め、
/// この関数も戻る。`disk`を渡すとそのpathのdisk imageを使って残すため、
/// shellで書いたfileを次の起動でも読める。
/// `harts`はQEMU `virt`のhart数で、2ならsecondary hartもuser processを実行する。
pub fn run_user_shell(disk: Option<&Path>, harts: usize) -> Result<(), QemuError> {
    use crate::console::{ConsoleEvent, FrameStream, stdin_frames};
    use std::io::Read;
    use std::sync::mpsc;

    let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
    let elf = built_bin_elf_bytes(crate::guest::GUEST_SH)?;
    let bundle =
        PayloadBundle::create_with(assemble_test_bundle(b"version=1\nname=sh\narg=-i\n", &elf)?)?;
    let disk = shell_tool_disk(disk)?;
    let (mut command, command_line) =
        qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| QemuError::Spawn {
            command: command_line.clone(),
            error: error.to_string(),
        })?;
    let mut uart_in = child.stdin.take().expect("QEMU stdin is piped");
    let mut uart_out = child.stdout.take().expect("QEMU stdout is piped");

    // 端末の入力はReady frameを受け取ってから送る。それより前はkernelが
    // Stdin frameを読み始めていない。
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        if ready_rx.recv().is_err() {
            return;
        }
        let mut terminal = std::io::stdin().lock();
        let mut chunk = [0u8; 1024];
        loop {
            // 読めなくなった端末はEOFと同じく扱い、shellへEOFを送る。
            let read: usize = terminal.read(&mut chunk).unwrap_or_default();
            if uart_in.write_all(&stdin_frames(&chunk[..read])).is_err() || read == 0 {
                return;
            }
            let _ = uart_in.flush();
        }
    });

    let mut stream = FrameStream::new();
    let mut ready_tx = Some(ready_tx);
    let mut boot_log = Vec::new();
    let mut chunk = [0u8; 4096];
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    loop {
        let read = uart_out.read(&mut chunk).unwrap_or(0);
        if read == 0 {
            break;
        }
        for event in stream.push(&chunk[..read]) {
            match event {
                ConsoleEvent::Frame(FrameKind::Stdout, payload) => {
                    let mut out = stdout.lock();
                    let _ = out.write_all(&payload);
                    let _ = out.flush();
                }
                ConsoleEvent::Text(payload) if ready_tx.is_some() => {
                    boot_log.extend_from_slice(&payload);
                }
                ConsoleEvent::Frame(FrameKind::Stderr | FrameKind::Diagnostic, payload)
                | ConsoleEvent::Text(payload) => {
                    let _ = stderr.lock().write_all(&payload);
                }
                ConsoleEvent::Frame(FrameKind::GuestError, payload) => {
                    let _ = writeln!(stderr.lock(), "\nguest error: {payload:?}");
                }
                ConsoleEvent::Frame(_, _) => {}
            }
        }
        if stream.is_ready()
            && let Some(tx) = ready_tx.take()
        {
            let _ = tx.send(());
        }
    }
    let status = child.wait().map_err(|error| QemuError::Wait {
        command: command_line.clone(),
        error: error.to_string(),
    })?;
    bundle.remove();
    disk.remove();
    if status.success() && ready_tx.is_none() {
        Ok(())
    } else {
        Err(QemuError::Failed {
            command: command_line,
            status: status.code(),
            output: String::from_utf8_lossy(&boot_log).into_owned(),
        })
    }
}

/// `kind`のQEMU testを`harts`個のhartを持つQEMU `virt`で実行する。
/// `smp-*`はhart数が前提の検査なので、`harts`によらず`fixed_harts`のhart数
/// （`smp-four`は4、他は2）で起動する。
pub fn run_test(kind: TestKind, harts: usize, deadline: Duration) -> Result<String, QemuError> {
    if kind == TestKind::Payload {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_payload_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::PayloadArgs {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_args()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_payload_args_result(
            &command_line,
            completed.status.code(),
            &completed.output,
        );
    }

    if kind == TestKind::PayloadStdin {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_stdin()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed =
            run_stdin_command(command, command_line.clone(), STDIN_TEST_FRAMES, deadline)?;
        bundle.remove();
        return verify_payload_stdin_result(
            &command_line,
            completed.status.code(),
            &completed.output,
        );
    }

    if kind == TestKind::UserHeap {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_user_heap()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_user_heap_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::UserSleep {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_user_sleep()?;
        // guestは実時刻がこの起点の直後にあることを確かめる。
        let (command, command_line) = with_rtc_base(
            qemu_command_with_payload(&kernel, harts, bundle.path()),
            USER_SLEEP_RTC_BASE,
        );
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_exact_frames(
            &command_line,
            completed.status.code(),
            &completed.output,
            &USER_SLEEP_EXPECTED_FRAMES,
        );
    }

    if kind == TestKind::UserDup {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_user_dup()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_exact_frames(
            &command_line,
            completed.status.code(),
            &completed.output,
            &USER_DUP_EXPECTED_FRAMES,
        );
    }

    if kind == TestKind::SpawnArgs {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_spawn_args()?;
        let echo = built_bin_elf_bytes(crate::guest::GUEST_PACKAGE)?;
        let disk =
            crate::disk::DiskImage::create_with_echo(&echo).map_err(|error| QemuError::Bundle {
                stage: "disk image",
                error,
            })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_exact_frames(
            &command_line,
            completed.status.code(),
            &completed.output,
            &SPAWN_ARGS_EXPECTED_FRAMES,
        );
    }

    if kind == TestKind::UserShell {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_user_shell()?;
        let disk = shell_tool_disk(None)?;
        // `ls -l`が出す更新日時を決めるため、RTCを分の頭から始める。scriptは
        // 数秒で終わるので、作ったfileの日時は同じ分に収まる。
        let (command, command_line) = with_rtc_base(
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path()),
            USER_SHELL_RTC_BASE,
        );
        let completed =
            run_stdin_command(command, command_line.clone(), &user_shell_stdin(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        let expected = user_shell_expected_frames();
        let expected: Vec<&[u8]> = expected.iter().map(Vec::as_slice).collect();
        return verify_exact_frames(
            &command_line,
            completed.status.code(),
            &completed.output,
            &expected,
        );
    }

    if kind == TestKind::File {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::FileFd {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_fd()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_fd_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::FileWrite {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_write()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_write_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::FileUnlink {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_unlink()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_unlink_result(
            &command_line,
            completed.status.code(),
            &completed.output,
        );
    }

    if kind == TestKind::FileRename {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_rename()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_rename_result(
            &command_line,
            completed.status.code(),
            &completed.output,
        );
    }

    if kind == TestKind::FileMkdir {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_mkdir()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_mkdir_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::FileSpawn {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_spawn()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_spawn_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::FileWaitpid {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_waitpid()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_waitpid_result(
            &command_line,
            completed.status.code(),
            &completed.output,
        );
    }

    if kind == TestKind::FileStat {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_stat()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_stat_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::FileReaddir {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_readdir()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_readdir_result(
            &command_line,
            completed.status.code(),
            &completed.output,
        );
    }

    if kind == TestKind::FileExec {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_exec()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_exec_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::FileFdinherit {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_fdinherit()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_fdinherit_result(
            &command_line,
            completed.status.code(),
            &completed.output,
        );
    }

    if kind == TestKind::FilePipe {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_pipe()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        let normal =
            verify_file_pipe_result(&command_line, completed.status.code(), &completed.output)?;

        // 同じkernelで、pipe待ちだけが残るdeadlock診断も確認する。
        let deadlock = PayloadBundle::create_deadlock()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, deadlock.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        deadlock.remove();
        let diagnostic =
            verify_deadlock_result(&command_line, completed.status.code(), &completed.output)?;
        return Ok(format!("{normal}{diagnostic}"));
    }

    if kind == TestKind::FileSeek {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file_seek()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_file_seek_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::ProcFault {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let waiter = built_bin_elf_bytes("minios-guest-proc-fault-wait")?;
        let fault = built_bin_elf_bytes("minios-guest-proc-fault")?;
        let single = PayloadBundle::create_with(assemble_test_bundle(
            b"version=1\nname=fault\narg=illegal\n",
            &fault,
        )?)?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, single.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        single.remove();
        let frames = collect_payload_frames(&completed.output);
        // OpenSBIのSystemFailure shutdownでもQEMUは0を返すため、GuestErrorで判定する。
        let single_ok = completed.status.code() == Some(0)
            && frames.as_ref().is_some_and(|frames| {
                frames.iter().any(|(kind, payload)| {
                    *kind == FrameKind::GuestError
                        && payload.starts_with(b"MiniOS user trap: scause=0x0000000000000002 ")
                }) && frames.last().is_some_and(|(kind, payload)| {
                    *kind == FrameKind::GuestError
                        && payload.starts_with(b"MiniOS payload: failed processes=1")
                }) && !frames
                    .iter()
                    .any(|(kind, _)| matches!(kind, FrameKind::Exit | FrameKind::ProcExit))
            });
        if !single_ok {
            return Err(QemuError::PayloadFrames {
                command: command_line,
                output: output_text(&completed.output),
            });
        }
        let survivor = built_bin_elf_bytes(crate::guest::GUEST_SCHED_B)?;
        let images = [
            crate::bundle::BundleImage {
                name: "waiter",
                args: &[],
                elf: &waiter,
            },
            crate::bundle::BundleImage {
                name: "illegal",
                args: &["illegal".to_owned()],
                elf: &fault,
            },
            crate::bundle::BundleImage {
                name: "store",
                args: &["store".to_owned()],
                elf: &fault,
            },
            crate::bundle::BundleImage {
                name: "survivor",
                args: &[],
                elf: &survivor,
            },
        ];
        let bytes =
            crate::bundle::build_multi_bundle(&images).map_err(|error| QemuError::Bundle {
                stage: "proc-fault bundle",
                error: error.to_string(),
            })?;
        let bundle = PayloadBundle::create_with(bytes.bytes().to_vec())?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_proc_fault_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::ProcKill {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let waiter = built_bin_elf_bytes("minios-guest-proc-kill-wait")?;
        let victim = built_bin_elf_bytes(crate::guest::GUEST_SCHED_R)?;
        let killer = built_bin_elf_bytes("minios-guest-proc-kill")?;
        let images = [
            crate::bundle::BundleImage {
                name: "waiter",
                args: &[],
                elf: &waiter,
            },
            crate::bundle::BundleImage {
                name: "blocked1",
                args: &[],
                elf: &victim,
            },
            crate::bundle::BundleImage {
                name: "blocked2",
                args: &[],
                elf: &victim,
            },
            crate::bundle::BundleImage {
                name: "killer",
                args: &[],
                elf: &killer,
            },
        ];
        let bytes =
            crate::bundle::build_multi_bundle(&images).map_err(|error| QemuError::Bundle {
                stage: "proc-kill bundle",
                error: error.to_string(),
            })?;
        let bundle = PayloadBundle::create_with(bytes.bytes().to_vec())?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_proc_kill_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::StackBudget {
        let kernel = cargo::build_kernel_for_test(kind.feature()).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_stack_budget_result(
            &command_line,
            completed.status.code(),
            &completed.output,
        );
    }

    if kind == TestKind::Sched {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_sched()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_sched_result(
            &command_line,
            harts,
            completed.status.code(),
            &completed.output,
        );
    }

    if kind == TestKind::SchedIo {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_sched_io()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed = run_sched_io_command(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_sched_io_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::SchedIoPartial {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_sched_io()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed = run_sched_io_partial_command(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_sched_io_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::IrqUart {
        let kernel = cargo::build_kernel_for_test(kind.feature()).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_sched_io()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed = run_sched_io_command(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_irq_uart_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::IrqBlk {
        let kernel = cargo::build_kernel_for_test(kind.feature()).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_file()?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) =
            qemu_command_with_payload_and_disk(&kernel, harts, bundle.path(), disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_irq_blk_result(&command_line, completed.status.code(), &completed.output);
    }

    if matches!(kind, TestKind::NetArp | TestKind::NetPing) {
        let kernel = cargo::build_kernel_for_test(kind.feature()).map_err(QemuError::Build)?;
        let (command, command_line) = qemu_command_with_net(&kernel, harts);
        return run_marker_test(kind, command, command_line, deadline);
    }

    if matches!(kind, TestKind::NetUdp | TestKind::NetSock) {
        let echo = UdpEcho::start()?;
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let bundle = if kind == TestKind::NetUdp {
            PayloadBundle::create_net_udp()?
        } else {
            PayloadBundle::create_net_sock()?
        };
        let (command, command_line) =
            qemu_command_with_payload_and_net(&kernel, harts, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        echo.stop();
        return if kind == TestKind::NetUdp {
            verify_net_udp_result(&command_line, completed.status.code(), &completed.output)
        } else {
            verify_net_sock_result(&command_line, completed.status.code(), &completed.output)
        };
    }

    if kind == TestKind::Shell {
        let kernel = cargo::build_kernel(false).map_err(QemuError::Build)?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) = qemu_command_with_disk(&kernel, harts, disk.path());
        let completed = run_shell_command(command, command_line.clone(), deadline)?;
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_shell_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::Virtio {
        let kernel = cargo::build_kernel_for_test(kind.feature()).map_err(QemuError::Build)?;
        let disk = crate::disk::DiskImage::create().map_err(|error| QemuError::Bundle {
            stage: "disk image",
            error,
        })?;
        let (command, command_line) = qemu_command_with_disk(&kernel, harts, disk.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        finish_disk(disk, &command_line, &completed.output)?;
        return verify_test_result(
            &command_line,
            kind,
            completed.status.code(),
            &completed.output,
        );
    }

    if matches!(kind, TestKind::SmpSched | TestKind::SmpFour) {
        let harts = kind
            .fixed_harts()
            .expect("smp-sched and smp-four fix their hart count");
        let kernel = cargo::build_kernel_for_test(kind.feature()).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_smp_sched(harts)?;
        let (command, command_line) = qemu_command_with_payload(&kernel, harts, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_smp_sched_result(
            &command_line,
            harts,
            completed.status.code(),
            &completed.output,
        );
    }

    if kind == TestKind::SmpWake {
        let kernel = cargo::build_kernel_for_test(kind.feature()).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_smp_wake()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, 2, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_smp_wake_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::SmpStack {
        let kernel = cargo::build_kernel_for_test(kind.feature()).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_smp_stack()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, 2, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_smp_stack_result(&command_line, completed.status.code(), &completed.output);
    }

    if kind == TestKind::SmpKill {
        let kernel = cargo::build_kernel_for_test(kind.feature()).map_err(QemuError::Build)?;
        let bundle = PayloadBundle::create_smp_kill()?;
        let (command, command_line) = qemu_command_with_payload(&kernel, 2, bundle.path());
        let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
        bundle.remove();
        return verify_smp_kill_result(&command_line, completed.status.code(), &completed.output);
    }

    if let Some(fixed) = kind.fixed_harts() {
        let kernel = cargo::build_kernel_for_test(kind.feature()).map_err(QemuError::Build)?;
        let (command, command_line) = qemu_command(&kernel, fixed);
        return run_marker_test(kind, command, command_line, deadline);
    }

    let kernel = cargo::build_kernel_for_test(kind.feature()).map_err(QemuError::Build)?;
    let (command, command_line) = qemu_command(&kernel, harts);
    run_marker_test(kind, command, command_line, deadline)
}

fn run_marker_test(
    kind: TestKind,
    command: Command,
    command_line: String,
    deadline: Duration,
) -> Result<String, QemuError> {
    let completed = run_command_with_capture(command, command_line.clone(), deadline)?;
    verify_test_result(
        &command_line,
        kind,
        completed.status.code(),
        &completed.output,
    )
}

fn run_shell_command(
    mut command: Command,
    command_line: String,
    deadline: Duration,
) -> Result<CompletedProcess, QemuError> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| QemuError::Spawn {
            command: command_line.clone(),
            error: error.to_string(),
        })?;
    let readers = LiveOutputReaders::start(&mut child);
    let started = Instant::now();

    if let Err(failure) = wait_for_output(&mut child, &readers, SHELL_PROMPT, started, deadline) {
        return finish_shell_failure(child, readers, command_line, deadline, failure);
    }

    let write_result = child
        .stdin
        .take()
        .expect("shell test stdin must be piped")
        .write_all(SHELL_SCRIPT);
    if let Err(error) = write_result {
        let cleanup = terminate_and_reap(&mut child);
        let mut output = readers.join().unwrap_or_else(|join_error| join_error);
        if let Err(cleanup_error) = cleanup {
            output.push_str("\nQEMU cleanup error: ");
            output.push_str(&cleanup_error);
        }
        return Err(QemuError::Wait {
            command: command_line,
            error: format!("could not write shell script: {error}\n{output}"),
        });
    }

    let remaining = deadline.saturating_sub(started.elapsed());
    match wait_until_exit(&mut child, remaining) {
        Ok(status) => {
            let raw = readers.join_raw().map_err(|error| QemuError::Wait {
                command: command_line.clone(),
                error,
            })?;
            Ok(CompletedProcess {
                status,
                output: raw,
            })
        }
        Err(failure) => {
            finish_shell_failure(child, readers, command_line, deadline, failure.into())
        }
    }
}

/// Ready frameを待ってStdin frame列を送り、終了まで出力を集める。
/// 入力の一括書き込み後にstdinを閉じるため、kernelはUART bufferから順に引く。
fn run_stdin_command(
    mut command: Command,
    command_line: String,
    input: &[u8],
    deadline: Duration,
) -> Result<CompletedProcess, QemuError> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| QemuError::Spawn {
            command: command_line.clone(),
            error: error.to_string(),
        })?;
    let readers = LiveOutputReaders::start(&mut child);
    let started = Instant::now();

    if let Err(failure) =
        wait_for_output(&mut child, &readers, PAYLOAD_READY_TEXT, started, deadline)
    {
        return finish_stdin_failure(child, readers, command_line, deadline, failure);
    }

    let write_result = child
        .stdin
        .take()
        .expect("stdin test stdin must be piped")
        .write_all(input);
    if let Err(error) = write_result {
        let cleanup = terminate_and_reap(&mut child);
        let mut output = readers.join().unwrap_or_else(|join_error| join_error);
        if let Err(cleanup_error) = cleanup {
            output.push_str("\nQEMU cleanup error: ");
            output.push_str(&cleanup_error);
        }
        return Err(QemuError::Wait {
            command: command_line,
            error: format!("could not write stdin frames: {error}\n{output}"),
        });
    }

    collect_process_output(
        child,
        move || readers.join_raw(),
        command_line,
        deadline,
        deadline.saturating_sub(started.elapsed()),
    )
}

/// sched-io検査の入力。`b3`を観測してから送る1 byteのStdin frame。
/// marker待ち後の送信なので、reader processは必ず一度blockする。
const SCHED_IO_STDIN_FRAME: &[u8] = b"MCF1\x07\0\0\0\x01\0\0\0z";

/// 分割送信の間にguestが前のchunkをconsumeするための待機時間。
/// scheduler loopは常時`stdin_pending`をpollするため、100 msあれば
/// 到着byteは必ずstagingへ吸い込まれる。
const SCHED_IO_PARTIAL_SETTLE: Duration = Duration::from_millis(100);

/// sched-io検査: Readyを待ち、quick processの`b3\n`が出力へ現れてから
/// Stdin frameを送り、終了まで出力を集める。readerがblock中に他processが
/// 進むことを`b3 < r2`の順序で検証するため、入力は必ずmarker観測後に送る。
fn run_sched_io_command(
    command: Command,
    command_line: String,
    deadline: Duration,
) -> Result<CompletedProcess, QemuError> {
    run_sched_io_script(
        command,
        command_line,
        deadline,
        &[(Some("b3\n"), SCHED_IO_STDIN_FRAME)],
    )
}

/// sched-io-partial検査: Stdin frameをheader途中と残りに分けて送る。
/// `b3`観測後に最初の5 byte（magic + kind、length未着）を送り、settleして
/// guestがpartial headerをconsume・再blockしたことを確実にしてから残りを送る。
/// 再開可能でないdecoderなら続きを先頭からdecodeしてdesync→fatalとなるため、
/// `r2`到達と正常終了がそのままresume経路の証明になる。
fn run_sched_io_partial_command(
    command: Command,
    command_line: String,
    deadline: Duration,
) -> Result<CompletedProcess, QemuError> {
    run_sched_io_script(
        command,
        command_line,
        deadline,
        &[
            (Some("b3\n"), &SCHED_IO_STDIN_FRAME[..5]),
            (Some("a1\n"), &SCHED_IO_STDIN_FRAME[5..]),
        ],
    )
}

/// `(marker, chunk)`列を順に送るsched-io系の実行。各chunkは対応するmarkerが
/// 出力へ現れてから書き込み、最後でなければ`SCHED_IO_PARTIAL_SETTLE`待って
/// guest側のconsumeを確実にする。
fn run_sched_io_script(
    mut command: Command,
    command_line: String,
    deadline: Duration,
    steps: &[(Option<&str>, &[u8])],
) -> Result<CompletedProcess, QemuError> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| QemuError::Spawn {
            command: command_line.clone(),
            error: error.to_string(),
        })?;
    let readers = LiveOutputReaders::start(&mut child);
    let started = Instant::now();

    if let Err(failure) =
        wait_for_output(&mut child, &readers, PAYLOAD_READY_TEXT, started, deadline)
    {
        return finish_stdin_failure(child, readers, command_line, deadline, failure);
    }

    let mut stdin = child
        .stdin
        .take()
        .expect("sched-io test stdin must be piped");
    for (index, (marker, chunk)) in steps.iter().enumerate() {
        // quick processの最終出力などのmarkerを待ってからstdinを送る。
        // この時点でreaderは必ずblock済みである。
        if let Some(marker) = marker
            && let Err(failure) = wait_for_output(&mut child, &readers, marker, started, deadline)
        {
            return finish_stdin_failure(child, readers, command_line, deadline, failure);
        }
        if let Err(error) = stdin.write_all(chunk) {
            let cleanup = terminate_and_reap(&mut child);
            let mut output = readers.join().unwrap_or_else(|join_error| join_error);
            if let Err(cleanup_error) = cleanup {
                output.push_str("\nQEMU cleanup error: ");
                output.push_str(&cleanup_error);
            }
            return Err(QemuError::Wait {
                command: command_line,
                error: format!("could not write stdin frames: {error}\n{output}"),
            });
        }
        if index + 1 < steps.len() {
            std::thread::sleep(SCHED_IO_PARTIAL_SETTLE);
        }
    }

    collect_process_output(
        child,
        move || readers.join_raw(),
        command_line,
        deadline,
        deadline.saturating_sub(started.elapsed()),
    )
}

fn finish_stdin_failure(
    mut child: Child,
    readers: LiveOutputReaders,
    command: String,
    deadline: Duration,
    failure: ShellFailure,
) -> Result<CompletedProcess, QemuError> {
    let cleanup = terminate_and_reap(&mut child);
    let mut output = readers.join().unwrap_or_else(|error| error);
    if let Err(cleanup_error) = cleanup {
        output.push_str("\nQEMU cleanup error: ");
        output.push_str(&cleanup_error);
    }
    match failure {
        ShellFailure::TimedOut => Err(QemuError::TimedOut {
            command,
            deadline,
            output,
        }),
        ShellFailure::Poll(error) => Err(QemuError::Wait {
            command,
            error: format!("{error}\n{output}"),
        }),
        ShellFailure::Exited => Err(QemuError::MissingControlFrame {
            command,
            expected: "READY",
            output,
        }),
    }
}

fn wait_for_output(
    child: &mut Child,
    readers: &LiveOutputReaders,
    expected: &str,
    started: Instant,
    deadline: Duration,
) -> Result<(), ShellFailure> {
    loop {
        if readers.contains(expected) {
            return Ok(());
        }
        match child.try_wait() {
            Ok(Some(_)) => return Err(ShellFailure::Exited),
            Ok(None) if started.elapsed() >= deadline => return Err(ShellFailure::TimedOut),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => return Err(ShellFailure::Poll(error.to_string())),
        }
    }
}

fn finish_shell_failure(
    mut child: Child,
    readers: LiveOutputReaders,
    command: String,
    deadline: Duration,
    failure: ShellFailure,
) -> Result<CompletedProcess, QemuError> {
    let cleanup = terminate_and_reap(&mut child);
    let mut output = readers.join().unwrap_or_else(|error| error);
    if let Err(error) = cleanup {
        output.push_str("\nQEMU cleanup error: ");
        output.push_str(&error);
    }
    match failure {
        ShellFailure::TimedOut => Err(QemuError::TimedOut {
            command,
            deadline,
            output,
        }),
        ShellFailure::Poll(error) => Err(QemuError::Wait {
            command,
            error: format!("{error}\n{output}"),
        }),
        ShellFailure::Exited => Err(QemuError::MissingShellOutput {
            command,
            expected: SHELL_PROMPT,
            output,
        }),
    }
}

#[derive(Debug)]
/// 終了したQEMUの出力。`raw`はstdoutの後にstderrを続けた生のbyte列で、
/// `output`はそれを表示と文字列の照合のためにUTF-8へ直したものである。
/// 直すときに不正な0x80以上のbyteは置換文字（3 byte）になる。長さが128から
/// 255 byteのcontrol frameは長さのbyteがそうなり、以降のframe境界がずれるため、
/// そうしたframeを読む検査は`raw`から読む。
struct CompletedProcess {
    status: ExitStatus,
    /// stdoutとstderrを届いた順に並べた生のbyte列。control frameのheaderには
    /// 0x80以上のbyteが入るため、文字列へ変換せずにverifierへ渡す。
    output: Vec<u8>,
}

fn run_command_with_capture(
    mut command: Command,
    command_line: String,
    deadline: Duration,
) -> Result<CompletedProcess, QemuError> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| QemuError::Spawn {
            command: command_line.clone(),
            error: error.to_string(),
        })?;
    let readers = OutputReaders::start(&mut child);
    collect_process_output(
        child,
        move || readers.join_raw(),
        command_line,
        deadline,
        deadline,
    )
}

/// `wait_until_exit`の共通末尾: 正常終了ならreader出力を回収し、timeout/poll
/// 失敗なら子processを止めて回収済み出力をerrorへ添える。
/// `join`はreader種別（`OutputReaders`/`LiveOutputReaders`）を吸収する
/// 一回限りのclosureである。
fn collect_process_output(
    mut child: Child,
    join: impl FnOnce() -> Result<Vec<u8>, String>,
    command_line: String,
    deadline: Duration,
    remaining: Duration,
) -> Result<CompletedProcess, QemuError> {
    match wait_until_exit(&mut child, remaining) {
        Ok(status) => {
            let raw = join().map_err(|error| QemuError::Wait {
                command: command_line.clone(),
                error,
            })?;
            Ok(CompletedProcess {
                status,
                output: raw,
            })
        }
        Err(WaitFailure::TimedOut) => {
            let cleanup = terminate_and_reap(&mut child);
            let mut output = joined_text(join());
            if let Err(cleanup_error) = cleanup {
                output.push_str("\nQEMU cleanup error: ");
                output.push_str(&cleanup_error);
            }
            Err(QemuError::TimedOut {
                command: command_line,
                deadline,
                output,
            })
        }
        Err(WaitFailure::Poll(error)) => {
            let cleanup = terminate_and_reap(&mut child);
            let output = joined_text(join());
            let cleanup = cleanup
                .err()
                .map(|error| format!("; cleanup also failed: {error}"))
                .unwrap_or_default();
            Err(QemuError::Wait {
                command: command_line,
                error: format!("{error}{cleanup}\n{output}"),
            })
        }
    }
}

/// 失敗の診断へ添える出力。readerの回収に失敗したときはその理由を返す。
fn joined_text(joined: Result<Vec<u8>, String>) -> String {
    joined
        .map(|raw| output_text(&raw))
        .unwrap_or_else(|error| error)
}

enum WaitFailure {
    TimedOut,
    Poll(String),
}

enum ShellFailure {
    TimedOut,
    Poll(String),
    Exited,
}

impl From<WaitFailure> for ShellFailure {
    fn from(failure: WaitFailure) -> Self {
        match failure {
            WaitFailure::TimedOut => Self::TimedOut,
            WaitFailure::Poll(error) => Self::Poll(error),
        }
    }
}

struct LiveOutputReaders {
    output: Arc<Mutex<Vec<u8>>>,
    stdout: thread::JoinHandle<io::Result<()>>,
    stderr: thread::JoinHandle<io::Result<()>>,
}

impl LiveOutputReaders {
    fn start(child: &mut Child) -> Self {
        let stdout = child.stdout.take().expect("stdout must be piped");
        let stderr = child.stderr.take().expect("stderr must be piped");
        let output = Arc::new(Mutex::new(Vec::new()));
        Self {
            stdout: spawn_live_reader(stdout, Arc::clone(&output)),
            stderr: spawn_live_reader(stderr, Arc::clone(&output)),
            output,
        }
    }

    fn contains(&self, expected: &str) -> bool {
        let output = self.output.lock().expect("live output mutex poisoned");
        has_text(&output, expected)
    }

    fn join(self) -> Result<String, String> {
        self.join_raw().map(|raw| output_text(&raw))
    }

    /// 読み終えたstdoutとstderrを、届いた順に並べた生のbyte列。
    fn join_raw(self) -> Result<Vec<u8>, String> {
        join_live_reader(self.stdout)?;
        join_live_reader(self.stderr)?;
        let output = self.output.lock().map_err(|error| error.to_string())?;
        Ok(output.clone())
    }
}

fn spawn_live_reader(
    mut stream: impl Read + Send + 'static,
    output: Arc<Mutex<Vec<u8>>>,
) -> thread::JoinHandle<io::Result<()>> {
    thread::spawn(move || {
        let mut chunk = [0_u8; 1024];
        loop {
            let read = stream.read(&mut chunk)?;
            if read == 0 {
                return Ok(());
            }
            output
                .lock()
                .expect("live output mutex poisoned")
                .extend_from_slice(&chunk[..read]);
        }
    })
}

fn join_live_reader(reader: thread::JoinHandle<io::Result<()>>) -> Result<(), String> {
    reader
        .join()
        .map_err(|_| "live output reader thread panicked".to_owned())?
        .map_err(|error| error.to_string())
}

fn wait_until_exit(child: &mut Child, deadline: Duration) -> Result<ExitStatus, WaitFailure> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if started.elapsed() >= deadline => return Err(WaitFailure::TimedOut),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => return Err(WaitFailure::Poll(error.to_string())),
        }
    }
}

fn terminate_and_reap(child: &mut Child) -> Result<(), String> {
    let kill_error = child.kill().err().map(|error| error.to_string());
    match child.wait() {
        Ok(_) => Ok(()),
        Err(wait_error) => {
            let _ = child.kill();
            let retry_wait = child.wait().err().map(|error| error.to_string());
            Err(format!(
                "kill error: {}; wait error: {}; retry wait error: {}",
                kill_error.unwrap_or_else(|| "none".to_owned()),
                wait_error,
                retry_wait.unwrap_or_else(|| "none".to_owned())
            ))
        }
    }
}

struct OutputReaders {
    stdout: thread::JoinHandle<io::Result<Vec<u8>>>,
    stderr: thread::JoinHandle<io::Result<Vec<u8>>>,
}

impl OutputReaders {
    fn start(child: &mut Child) -> Self {
        let stdout = child.stdout.take().expect("stdout must be piped");
        let stderr = child.stderr.take().expect("stderr must be piped");
        Self {
            stdout: thread::spawn(move || read_stream(stdout)),
            stderr: thread::spawn(move || read_stream(stderr)),
        }
    }

    /// stdoutの後にstderrを続けた生のbyte列。
    fn join_raw(self) -> Result<Vec<u8>, String> {
        let mut output = join_reader(self.stdout)?;
        output.extend(join_reader(self.stderr)?);
        Ok(output)
    }
}

fn read_stream(mut stream: impl io::Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn join_reader(reader: thread::JoinHandle<io::Result<Vec<u8>>>) -> Result<Vec<u8>, String> {
    reader
        .join()
        .map_err(|_| "output reader thread panicked".to_owned())?
        .map_err(|error| error.to_string())
}

fn qemu_command_with_payload(kernel: &Path, harts: usize, bundle: &Path) -> (Command, String) {
    let mut args = qemu_args(kernel, harts);
    args.push("-device".to_owned());
    args.push(format!(
        "loader,file={},addr=0x87800000,force-raw=on",
        bundle.display()
    ));
    let command_line = render_command(QEMU_PROGRAM, &args);
    let mut command = Command::new(QEMU_PROGRAM);
    command.args(&args);
    (command, command_line)
}

/// payload検査で期待されるcontrol frame列 (Ready→spawned→stdout→stderr→Exit→cleanup)。
const PAYLOAD_EXPECTED_FRAMES: [&[u8]; 6] = [
    PAYLOAD_READY_FRAME,
    PAYLOAD_SPAWNED_HELLO_FRAME,
    PAYLOAD_STDOUT_FRAME,
    PAYLOAD_STDERR_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// payload-args検査で期待されるcontrol frame列 (Ready→spawned→argv echo×3→Exit→cleanup)。
const PAYLOAD_ARGS_EXPECTED_FRAMES: [&[u8]; 7] = [
    PAYLOAD_READY_FRAME,
    PAYLOAD_SPAWNED_HELLO_FRAME,
    ARGS_STDOUT_HELLO_FRAME,
    ARGS_STDOUT_ALPHA_FRAME,
    ARGS_STDOUT_BRAVO_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// payload-stdin検査で期待されるcontrol frame列 (Ready→spawned→echo→echo→Exit→cleanup)。
const PAYLOAD_STDIN_EXPECTED_FRAMES: [&[u8]; 6] = [
    PAYLOAD_READY_FRAME,
    PAYLOAD_SPAWNED_STDIN_CAT_FRAME,
    STDIN_STDOUT_AB_FRAME,
    STDIN_STDOUT_CDEF_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// net-udp検査で期待されるcontrol frame列。guestがUDP socketを開いて
/// host側echo（`UdpEcho`）と往復し、payloadと送信元を検証してから出力する。
const NET_UDP_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    NET_UDP_SPAWNED_FRAME,
    NET_UDP_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// file検査で期待されるcontrol frame列 (Ready→spawned→file内容→Exit→cleanup)。
const FILE_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    FILE_SPAWNED_FRAME,
    FILE_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// file-fd検査で期待されるcontrol frame列。guestがopen/分割read/closeと
/// errno経路を通してから同じ内容を出力する。
const FILE_FD_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    FILE_FD_SPAWNED_FRAME,
    FILE_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// file-write検査で期待されるcontrol frame列。guestがcreate/write/close/
/// 再open/再readの経路を通してから、書いた内容をstdoutへ出力する。
const FILE_WRITE_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    FILE_WRITE_SPAWNED_FRAME,
    FILE_WRITE_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// file-unlink検査で期待されるcontrol frame列。guestがcreate/write/
/// unlink/fd失効/再作成の経路を通してから、読み戻した内容をstdoutへ
/// 出力する。
const FILE_UNLINK_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    FILE_UNLINK_SPAWNED_FRAME,
    FILE_UNLINK_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// file-seek検査で期待されるcontrol frame列。guestがpread/pwrite/lseekの
/// 位置指定I/O経路を通してから、検証済みの旨をstdoutへ出力する。
const FILE_SEEK_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    FILE_SEEK_SPAWNED_FRAME,
    FILE_SEEK_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// file-rename検査で期待されるcontrol frame列。guestがrename/fd継続/
/// 置き換え/errnoの経路を通してから、検証済みの旨をstdoutへ出力する。
const FILE_RENAME_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    FILE_RENAME_SPAWNED_FRAME,
    FILE_RENAME_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// file-mkdir検査で期待されるcontrol frame列。guestがmkdir/中身file/
/// ENOTEMPTY/nested/削除の経路を通してから、検証済みの旨をstdoutへ出力する。
const FILE_MKDIR_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    FILE_MKDIR_SPAWNED_FRAME,
    FILE_MKDIR_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// file-waitpid検査で期待されるcontrol frame列。parentがwaitpidで
/// blockするため、childのstdoutとExitはparentの`waitpid verified`と
/// Exitより必ず先に出る＝順序が確定的でexact照合がblockingの直接証拠
/// になる。
const FILE_WAITPID_EXPECTED_FRAMES: [&[u8]; 7] = [
    PAYLOAD_READY_FRAME,
    FILE_WAITPID_SPAWNED_FRAME,
    FILE_WAITPID_CHILD_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    FILE_WAITPID_PARENT_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// user-heap検査で期待されるcontrol frame列。guestがsbrkの初期break・
/// Vecの複数page成長・errno経路を確かめ、formatしたStringと検証済みの
/// 旨をstdoutへ出力する。
const USER_HEAP_EXPECTED_FRAMES: [&[u8]; 6] = [
    PAYLOAD_READY_FRAME,
    USER_HEAP_SPAWNED_FRAME,
    USER_HEAP_STRING_FRAME,
    USER_HEAP_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// user-sleep検査で期待されるcontrol frame列。guestがclockの差・yield・
/// sleep(0)を確かめ、検証済みの旨をstdoutへ出力する。
const USER_SLEEP_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    USER_SLEEP_SPAWNED_FRAME,
    USER_SLEEP_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// user-dup検査で期待されるcontrol frame列。childのstdoutは`dup2`で
/// pipeへ向いているためconsoleへ出ず、childのExitの後にparentが
/// pipeから読んで写した`spawn-child`が来る。childが直接consoleへ
/// 書いていればこの順序にはならない。
const USER_DUP_EXPECTED_FRAMES: [&[u8]; 7] = [
    PAYLOAD_READY_FRAME,
    USER_DUP_SPAWNED_FRAME,
    PAYLOAD_EXIT_FRAME,
    USER_DUP_RELAYED_FRAME,
    USER_DUP_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// spawn-args検査で期待されるcontrol frame列。誤ったargvのspawnは
/// childを作らないためframeを出さない。argc=0のchildはbasenameだけを、
/// argc=3のchildは渡したargvを順に書き、どちらも42で終了する。
/// parentは各childを`waitpid`してから検証済みの旨を出す。
const SPAWN_ARGS_EXPECTED_FRAMES: [&[u8]; 11] = [
    PAYLOAD_READY_FRAME,
    SPAWN_ARGS_SPAWNED_FRAME,
    SPAWN_ARGS_BASENAME_FRAME,
    PAYLOAD_EXIT_FRAME,
    SPAWN_ARGS_ECHOARGS_FRAME,
    SPAWN_ARGS_ALPHA_FRAME,
    SPAWN_ARGS_BETA_GAMMA_FRAME,
    PAYLOAD_EXIT_FRAME,
    SPAWN_ARGS_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// user shellが受け付ける1行の上限（`guest/src/bin/sh/syntax.rs`の`LINE_MAX`）。
const USER_SHELL_LINE_MAX: usize = 256;

/// 改行を除いて上限ちょうどの行。built-inの`cd /`の後を空白で埋めており、
/// shellは何もframeを出さずに実行する。
const USER_SHELL_LINE_AT_LIMIT: [u8; USER_SHELL_LINE_MAX + 1] = {
    let mut line = [b' '; USER_SHELL_LINE_MAX + 1];
    line[0] = b'c';
    line[1] = b'd';
    line[3] = b'/';
    line[USER_SHELL_LINE_MAX] = b'\n';
    line
};

/// 改行を除いて上限を1 byte超える行。shellは改行まで読み捨て、実行せずに
/// stderrへ1行出す。
const USER_SHELL_LINE_OVER_LIMIT: [u8; USER_SHELL_LINE_MAX + 2] = {
    let mut line = [b'x'; USER_SHELL_LINE_MAX + 2];
    line[USER_SHELL_LINE_MAX + 1] = b'\n';
    line
};

/// 改行を除いて上限を1 byte超え、改行のないままEOFになる最終行。shellは
/// 実行せずにstderrへ1行出す。
const USER_SHELL_LAST_LINE_OVER_LIMIT: [u8; USER_SHELL_LINE_MAX + 1] =
    [b'x'; USER_SHELL_LINE_MAX + 1];

/// user-shell検査でshellへ送るscript。Stdin frame 1個ずつの中身で、
/// 1 frameに2行を詰めた場合と、1行を2 frameへ分けた場合を含める。
const USER_SHELL_SCRIPT: [&[u8]; 105] = [
    b"echo hello world\ncat HELLO.TXT\n",
    b"cat HELLO",
    b".TXT | wc\n",
    // 小文字だけの8.3名はLFNなしで作られ、一覧でも小文字のまま出る。
    b"echo redirected > out.txt\n",
    b"cat out.txt\n",
    // `-l`はsize・更新日時付きの長い形。fixtureの日時は1980-01-01に固定され、
    // scriptが作ったfileはRTCの起点の分になる。
    b"ls -l HELLO.TXT out.txt DOCS/NOTE.TXT\n",
    b"wc < HELLO.TXT\n",
    // file引数の合計は、fileごとの行数、単語数、byte数の和になる。
    b"wc HELLO.TXT DOCS/NOTE.TXT\n",
    // `-l`、`-w`、`-c`は出す数を選ぶ。1語へまとめても分けてもよく、順は常に行数、単語数、byte数。
    b"wc -l DOCS/LINES.TXT; wc -cw HELLO.TXT; wc -c -l < DOCS/NOTE.TXT\n",
    // `ls`は1行1件で書くため、`BIN`のtoolの数を数えられる。
    b"ls /BIN | wc -l\n",
    // 読めない引数は使い方を出して2で終わる。`--`の後ろの語は`-`で始まってもfileの名前になる。
    b"wc -x; echo $?; wc -- -l; echo $?\n",
    b"echo a b c | cat | wc\n",
    // shellを含めprocess tableの上限8個ちょうどを使う7段と、8段の拒否。
    b"echo a b c | cat | cat | cat | cat | cat | wc\n",
    b"echo a | cat | cat | cat | cat | cat | cat | wc\n",
    // `head`は先頭の行だけを出す（既定は10行）。file引数が複数なら見出しを付ける。
    b"head -n 2 DOCS/LINES.TXT\n",
    b"head < HELLO.TXT\n",
    b"head -n 1 HELLO.TXT DOCS/NOTE.TXT\n",
    // 読み手の`head`が2行を出して先に終わると、書き手の`cat`は次の`write`で
    // `EPIPE`を受け取り、何も出さずに141で終わる。pipelineの終了statusは最後の`head`の0。
    b"cat DOCS/LINES.TXT | head -n 2; echo $?\n",
    // `println!`で書く`ls`も同じく141で終わる。`ls -l DOCS BIN`の出力（約700 byte）は、
    // pipeの容量と`head`が1回のreadで受け取る量の和（512 byte）より長い。
    b"ls -l DOCS BIN | head -n 1\n",
    b"head -n x\n",
    // `tail`は最後の行だけを出す（既定は10行）。最後の行は入力の終わりまで決まらないため、
    // 900 byteの`LINES.TXT`もEOFまで読み、読みながら前の行を捨てる。pipelineでは前段の
    // 書き手が終わってEOFが届いてから書く。開けないfileがあれば最後に1で終わり、
    // 出す行が無い`-n 0`は長さ0のStdout frameも書かない。
    b"tail DOCS/LINES.TXT; cat DOCS/LINES.TXT | tail -n 2\n",
    b"tail -n 1 DOCS/LINES.TXT DOCS/NOTE.TXT nosuch.txt; echo $?\n",
    b"tail -n 0 HELLO.TXT; tail -n\n",
    // 4,500 byteの最後の500行は、kernelが1回の`write`で受け取る4,096 byteを超える。
    // `tail`はそれを分けて書き、`wc`が全部を数える。
    b"cat DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT | tail -n 500 | wc\n",
    // `grep`はpatternを含む行を出す。複数fileなら`名前:`を付け、`-v`は含まない行を選ぶ。
    // 1行ずつ書くため、前段の終了とframeの順が揺れないよう`grep`をpipelineの先頭に置く。
    b"grep note DOCS/NOTE.TXT\n",
    b"grep vir < HELLO.TXT\n",
    b"grep o HELLO.TXT DOCS/NOTE.TXT\n",
    b"grep -v line DOCS/LINES.TXT; echo $?\n",
    b"grep 05 DOCS/LINES.TXT | wc\n",
    b"grep x nosuch.txt; echo $?\n",
    b"grep\n",
    // `sort`は全fileの行をつないでbyte順に並べ、`-r`は逆順にし、`-u`は同じ行を1行に
    // まとめる。並べるには全ての行が要るため、EOFまで読んでから1回で書く。
    // 900 byteの出力は、`ls -l DOCS BIN | head -n 1`と同じく`head`の後に`EPIPE`を受け取る。
    b"sort DOCS/NOTE.TXT HELLO.TXT; sort -r HELLO.TXT DOCS/NOTE.TXT\n",
    b"cat DOCS/NOTE.TXT HELLO.TXT DOCS/NOTE.TXT | sort -u\n",
    b"sort -ru DOCS/LINES.TXT DOCS/LINES.TXT | head -n 2\n",
    // 入力の合計は64 KiBまで。7,200 byteの`big.txt`を10回つなぐと超え、開けないfileと
    // 同じく何も出さずに2で終わる。
    b"cat DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT > big.txt\n",
    b"sort big.txt big.txt big.txt big.txt big.txt big.txt big.txt big.txt big.txt big.txt; echo $?\n",
    b"sort HELLO.TXT nosuch.txt; echo $?; rm big.txt; sort -x\n",
    // `uniq`は続く同じ行を1行にまとめ、`-c`は続いた回数を7桁の右寄せで付ける。間に別の行が
    // あればまとめないため、全体で数えるには`sort`の後に置く。出力は4 KiB溜まるごとと
    // 入力の終わりに書くため、500行の4,500 byteは途中で1回書いてから残りを書く。
    b"cat DOCS/NOTE.TXT DOCS/NOTE.TXT HELLO.TXT DOCS/NOTE.TXT | uniq\n",
    b"cat DOCS/NOTE.TXT DOCS/NOTE.TXT HELLO.TXT DOCS/NOTE.TXT | uniq -c\n",
    b"sort DOCS/LINES.TXT DOCS/LINES.TXT | uniq -c | head -n 2\n",
    b"cat DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT | uniq | wc\n",
    b"uniq -c HELLO.TXT; uniq nosuch.txt; echo $?; uniq a b; echo $?\n",
    // `2> file`はそのcommandのstderrだけをfileへ、`2>&1`はstdoutの行き先（ここでは
    // 次段へのpipe）へ、`>&2`はstdoutをstderrへ向ける。redirectは左から順に効くため、
    // `2>&1 > file`のstderrは元のstdout（console）へ出る。
    b"grep x nosuch.txt 2> err.txt | wc; cat err.txt\n",
    b"grep x nosuch.txt 2>&1 | wc\n",
    b"echo to stderr >&2\n",
    b"grep x nosuch.txt 2>&1 > out2.txt; cat out2.txt; rm err.txt out2.txt\n",
    // 引用符で囲まない語の`*`（0文字以上）と`?`（1文字）は、最後の要素に合う名前を
    // 名前順に並べた語へ展開される。大文字と小文字は区別せず、空白を含む名前も1語のまま渡る。
    b"ls *.txt; echo DOCS/*.TXT; cat DOCS/N?TE.TXT\n",
    // 引用符で囲んだ語と、合う名前の無い語はそのまま残る。built-inの引数も展開される。
    b"echo '*.TXT' *.xyz; cd D*; pwd; cd /\n",
    // 展開でcommandの語が上限（17個）を超えれば、何も起動せずに2を返す。
    b"echo /BIN/* /BIN/*; echo $?\n",
    // 引用符の外で語の先頭にある`#`から行末まではcomment。語の途中の`#`は文字のまま残る。
    b"# comment only\n",
    b"echo a#b # trailing comment\n",
    // `sh FILE`はfileをscriptとして1行ずつ実行し、`exit`かEOFで終わる。EOFでは
    // 最後に実行したcommandの終了statusを返す。
    b"sh DOCS/DEMO.SH; echo $?\n",
    // scriptの出力をfileへredirectすると、scriptのcommandはどれも外のshellが
    // 開いた1個のopen file descriptionを共有するので、出力は上書きし合わずに並ぶ。
    b"sh DOCS/DEMO.SH > demo.txt; cat demo.txt; rm demo.txt\n",
    b"echo false > f.sh\n",
    b"sh f.sh; echo $?\n",
    b"rm f.sh\n",
    b"sh nosuch.sh\n",
    // fileの後ろの引数は`$1`から`$9`、個数は`$#`、fileのpathは`$0`になる。引用符で
    // 囲んだ語は外のshellでは置き換わらず、そのままscriptへ書かれる。
    b"echo 'echo $0 $# $2 $3 $1' > a.sh\n",
    b"sh a.sh x 'y z'\n",
    b"echo 'echo hi > $1' > b.sh\n",
    b"sh b.sh got.txt; cat got.txt\n",
    // redirect先の`$1`が無ければ何も起動せず、ambiguous redirectで2を返す。
    b"sh b.sh; echo $?\n",
    b"rm a.sh b.sh got.txt\n",
    // 8.3へ正規化できない名前はLFNで作られ、同じ名前で読み戻せる。
    b"echo saved > notes.backup\n",
    b"cat notes.backup\n",
    // 引用符で囲んだ語は空白や演算子を含む1語になる。
    b"echo \"quoted words\" > \"my notes.txt\"\n",
    b"cat 'my notes.txt'\n",
    b"rm \"my notes.txt\"\n",
    b"echo \"a | b\"\n",
    b"echo \"oops\n",
    // 1行は256 byteまで。上限ちょうどの行は実行され、1 byte超える行は拒否される。
    &USER_SHELL_LINE_AT_LIMIT,
    &USER_SHELL_LINE_OVER_LIMIT,
    // 日本語の名前はLFNのUCS-2で作られ、UTF-8のまま一覧と読み戻しができる。
    "echo こんにちは > メモ.txt\n".as_bytes(),
    b"ls\n",
    "cat メモ.txt\n".as_bytes(),
    "rm メモ.txt\n".as_bytes(),
    // `cp`は内容を写し、既存のdirectoryへは同じ名前で写す。同じfileへの`cp`も、
    // 一時fileへ写してから置き換えるため内容を失わない。
    b"cp HELLO.TXT copy.txt; cp copy.txt ./copy.txt; cat copy.txt\n",
    b"cp copy.txt DOCS; cat DOCS/copy.txt; rm copy.txt DOCS/copy.txt\n",
    b"cp nosuch.txt copy.txt; echo $?\n",
    b"cp\n",
    // file操作のtool。LFN名へのmoveと一覧、片付け後のrootを確かめる。
    // `cd`の後は相対pathも、spawnしたtoolのpathも作業directory基準になる。
    b"mkdir work\n",
    b"mv notes.backup work/saved.notes\n",
    b"cd work\n",
    b"pwd\n",
    b"ls\n",
    b"cat saved.notes\n",
    b"rm saved.notes\n",
    b"cd ..\n",
    b"pwd\n",
    b"rmdir work\n",
    b"ls\n",
    b"cd nosuchdir\n",
    b"rm nosuch.txt\n",
    // `$?`は直前の終了status。`;`・`&&`・`||`は同じ優先度で左から評価し、
    // 引用符の中の区切りと`$?`は文字のまま残る。
    b"echo $?\n",
    b"false && echo no || echo yes\n",
    b"echo a; echo b\n",
    b"echo \"a;b && c\" '$?'\n",
    // `&`は待たずに次へ進み、`wait`がまとめて待つ。backgroundの`cat`は
    // 閉じたpipeからEOFを読むため、残りのscriptをstdinから奪わない。
    b"sleep 1 & echo now\n",
    b"wait\n",
    b"cat &\n",
    b"wait\n",
    b"cd / &\n",
    // built-inの`kill`が`$!`（直前にbackgroundで起動したpid）へ終了を要求し、
    // `wait $!`がその終了code 75（`EXIT_CODE_KILLED`）を`$?`へ残す。
    b"sleep 5 & kill $!; wait $!; echo $?\n",
    b"nosuch\n",
    // 改行のないままEOFになる最終行も、上限を超えれば実行せずに知らせる。
    &USER_SHELL_LAST_LINE_OVER_LIMIT,
];

fn control_frame(kind: FrameKind, payload: &[u8]) -> Vec<u8> {
    let mut frame = FrameHeader {
        kind,
        payload_len: payload.len() as u32,
    }
    .encode()
    .to_vec();
    frame.extend_from_slice(payload);
    frame
}

/// scriptのStdin frame列と、末尾のEOF（長さ0のStdin frame）。
fn user_shell_stdin() -> Vec<u8> {
    let mut input = Vec::new();
    for chunk in USER_SHELL_SCRIPT.iter().chain([&&b""[..]]) {
        input.extend(control_frame(FrameKind::Stdin, chunk));
    }
    input
}

/// user-shell検査で期待されるcontrol frame列。
///
/// shellはcommandを1行ずつ実行し、childを起動順に`waitpid`してから次の
/// 行を読むため、行の間で出力が混ざらない。pipelineではconsoleへ書くのは
/// 最後のcommandだけで、前段はpipeへ書く。最後のcommandはEOFを読んで
/// から出力するが、EOFは前段が全員終了してwrite端が消えた後にしか来ない。
/// このため前段のExitは必ず最後のcommandの出力より前に並ぶ。Exit frameは
/// pidを含まず全員0で終わるので、前段同士の終了順はframe列に現れない。
/// `head`のように前段より先に終わる読み手では、前段の書き手は読み手の
/// read端が消えた後にしか`EPIPE`を受け取れないため、読み手のExitが書き手の
/// Exit（141）より前に並ぶ。
/// これらにより、並行に走るpipelineでもframe列はexact照合できる。
fn user_shell_expected_frames() -> Vec<Vec<u8>> {
    let stdout = |text: &[u8]| control_frame(FrameKind::Stdout, text);
    let exit = || control_frame(FrameKind::Exit, &0u32.to_le_bytes());
    vec![
        PAYLOAD_READY_FRAME.to_vec(),
        control_frame(
            FrameKind::Diagnostic,
            b"MiniOS sched: spawned pid=0 name=sh\n",
        ),
        // echo hello world
        stdout(b"hello world\n"),
        exit(),
        // cat HELLO.TXT
        stdout(crate::disk::HELLO_TXT),
        exit(),
        // cat HELLO.TXT | wc
        exit(),
        stdout(b"1 3 18\n"),
        exit(),
        // echo redirected > out.txt
        exit(),
        // cat out.txt
        stdout(b"redirected\n"),
        exit(),
        // ls -l HELLO.TXT out.txt DOCS/NOTE.TXT
        stdout(b"-       18 1980-01-01 00:00 HELLO.TXT\n"),
        stdout(b"-       11 2001-02-03 04:05 out.txt\n"),
        stdout(b"-       17 1980-01-01 00:00 DOCS/NOTE.TXT\n"),
        exit(),
        // wc < HELLO.TXT
        stdout(b"1 3 18\n"),
        exit(),
        // wc HELLO.TXT DOCS/NOTE.TXT
        stdout(b"2 6 35\n"),
        exit(),
        // wc -l DOCS/LINES.TXT; wc -cw HELLO.TXT; wc -c -l < DOCS/NOTE.TXT
        stdout(b"100\n"),
        exit(),
        stdout(b"3 18\n"),
        exit(),
        stdout(b"1 17\n"),
        exit(),
        // ls /BIN | wc -l：`wc`は`ls`の終了後にEOFを読む。
        exit(),
        stdout(format!("{}\n", crate::guest::SHELL_TOOLS.len()).as_bytes()),
        exit(),
        // wc -x; echo $?; wc -- -l; echo $?
        control_frame(FrameKind::Stderr, b"usage: wc [-l] [-w] [-c] [file...]\n"),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        stdout(b"2\n"),
        exit(),
        control_frame(FrameKind::Stderr, b"wc: -l: cannot open (errno -2)\n"),
        control_frame(FrameKind::Exit, &1u32.to_le_bytes()),
        stdout(b"1\n"),
        exit(),
        // echo a b c | cat | wc
        exit(),
        exit(),
        stdout(b"1 3 6\n"),
        exit(),
        // echo a b c | cat | cat | cat | cat | cat | wc（7段）
        exit(),
        exit(),
        exit(),
        exit(),
        exit(),
        exit(),
        stdout(b"1 3 6\n"),
        exit(),
        // 8段は起動前に拒否される。
        control_frame(
            FrameKind::Stderr,
            b"sh: too many commands in a pipeline (max 7)\n",
        ),
        // head -n 2 DOCS/LINES.TXT
        stdout(b"line 001\nline 002\n"),
        exit(),
        // head < HELLO.TXT：10行に満たない入力はEOFまで出す。
        stdout(crate::disk::HELLO_TXT),
        exit(),
        // head -n 1 HELLO.TXT DOCS/NOTE.TXT：fileごとに見出しを付ける。
        stdout(b"==> HELLO.TXT <==\n"),
        stdout(crate::disk::HELLO_TXT),
        stdout(b"\n==> DOCS/NOTE.TXT <==\n"),
        stdout(crate::disk::NOTE_TXT),
        exit(),
        // cat DOCS/LINES.TXT | head -n 2; echo $?：`head`のExitの後に、
        // `EPIPE`を受け取った`cat`が141で終わる。`$?`は`head`の0。
        stdout(b"line 001\nline 002\n"),
        exit(),
        control_frame(FrameKind::Exit, &141u32.to_le_bytes()),
        stdout(b"0\n"),
        exit(),
        // ls -l DOCS BIN | head -n 1：`println!`の`EPIPE`でも`ls`は141で終わる。
        stdout(b"-       17 1980-01-01 00:00 NOTE.TXT\n"),
        exit(),
        control_frame(FrameKind::Exit, &141u32.to_le_bytes()),
        // head -n x：読めない行数は使い方を出して2で終わる。
        control_frame(FrameKind::Stderr, b"usage: head [-n lines] [file...]\n"),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        // tail DOCS/LINES.TXT：既定の10行を1回で書く。
        stdout(
            b"line 091\nline 092\nline 093\nline 094\nline 095\n\
              line 096\nline 097\nline 098\nline 099\nline 100\n",
        ),
        exit(),
        // cat DOCS/LINES.TXT | tail -n 2：`tail`はEOFを待って書くため、`cat`のExitが先に届く。
        exit(),
        stdout(b"line 099\nline 100\n"),
        exit(),
        // tail -n 1 DOCS/LINES.TXT DOCS/NOTE.TXT nosuch.txt; echo $?：開けたfileごとに
        // 見出しを付け、開けないfileはstderrへ出して1で終わる。
        stdout(b"==> DOCS/LINES.TXT <==\n"),
        stdout(b"line 100\n"),
        stdout(b"\n==> DOCS/NOTE.TXT <==\n"),
        stdout(crate::disk::NOTE_TXT),
        control_frame(
            FrameKind::Stderr,
            b"tail: nosuch.txt: cannot open (errno -2)\n",
        ),
        control_frame(FrameKind::Exit, &1u32.to_le_bytes()),
        stdout(b"1\n"),
        exit(),
        // tail -n 0 HELLO.TXT：出す行が無ければ何も書かずに0で終わる。
        exit(),
        // tail -n：行数が無ければ使い方を出して2で終わる。
        control_frame(FrameKind::Stderr, b"usage: tail [-n lines] [file...]\n"),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        // cat ×5 | tail -n 500 | wc：`tail`はEOFの後に書き、`wc`は`tail`の終了後にEOFを読む。
        exit(),
        exit(),
        stdout(b"500 1000 4500\n"),
        exit(),
        // grep note DOCS/NOTE.TXT
        stdout(crate::disk::NOTE_TXT),
        exit(),
        // grep vir < HELLO.TXT：file引数がなければstdinを読む。
        stdout(crate::disk::HELLO_TXT),
        exit(),
        // grep o HELLO.TXT DOCS/NOTE.TXT：選んだ行ごとに1回書く。
        stdout(b"HELLO.TXT:hello from virtio\n"),
        stdout(b"DOCS/NOTE.TXT:note inside docs\n"),
        exit(),
        // grep -v line DOCS/LINES.TXT; echo $?：選んだ行が無ければ1で終わる。
        control_frame(FrameKind::Exit, &1u32.to_le_bytes()),
        stdout(b"1\n"),
        exit(),
        // grep 05 DOCS/LINES.TXT | wc：`line 005`と`line 050`から`line 059`の11行。
        exit(),
        stdout(b"11 22 99\n"),
        exit(),
        // grep x nosuch.txt; echo $?：開けないfileは2で終わる。
        control_frame(
            FrameKind::Stderr,
            b"grep: nosuch.txt: cannot open (errno -2)\n",
        ),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        stdout(b"2\n"),
        exit(),
        // grep：patternが無ければ使い方を出して2で終わる。
        control_frame(FrameKind::Stderr, b"usage: grep [-v] pattern [file...]\n"),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        // sort DOCS/NOTE.TXT HELLO.TXT; sort -r HELLO.TXT DOCS/NOTE.TXT：fileの順に
        // 関係なく、行の順に並べる。
        stdout(b"hello from virtio\nnote inside docs\n"),
        exit(),
        stdout(b"note inside docs\nhello from virtio\n"),
        exit(),
        // cat DOCS/NOTE.TXT HELLO.TXT DOCS/NOTE.TXT | sort -u：`sort`はEOFを待って書くため、
        // `cat`のExitが先に届く。
        exit(),
        stdout(b"hello from virtio\nnote inside docs\n"),
        exit(),
        // sort -ru DOCS/LINES.TXT DOCS/LINES.TXT | head -n 2：重なった200行を100行に
        // まとめて逆順に出す。`head`が先に終わり、`sort`は141で終わる。
        stdout(b"line 100\nline 099\n"),
        exit(),
        control_frame(FrameKind::Exit, &141u32.to_le_bytes()),
        // cat DOCS/LINES.TXT ×8 > big.txt
        exit(),
        // sort big.txt ×10; echo $?：72,000 byteの入力は上限を超える。
        control_frame(FrameKind::Stderr, b"sort: input exceeds 65536 bytes\n"),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        stdout(b"2\n"),
        exit(),
        // sort HELLO.TXT nosuch.txt; echo $?; rm big.txt; sort -x：開けないfileがあれば
        // 何も出さずに2で終わる。読めない引数は使い方を出して2で終わる。
        control_frame(
            FrameKind::Stderr,
            b"sort: nosuch.txt: cannot open (errno -2)\n",
        ),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        stdout(b"2\n"),
        exit(),
        exit(),
        control_frame(FrameKind::Stderr, b"usage: sort [-r] [-u] [file...]\n"),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        // cat DOCS/NOTE.TXT DOCS/NOTE.TXT HELLO.TXT DOCS/NOTE.TXT | uniq：`uniq`はEOFを待って
        // 書くため、`cat`のExitが先に届く。間に別の行がある最後の行はまとめない。
        exit(),
        stdout(b"note inside docs\nhello from virtio\nnote inside docs\n"),
        exit(),
        // 同じ入力の`uniq -c`
        exit(),
        stdout(b"      2 note inside docs\n      1 hello from virtio\n      1 note inside docs\n"),
        exit(),
        // sort DOCS/LINES.TXT DOCS/LINES.TXT | uniq -c | head -n 2：`sort`で隣り合った同じ行を
        // 2回と数える。1,700 byteの出力を書き切る前に`head`が終わり、`uniq`は141で終わる。
        exit(),
        stdout(b"      2 line 001\n      2 line 002\n"),
        exit(),
        control_frame(FrameKind::Exit, &141u32.to_le_bytes()),
        // cat DOCS/LINES.TXT ×5 | uniq | wc：各copyの最後の`line 100`と次の先頭の`line 001`は
        // 違う行なので、500行が全て残る。
        exit(),
        exit(),
        stdout(b"500 1000 4500\n"),
        exit(),
        // uniq -c HELLO.TXT; uniq nosuch.txt; echo $?; uniq a b; echo $?：開けないfileは1で、
        // 2個目のfileは使い方を出して2で終わる。
        stdout(b"      1 hello from virtio\n"),
        exit(),
        control_frame(
            FrameKind::Stderr,
            b"uniq: nosuch.txt: cannot open (errno -2)\n",
        ),
        control_frame(FrameKind::Exit, &1u32.to_le_bytes()),
        stdout(b"1\n"),
        exit(),
        control_frame(FrameKind::Stderr, b"usage: uniq [-c] [file]\n"),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        stdout(b"2\n"),
        exit(),
        // grep x nosuch.txt 2> err.txt | wc; cat err.txt：`grep`のerrorはfileへ入り、
        // pipeには何も流れない。
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        stdout(b"0 0 0\n"),
        exit(),
        stdout(b"grep: nosuch.txt: cannot open (errno -2)\n"),
        exit(),
        // grep x nosuch.txt 2>&1 | wc：errorの1行がpipeを通って数えられる。
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        stdout(b"1 6 41\n"),
        exit(),
        // echo to stderr >&2：`echo`のstdoutがStderr frameになる。
        control_frame(FrameKind::Stderr, b"to stderr\n"),
        exit(),
        // grep x nosuch.txt 2>&1 > out2.txt; cat out2.txt; rm err.txt out2.txt：
        // errorはStdout frameで出て、空の`out2.txt`の`cat`は何も出さない。
        stdout(b"grep: nosuch.txt: cannot open (errno -2)\n"),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        exit(),
        exit(),
        // ls *.txt; echo DOCS/*.TXT; cat DOCS/N?TE.TXT：`*.txt`は大文字の`HELLO.TXT`と
        // 空白を含む`Long File Name.txt`にも合い、`ls`は3個の引数を1行ずつ書く。
        stdout(b"HELLO.TXT\n"),
        stdout(b"Long File Name.txt\n"),
        stdout(b"out.txt\n"),
        exit(),
        stdout(b"DOCS/LINES.TXT DOCS/NOTE.TXT\n"),
        exit(),
        stdout(crate::disk::NOTE_TXT),
        exit(),
        // echo '*.TXT' *.xyz; cd D*; pwd; cd /：`cd D*`は`cd DOCS`になる。
        stdout(b"*.TXT *.xyz\n"),
        exit(),
        stdout(b"/DOCS\n"),
        // echo /BIN/* /BIN/*; echo $?：`/BIN/*`は`BIN`の全toolの名前になり、語が上限を超える。
        control_frame(
            FrameKind::Stderr,
            b"sh: too many arguments after expansion\n",
        ),
        stdout(b"2\n"),
        exit(),
        // # comment only：commentだけの行は何も起動しない。
        // echo a#b # trailing comment
        stdout(b"a#b\n"),
        exit(),
        // sh DOCS/DEMO.SH; echo $?：scriptのcommandの出力と、`exit 3`で終わった
        // shellのExit（3）の後に、外のshellの`echo $?`が3を出す。
        stdout(b"script start\n"),
        exit(),
        exit(),
        stdout(b"1 3 18\n"),
        exit(),
        stdout(b"recovered\n"),
        exit(),
        control_frame(FrameKind::Exit, &3u32.to_le_bytes()),
        stdout(b"3\n"),
        exit(),
        // sh DOCS/DEMO.SH > demo.txt; cat demo.txt; rm demo.txt：scriptの4個の
        // commandの出力はfileへ入り、`cat`がscript全体の出力を1回で出す。
        exit(),
        exit(),
        exit(),
        exit(),
        control_frame(FrameKind::Exit, &3u32.to_le_bytes()),
        stdout(b"script start\n1 3 18\nrecovered\n"),
        exit(),
        exit(),
        // echo false > f.sh
        exit(),
        // sh f.sh; echo $?：EOFで最後のcommand（built-inの`false`）の1を返す。
        control_frame(FrameKind::Exit, &1u32.to_le_bytes()),
        stdout(b"1\n"),
        exit(),
        // rm f.sh
        exit(),
        // sh nosuch.sh：開けないscriptはstderrへ1行出して127で終わる。
        control_frame(
            FrameKind::Stderr,
            b"sh: nosuch.sh: cannot open (errno -2)\n",
        ),
        control_frame(FrameKind::Exit, &127u32.to_le_bytes()),
        // echo 'echo $0 $# $2 $3 $1' > a.sh
        exit(),
        // sh a.sh x 'y z'：無い`$3`は語ごと消える。echoの後に子のshellがEOFで終わる。
        stdout(b"a.sh 2 y z x\n"),
        exit(),
        exit(),
        // echo 'echo hi > $1' > b.sh
        exit(),
        // sh b.sh got.txt; cat got.txt
        exit(),
        exit(),
        stdout(b"hi\n"),
        exit(),
        // sh b.sh; echo $?
        control_frame(FrameKind::Stderr, b"sh: ambiguous redirect\n"),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        stdout(b"2\n"),
        exit(),
        // rm a.sh b.sh got.txt
        exit(),
        // echo saved > notes.backup
        exit(),
        // cat notes.backup
        stdout(b"saved\n"),
        exit(),
        // echo "quoted words" > "my notes.txt"
        exit(),
        // cat 'my notes.txt'
        stdout(b"quoted words\n"),
        exit(),
        // rm "my notes.txt"
        exit(),
        // echo "a | b"：引用符の中の`|`はpipeではない。
        stdout(b"a | b\n"),
        exit(),
        // echo "oops：閉じていない引用符は何も起動しない。
        control_frame(FrameKind::Stderr, b"sh: unterminated quote\n"),
        // 上限ちょうどの`cd /`はbuilt-inなのでframeを出さない。
        // 上限を1 byte超える行は実行されない。
        control_frame(FrameKind::Stderr, b"sh: line too long (max 256 bytes)\n"),
        // echo こんにちは > メモ.txt
        exit(),
        // ls：rootの一覧の末尾に日本語の名前が出る。
        stdout(b"HELLO.TXT\n"),
        stdout(b"DOCS/\n"),
        stdout(b"Long File Name.txt\n"),
        stdout(b"BIN/\n"),
        stdout(b"out.txt\n"),
        stdout(b"notes.backup\n"),
        stdout("メモ.txt\n".as_bytes()),
        exit(),
        // cat メモ.txt
        stdout("こんにちは\n".as_bytes()),
        exit(),
        // rm メモ.txt
        exit(),
        // cp HELLO.TXT copy.txt; cp copy.txt ./copy.txt; cat copy.txt：同じfileへの
        // `cp`の後も内容が残る。
        exit(),
        exit(),
        stdout(b"hello from virtio\n"),
        exit(),
        // cp copy.txt DOCS; cat DOCS/copy.txt; rm copy.txt DOCS/copy.txt
        exit(),
        stdout(b"hello from virtio\n"),
        exit(),
        exit(),
        // cp nosuch.txt copy.txt; echo $?：開けないfileは1で終わる。
        control_frame(
            FrameKind::Stderr,
            b"cp: nosuch.txt: cannot open (errno -2)\n",
        ),
        control_frame(FrameKind::Exit, &1u32.to_le_bytes()),
        stdout(b"1\n"),
        exit(),
        // cp：引数の数が違えば使い方を出して2で終わる。
        control_frame(FrameKind::Stderr, b"usage: cp <from> <to>\n"),
        control_frame(FrameKind::Exit, &2u32.to_le_bytes()),
        // mkdir work
        exit(),
        // mv notes.backup work/saved.notes
        exit(),
        // cd workはbuilt-inなのでframeを出さない。
        // pwd
        stdout(b"/work\n"),
        // ls：引数なしは作業directoryを一覧する。
        stdout(b"saved.notes\n"),
        exit(),
        // cat saved.notes
        stdout(b"saved\n"),
        exit(),
        // rm saved.notes
        exit(),
        // cd .. / pwd
        stdout(b"/\n"),
        // rmdir work
        exit(),
        // ls：fixtureのentryと、scriptが作ったout.txtだけが残る。`cp`の一時fileも残らない。
        stdout(b"HELLO.TXT\n"),
        stdout(b"DOCS/\n"),
        stdout(b"Long File Name.txt\n"),
        stdout(b"BIN/\n"),
        stdout(b"out.txt\n"),
        exit(),
        // cd nosuchdir
        control_frame(
            FrameKind::Stderr,
            b"sh: cd: nosuchdir: cannot change directory (errno -2)\n",
        ),
        // rm nosuch.txt：不在fileはstderrへ1行出して1で終わる。
        control_frame(
            FrameKind::Stderr,
            b"rm: nosuch.txt: cannot remove (errno -2)\n",
        ),
        control_frame(FrameKind::Exit, &1u32.to_le_bytes()),
        // echo $?：直前の`rm`の終了status 1。
        stdout(b"1\n"),
        exit(),
        // false && echo no || echo yes：built-inの`false`は何も起動しない。
        stdout(b"yes\n"),
        exit(),
        // echo a; echo b
        stdout(b"a\n"),
        exit(),
        stdout(b"b\n"),
        exit(),
        // echo "a;b && c" '$?'
        stdout(b"a;b && c $?\n"),
        exit(),
        // sleep 1 & echo now：`echo`が先に終わり、`wait`が`sleep`を待つ。
        stdout(b"now\n"),
        exit(),
        // wait
        exit(),
        // cat &：stdinはすぐEOFになり、何も出さずに終わる。
        exit(),
        // wait
        // cd / &：built-inはbackgroundで起動できない。
        control_frame(
            FrameKind::Stderr,
            b"sh: cd: built-in commands cannot run in the background\n",
        ),
        // sleep 5 & kill $!; wait $!; echo $?
        control_frame(FrameKind::Exit, &75u32.to_le_bytes()),
        stdout(b"75\n"),
        exit(),
        // nosuch
        control_frame(FrameKind::Stderr, b"sh: nosuch: not found (errno -2)\n"),
        // 改行のない最終行が上限を超えている。
        control_frame(FrameKind::Stderr, b"sh: line too long (max 256 bytes)\n"),
        // EOFでshell自身が0で終了する。
        exit(),
        control_frame(FrameKind::Diagnostic, b"\r\nMiniOS payload: ok code=0\n"),
    ]
}

/// file-stat検査で期待されるcontrol frame列。guestがstat/fstatの
/// metadata・errno・EFAULTの経路を通してから、検証済みの旨をstdoutへ
/// 出力する。
const FILE_STAT_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    FILE_STAT_SPAWNED_FRAME,
    FILE_STAT_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// file-readdir検査で期待されるcontrol frame列。guestがreaddirの
/// index列挙・kind・EOF・errno・EFAULTの経路を通してから、検証済みの
/// 旨をstdoutへ出力する。
const FILE_READDIR_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    FILE_READDIR_SPAWNED_FRAME,
    FILE_READDIR_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// file-exec検査で期待されるcontrol frame列。guestがexecのerrno経路を
/// 確かめてから`DOCS/CHILD.ELF`へexecする。差し替え後のimageが
/// `spawn-child`をstdoutへ出し、pid 0のまま`getpid()+41`=41で終了する。
const FILE_EXEC_EXPECTED_FRAMES: [&[u8]; 5] = [
    PAYLOAD_READY_FRAME,
    FILE_EXEC_SPAWNED_FRAME,
    FILE_WAITPID_CHILD_STDOUT_FRAME,
    FILE_EXEC_EXIT_FRAME,
    FILE_EXEC_DIAGNOSTIC_FRAME,
];

/// file-fdinherit検査で期待されるcontrol frame列。parentがwaitpidで
/// blockするため、継承fdを読んだchildのstdoutとExitはparentの
/// `fd-inherit verified`とExitより必ず先に出る＝exact順序照合が
/// blockingと継承の両方の直接証拠になる。2番目のchildはfd 3に
/// close-on-execの印が立った状態でspawnされ、fd 3を読めずに70で終わる。
const FILE_FDINHERIT_EXPECTED_FRAMES: [&[u8]; 8] = [
    PAYLOAD_READY_FRAME,
    FILE_FDINHERIT_SPAWNED_FRAME,
    FILE_FDINHERIT_CHILD_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    FILE_FDINHERIT_CLOEXEC_CHILD_EXIT_FRAME,
    FILE_FDINHERIT_PARENT_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

/// file-pipe検査で期待されるcontrol frame列。parentがwaitpidでblock
/// するため、pipe経由でbyteを受け取ったchildのstdoutとExitはparentの
/// `pipe verified`とExitより必ず先に出る＝exact順序照合がpipe経由の
/// 継承とblockingの両方の直接証拠になる。
const FILE_PIPE_EXPECTED_FRAMES: [&[u8]; 7] = [
    PAYLOAD_READY_FRAME,
    FILE_PIPE_SPAWNED_FRAME,
    FILE_PIPE_CHILD_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    FILE_PIPE_PARENT_STDOUT_FRAME,
    PAYLOAD_EXIT_FRAME,
    PAYLOAD_DIAGNOSTIC_FRAME,
];

fn verify_payload_stdin_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &PAYLOAD_STDIN_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

fn verify_file_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

fn verify_net_udp_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &NET_UDP_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// net-sock検証: net-hog (pid 0) がsocket tableを満杯にして終了し、
/// net-udp (pid 1) が同じtableからsocketを得てechoまで済ませることを
/// 確認する。table獲得の順序はscheduler次第なので、net-udpが先にslotを
/// 掴んでhogが待つrunもある。どちらの順でも、片方がsocketを持ち続けて
/// 終了した後にもう片方が成功するには終了時の自動回収が必須で、両者の
/// code 42がその直接証拠になる（回収されなければ後続は`EMFILE`で70に
/// 化ける）。
fn verify_net_sock_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let Some(frames) = collect_payload_frames(output) else {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    };

    let mut stdout = Vec::new();
    let mut diagnostics = String::new();
    let mut proc_exits = Vec::new();
    for (kind, payload) in &frames {
        match kind {
            FrameKind::Stdout => stdout.extend_from_slice(payload),
            FrameKind::Diagnostic => diagnostics.push_str(&String::from_utf8_lossy(payload)),
            FrameKind::ProcExit => {
                let Ok(decoded) = ProcExitPayload::decode(payload) else {
                    return Err(QemuError::PayloadFrames {
                        command: command.to_owned(),
                        output: output_text(output),
                    });
                };
                proc_exits.push((decoded.pid, decoded.code));
            }
            _ => {}
        }
    }

    let spawned_ok = diagnostics.contains("spawned pid=0 name=net-hog\n")
        && diagnostics.contains("spawned pid=1 name=net-udp\n");
    let markers_ok = stdout
        .windows(b"net-hog: held 4 sockets\n".len())
        .any(|window| window == b"net-hog: held 4 sockets\n")
        && stdout
            .windows(b"net-udp: echo 16 bytes from 10.0.2.2:7777\n".len())
            .any(|window| window == b"net-udp: echo 16 bytes from 10.0.2.2:7777\n");
    let exits_ok =
        proc_exits.len() == 2 && proc_exits.contains(&(0, 42)) && proc_exits.contains(&(1, 42));
    let done_ok = diagnostics.contains("MiniOS payload: ok processes=2");
    if !spawned_ok || !markers_ok || !exits_ok || !done_ok {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

fn verify_file_fd_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_FD_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

fn verify_file_write_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_WRITE_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

fn verify_file_unlink_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_UNLINK_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

fn verify_file_seek_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_SEEK_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

fn verify_file_rename_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_RENAME_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

fn verify_file_mkdir_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_MKDIR_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// file-spawn検証: manifestのpid 0がspawn syscallで`DOCS/CHILD.ELF`を
/// 起動し、parentとchildの両方がstdout markerとExit(42) frameを出す
/// ことを確認する。childは親の残りの実行とどちらが先でもよいため、
/// frame順ではなく集合と内容を照合する。
fn verify_file_spawn_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let Some(frames) = collect_payload_frames(output) else {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    };

    let mut stdout = Vec::new();
    let mut exits = Vec::new();
    let mut spawned = 0usize;
    let mut last_diagnostic = Vec::new();
    for (kind, payload) in &frames {
        match kind {
            FrameKind::Stdout => stdout.extend_from_slice(payload),
            FrameKind::Exit => {
                let Ok(code) = <[u8; 4]>::try_from(*payload) else {
                    return Err(QemuError::PayloadFrames {
                        command: command.to_owned(),
                        output: output_text(output),
                    });
                };
                exits.push(u32::from_le_bytes(code));
            }
            FrameKind::Diagnostic => {
                if **payload == FILE_SPAWN_SPAWNED_FRAME[FRAME_HEADER_LEN..] {
                    spawned += 1;
                }
                last_diagnostic = payload.to_vec();
            }
            _ => {}
        }
    }

    let stdout_ok = stdout
        .windows(FILE_SPAWN_PARENT_STDOUT.len())
        .any(|window| window == FILE_SPAWN_PARENT_STDOUT)
        && stdout
            .windows(FILE_SPAWN_CHILD_STDOUT.len())
            .any(|window| window == FILE_SPAWN_CHILD_STDOUT);
    if !stdout_ok || exits != [42, 42] || spawned != 1 || last_diagnostic.is_empty() {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// file-waitpid検証: parentがwaitpidでblockし、childの`spawn-child`と
/// Exit(42)が先に出てから、parentがreapしたcode 42を確認して
/// `waitpid verified`とExit(42)を出す。順序が確定的なのでexact照合する。
fn verify_file_waitpid_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_WAITPID_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// user-heap検証: guestがsbrkとheap割り当ての契約を全て確認し、
/// formatしたStringと`heap verified`、Exit(42)を出す。単一processなので
/// exact照合できる。
fn verify_user_heap_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &USER_HEAP_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// 単一processの経路をexact照合する。user-sleepはguestが`sleep`で
/// blockしてidle経路を通っても出力は確定的なので、frame列だけで足りる。
fn verify_exact_frames(
    command: &str,
    status: Option<i32>,
    output: &[u8],
    expected: &[&[u8]],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, expected) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// file-stat検証: guestがstat/fstatの契約を全て確認し、`stat verified`と
/// Exit(42)を出す。単一processなのでexact照合できる。
fn verify_file_stat_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_STAT_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// file-readdir検証: guestがreaddirの契約を全て確認し、`readdir
/// verified`とExit(42)を出す。単一processなのでexact照合できる。
fn verify_file_readdir_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_READDIR_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// file-exec検証: guestがexecのerrno経路を確かめてからCHILD.ELFへ
/// execし、差し替え後のimageが`spawn-child`とExit(41)を出す。
/// Exit code 41はexecがpid 0を保持したことの証明である。
fn verify_file_exec_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_EXEC_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// file-fdinherit検証: parentがopenしてoffset 4へ進めたfdを継承した
/// childが`" inside docs\n"`をstdoutへ写してExit(42)し、parentが
/// childのreadで進んだ共有offsetを確かめて`fd-inherit verified`と
/// Exit(42)を出す。waitpidのblockによりframe順は確定的である。
fn verify_file_fdinherit_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_FDINHERIT_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// file-pipe検証: parentが`pipe`で作った両端を継承したchildがfd 3から
/// `pipe-bytes\n`を読んでstdoutへ写してExit(42)し、parentがEOF・
/// EPIPE・slot再利用を確かめて`pipe verified`とExit(42)を出す。
/// waitpidのblockによりframe順は確定的である。
fn verify_file_pipe_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &FILE_PIPE_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// pipe待ちだけが残るpayloadがdeadlock診断を出して止まることを検証する。
/// OpenSBIのSystemFailure shutdownでもQEMUは0を返すため、終了statusでは
/// なく出力のmarkerで判定する。
fn verify_deadlock_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    const MARKER: &str = "MiniOS payload: deadlock:";
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_text(output, MARKER) {
        return Err(QemuError::MissingMarker {
            command: command.to_owned(),
            expected: MARKER,
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// Ready以降のcontrol frameを`(kind, payload)`列として集める。Readyがない、
/// frame列が途中で切れる、またはdecode不能な場合は`None`を返す。
/// 診断と表示に使う、QEMUの出力の文字列。UTF-8として読めないbyteは置き換えるため、
/// control frameはこの文字列からではなく元のbyte列から読む。
fn output_text(output: &[u8]) -> String {
    String::from_utf8_lossy(output).into_owned()
}

/// QEMUの出力のbyte列に`text`がそのまま含まれるか。
fn has_text(output: &[u8], text: &str) -> bool {
    text.is_empty()
        || output
            .windows(text.len())
            .any(|window| window == text.as_bytes())
}

fn collect_payload_frames(output: &[u8]) -> Option<Vec<(FrameKind, &[u8])>> {
    let start = output
        .windows(PAYLOAD_READY_FRAME.len())
        .position(|window| window == PAYLOAD_READY_FRAME)?;
    let mut frames = Vec::new();
    let mut remaining = &output[start..];
    while !remaining.is_empty() {
        let header = FrameHeader::decode(remaining.get(..FRAME_HEADER_LEN)?).ok()?;
        let payload_len = usize::try_from(header.payload_len).ok()?;
        let payload = remaining.get(FRAME_HEADER_LEN..FRAME_HEADER_LEN + payload_len)?;
        frames.push((header.kind, payload));
        remaining = &remaining[FRAME_HEADER_LEN + payload_len..];
    }
    Some(frames)
}

/// fault二件の終了通知、waitpidの回収、正常タスクの継続と全frame回収を検証する。
fn verify_proc_fault_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let invalid = || QemuError::PayloadFrames {
        command: command.to_owned(),
        output: output_text(output),
    };
    let frames = collect_payload_frames(output).ok_or_else(invalid)?;
    let mut exits = Vec::new();
    let mut stdout = Vec::new();
    let mut faults = [false; 2];
    let mut recovered = false;
    for (kind, payload) in &frames {
        match kind {
            FrameKind::Ready => {}
            FrameKind::Stdout => stdout.extend_from_slice(payload),
            FrameKind::ProcExit => {
                let status = ProcExitPayload::decode(payload).map_err(|_| invalid())?;
                exits.push((status.pid, status.code));
            }
            FrameKind::Diagnostic => {
                let line = String::from_utf8_lossy(payload);
                faults[0] |= line
                    .starts_with("MiniOS sched: fault pid=1 code=70 scause=0x0000000000000002 ");
                faults[1] |= line
                    .starts_with("MiniOS sched: fault pid=2 code=70 scause=0x000000000000000f ");
                recovered |= line.starts_with("\r\nMiniOS payload: ok processes=4 switches=");
            }
            _ => return Err(invalid()),
        }
    }
    let original = exits.clone();
    exits.sort_unstable();
    let waiter = original.iter().position(|exit| *exit == (0, 42));
    let waited_before_exit = [1, 2].iter().all(|pid| {
        matches!(
            (original.iter().position(|exit| *exit == (*pid, 70)), waiter),
            (Some(fault), Some(waiter)) if fault < waiter
        )
    });
    if exits != [(0, 42), (1, 70), (2, 70), (3, 7)]
        || faults != [true, true]
        || !recovered
        || !waited_before_exit
        || !stdout
            .windows(b"fault waitpid verified\n".len())
            .any(|window| window == b"fault waitpid verified\n")
        || !stdout.windows(3).any(|window| window == b"b3\n")
    {
        return Err(invalid());
    }
    Ok(output_text(output))
}

/// kill二件の終了通知、waitpidの回収、errno契約と全frame回収を検証する。
fn verify_proc_kill_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let invalid = || QemuError::PayloadFrames {
        command: command.to_owned(),
        output: output_text(output),
    };
    let frames = collect_payload_frames(output).ok_or_else(invalid)?;
    let mut exits = Vec::new();
    let mut stdout = Vec::new();
    let mut recovered = false;
    for (kind, payload) in &frames {
        match kind {
            FrameKind::Ready => {}
            FrameKind::Stdout => stdout.extend_from_slice(payload),
            FrameKind::ProcExit => {
                let status = ProcExitPayload::decode(payload).map_err(|_| invalid())?;
                exits.push((status.pid, status.code));
            }
            FrameKind::Diagnostic => {
                let line = String::from_utf8_lossy(payload);
                recovered |= line.starts_with("\r\nMiniOS payload: ok processes=4 switches=");
            }
            _ => return Err(invalid()),
        }
    }
    let original = exits.clone();
    exits.sort_unstable();
    let waiter = original.iter().position(|exit| *exit == (0, 42));
    let waited_before_exit = [1, 2].iter().all(|pid| {
        matches!(
            (original.iter().position(|exit| *exit == (*pid, 75)), waiter),
            (Some(killed), Some(waiter)) if killed < waiter
        )
    });
    if exits != [(0, 42), (1, 75), (2, 75), (3, 7)]
        || !recovered
        || !waited_before_exit
        || !stdout
            .windows(b"kill waitpid verified\n".len())
            .any(|window| window == b"kill waitpid verified\n")
        || !stdout
            .windows(b"kill syscalls verified\n".len())
            .any(|window| window == b"kill syscalls verified\n")
    {
        return Err(invalid());
    }
    Ok(output_text(output))
}

/// sched検証: 2 processのstdout markerが交差すること、両方のProcExit frameが
/// 届くこと、kernelが切り替え回数を報告することを確認する。
///
/// `a1` < `b1` < `a3` の順序は、process Aの生存期間内にprocess Bが走った
/// こと＝実際の切り替えの直接証拠である。逐次実行なら必ず `a*…b*` か
/// `b*…a*` の単調列になるため、この条件は順次実行を確実に弾く。
///
/// Aは各markerの後に`yield`するため、切り替えはtime sliceの長さでなく
/// Aの命令列で決まる。kernelはdispatchから1 tick分走るまでpreemptしない
/// ため、spawn中や前のprocessのkernel内処理の間に期限を過ぎたtickが
/// dispatch直後に届いても、Aはa1を書くまで走り、Bも選ばれた直後に順番を
/// 失わない。Bはa1直後のyieldで選ばれ、tickの残りでb1..b3とexitを済ませる。
/// 仮にBがtickの境目でpreemptされても、AはA自身の次の
/// markerを書いてすぐyieldし、Bはほぼ丸ごと1 tickを得る。AはBより1回
/// 多くyieldしないとa3へ届かないため、b1 < a3とBが先に終わる順序は
/// QEMUの速度に依らず保たれる。
///
/// 2 hartでは二つのprocessが別々のhartで同時に走れるため、交差の順序も
/// 終了の順序も、同じhartでの切り替えも保証されない。この場合は各process
/// 内のmarker順序、両方の終了code、`processes=2`の報告だけを確かめる。
/// 同時に走ったことそのものは`smp-sched`検査が確かめる。
fn verify_sched_result(
    command: &str,
    harts: usize,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let Some(frames) = collect_payload_frames(output) else {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    };

    let mut stdout = Vec::new();
    let mut proc_exits = Vec::new();
    let mut last_diagnostic = String::new();
    for (kind, payload) in &frames {
        match kind {
            FrameKind::Stdout => stdout.extend_from_slice(payload),
            FrameKind::ProcExit => {
                let Ok(decoded) = ProcExitPayload::decode(payload) else {
                    return Err(QemuError::PayloadFrames {
                        command: command.to_owned(),
                        output: output_text(output),
                    });
                };
                proc_exits.push((decoded.pid, decoded.code));
            }
            FrameKind::Diagnostic => {
                last_diagnostic = String::from_utf8_lossy(payload).into_owned();
            }
            _ => {}
        }
    }

    let position = |marker: &[u8]| {
        stdout
            .windows(marker.len())
            .position(|window| window == marker)
    };
    let switches = last_diagnostic
        .strip_prefix("\r\nMiniOS payload: ok processes=2 switches=")
        .and_then(|text| text.trim().parse::<usize>().ok());
    let accepted = if harts == 1 {
        let (a1, a3, b1) = (position(b"a1\n"), position(b"a3\n"), position(b"b1\n"));
        let interleaved =
            matches!((a1, a3, b1), (Some(a1), Some(a3), Some(b1)) if a1 < b1 && b1 < a3);
        // Aは3回目のyieldの後で終了するため、ProcExitはpid 1→0の順で確定的である。
        interleaved && proc_exits == [(1, 7), (0, 0)] && switches.is_some_and(|count| count >= 1)
    } else {
        let in_order = |markers: [&[u8]; 3]| {
            let found = markers.map(position);
            matches!(found, [Some(first), Some(second), Some(third)] if first < second && second < third)
        };
        proc_exits.sort_unstable();
        in_order([b"a1\n", b"a2\n", b"a3\n"])
            && in_order([b"b1\n", b"b2\n", b"b3\n"])
            && proc_exits == [(0, 0), (1, 7)]
            && switches.is_some()
    };
    if !accepted {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// sched-io検証: stdin待ちreaderの`r1`と`r2`の間に、yieldするprocessと
/// 短命processの出力がすべて挟まること、3つとも`ProcExit` frameを出すこと、
/// kernelが`processes=3`と切り替え回数を報告することを確認する。
///
/// 決定的な条件は`b3 < r2`である。hostは`b3`を観測してからstdinを送るため、
/// `r2`は必ず`b3`の後に出る。`read`がkernel内で停まる旧来の実装なら
/// `b1`すら到着せずtimeoutになるため、この条件は「block中も他processが
/// 進む」ことの直接証拠になる。
fn verify_sched_io_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let Some(frames) = collect_payload_frames(output) else {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    };

    let mut stdout = Vec::new();
    let mut proc_exits = Vec::new();
    let mut last_diagnostic = String::new();
    for (kind, payload) in &frames {
        match kind {
            FrameKind::Stdout => stdout.extend_from_slice(payload),
            FrameKind::ProcExit => {
                let Ok(decoded) = ProcExitPayload::decode(payload) else {
                    return Err(QemuError::PayloadFrames {
                        command: command.to_owned(),
                        output: output_text(output),
                    });
                };
                proc_exits.push((decoded.pid, decoded.code));
            }
            FrameKind::Diagnostic => {
                last_diagnostic = String::from_utf8_lossy(payload).into_owned();
            }
            _ => {}
        }
    }

    let position = |marker: &[u8]| {
        stdout
            .windows(marker.len())
            .position(|window| window == marker)
    };
    let (r1, r2, a1, a3, b1, b3) = (
        position(b"r1\n"),
        position(b"r2\n"),
        position(b"a1\n"),
        position(b"a3\n"),
        position(b"b1\n"),
        position(b"b3\n"),
    );
    let ordered = matches!(
        (r1, r2, a1, a3, b1, b3),
        (Some(r1), Some(r2), Some(a1), Some(a3), Some(b1), Some(b3))
            if r1 < r2 && a1 < a3 && b1 < b3 && b3 < r2
    );
    // exit順はschedule次第で揺れるため、pid/codeの集合で検査する。
    let mut exits = proc_exits.clone();
    exits.sort_unstable();
    let exits_ok = exits == [(0, 5), (1, 0), (2, 7)];
    let switches_ok = last_diagnostic
        .strip_prefix("\r\nMiniOS payload: ok processes=3 switches=")
        .and_then(|text| text.trim().parse::<usize>().ok())
        .is_some_and(|switches| switches >= 1);
    if !ordered || !exits_ok || !switches_ok {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// smp-sched検査（2 hart）とsmp-four検査（4 hart）: 同じCPU-bound guestを
/// hartの数だけ並べ、全てのhartが同時にU-modeを実行したことを示すmarkerを
/// 要求する。guestは経過時間を読む`clock`以外のsyscallを挟まずに計算を
/// 続けるため、secondary hartがschedulerへ加わっていれば、各processは他の
/// 終了を待たずに別々のhartで走り出す。kernelは`__run_user`中のhart数の
/// 最大値を数え、hart数に達し、かつどのhartもdispatchしたときだけmarkerを
/// 出す。全ての`ProcExit`がcode 0で届くこと、"spin done"がhartの数だけ出る
/// こと、kernelが`processes=<hart数>`を報告することも確かめる。
fn smp_sched_marker(harts: usize) -> String {
    format!("[MINIOS_TEST] smp-sched: ok harts={harts} parallel={harts} dispatches=")
}

fn verify_smp_sched_result(
    command: &str,
    harts: usize,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let invalid = || QemuError::PayloadFrames {
        command: command.to_owned(),
        output: output_text(output),
    };
    let frames = collect_payload_frames(output).ok_or_else(invalid)?;
    let mut stdout = Vec::new();
    let mut exits = Vec::new();
    let mut last_diagnostic = String::new();
    for (kind, payload) in &frames {
        match kind {
            FrameKind::Stdout => stdout.extend_from_slice(payload),
            FrameKind::ProcExit => {
                let decoded = ProcExitPayload::decode(payload).map_err(|_| invalid())?;
                exits.push((decoded.pid, decoded.code));
            }
            FrameKind::Diagnostic => {
                last_diagnostic = String::from_utf8_lossy(payload).into_owned();
            }
            _ => {}
        }
    }
    exits.sort_unstable();
    const DONE: &[u8] = b"spin done\n";
    let done = stdout
        .windows(DONE.len())
        .filter(|window| *window == DONE)
        .count();
    let summary_ok = last_diagnostic
        .strip_prefix(&format!(
            "\r\nMiniOS payload: ok processes={harts} switches="
        ))
        .and_then(|text| text.trim().parse::<usize>().ok())
        .is_some();
    let expected: Vec<(u32, u32)> = (0..harts as u32).map(|pid| (pid, 0)).collect();
    if exits != expected
        || done != harts
        || !summary_ok
        || !has_text(output, &smp_sched_marker(harts))
    {
        return Err(invalid());
    }
    Ok(output_text(output))
}

/// smp-wake検査: killerがstdin待ちのvictim三つを一つずつkillしたとき、idleで
/// 眠っていたもう一方のhartがIPIで起きて回収したことを確かめる。killerは
/// killの間も後も`clock`以外のsyscallを挟まずに計算を続け、自分のhartを
/// 手放さない。そのためvictimの`ProcExit`（code 75 = `EXIT_CODE_KILLED`）が
/// 全てkillerの`ProcExit`より先に届くことは、killerのhartでなく眠っていた
/// hartが回収した証拠になる。tickでも10 ms以内に起きるため、IPIで起きた
/// ことは、kernelが次のtickより先のIPI起床を数えたmarkerで確かめる。
/// "killer done"、`processes=4`の報告も要求する。
const SMP_WAKE_MARKER: &str = "[MINIOS_TEST] smp-wake: ok harts=2";

fn verify_smp_wake_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let invalid = || QemuError::PayloadFrames {
        command: command.to_owned(),
        output: output_text(output),
    };
    let frames = collect_payload_frames(output).ok_or_else(invalid)?;
    let mut stdout = Vec::new();
    let mut exits = Vec::new();
    let mut last_diagnostic = String::new();
    for (kind, payload) in &frames {
        match kind {
            FrameKind::Stdout => stdout.extend_from_slice(payload),
            FrameKind::ProcExit => {
                let decoded = ProcExitPayload::decode(payload).map_err(|_| invalid())?;
                exits.push((decoded.pid, decoded.code));
            }
            FrameKind::Diagnostic => {
                last_diagnostic = String::from_utf8_lossy(payload).into_owned();
            }
            _ => {}
        }
    }
    const DONE: &[u8] = b"killer done\n";
    let done = stdout
        .windows(DONE.len())
        .filter(|window| *window == DONE)
        .count();
    let summary_ok = last_diagnostic
        .strip_prefix("\r\nMiniOS payload: ok processes=4 switches=")
        .and_then(|text| text.trim().parse::<usize>().ok())
        .is_some();
    let killer_last = exits.last() == Some(&(0, 0));
    exits.sort_unstable();
    if exits != [(0, 0), (1, 75), (2, 75), (3, 75)]
        || !killer_last
        || done != 1
        || !summary_ok
        || !has_text(output, SMP_WAKE_MARKER)
    {
        return Err(invalid());
    }
    Ok(output_text(output))
}

/// smp-kill検査のvictimが計算を始める時刻（millisecond）。victimの引数として
/// bundleへ書く。killer（`guest/src/bin/smp_kill.rs`の`VICTIMS`）は同じ時刻から
/// 約50 ms後に一つずつkillする。
const SMP_KILL_VICTIM_START_MS: [u64; 3] = [100, 250, 400];

/// smp-kill検査: killerが、もう一方のhartでsyscallを挟まずに計算を続ける
/// victim三つを一つずつkillしたとき、kernelがそのhartへIPIを送り、victimが
/// 次のtickを待たずにkernelへ戻ったことを確かめる。IPIがなくてもvictimは
/// 次のtickで止まり、回収の結果は同じになるため、IPIで戻ったことは、kernelが
/// 次のtickより先のIPIによるtrapを数えたmarkerで確かめる。加えて、victimの
/// `ProcExit`（code 75 = `EXIT_CODE_KILLED`）が全てkillerの`ProcExit`より先に
/// 届くこと、"killer done"が一回出ること、`processes=4`の報告を要求する。
const SMP_KILL_MARKER: &str = "[MINIOS_TEST] smp-kill: ok harts=2";

fn verify_smp_kill_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let invalid = || QemuError::PayloadFrames {
        command: command.to_owned(),
        output: output_text(output),
    };
    let frames = collect_payload_frames(output).ok_or_else(invalid)?;
    let mut stdout = Vec::new();
    let mut exits = Vec::new();
    let mut last_diagnostic = String::new();
    for (kind, payload) in &frames {
        match kind {
            FrameKind::Stdout => stdout.extend_from_slice(payload),
            FrameKind::ProcExit => {
                let decoded = ProcExitPayload::decode(payload).map_err(|_| invalid())?;
                exits.push((decoded.pid, decoded.code));
            }
            FrameKind::Diagnostic => {
                last_diagnostic = String::from_utf8_lossy(payload).into_owned();
            }
            _ => {}
        }
    }
    let summary_ok = last_diagnostic
        .strip_prefix("\r\nMiniOS payload: ok processes=4 switches=")
        .and_then(|text| text.trim().parse::<usize>().ok())
        .is_some();
    if exits != [(1, 75), (2, 75), (3, 75), (0, 0)]
        || stdout != b"killer done\n"
        || !summary_ok
        || !has_text(output, SMP_KILL_MARKER)
    {
        return Err(invalid());
    }
    Ok(output_text(output))
}

/// smp-stack検査: sched-b（pid 0）が`exit`のsyscallでtrap stackを使い切る前に、
/// kernelはもう一方のhartが`yield`を繰り返すpartner（pid 1）を`__run_user`で
/// 2回dispatchするまで待つ。kernel stack topを全hartで一つの変数に置くと、
/// この時点の値はpartnerのstackを指し、溢れたstackのguard pageと診断できない。
/// hartごとに持てば、溢れたhart自身のstackとして"MiniOS kernel stack overflow"を
/// 出し、markerを出してshutdownする。kernelはmarkerの前に、もう一方のhartが
/// 別のstack topで`__run_user`へ入ったことも確かめる。どちらのprocessも
/// `exit`を終えないため、`ProcExit`は届かない。溢れの診断は128 byteを超える
/// GuestError frameなので、frameはUTF-8へ直す前の`raw`から読む。
const SMP_STACK_MARKER: &str = "[MINIOS_TEST] smp-stack: overflow detected";

fn verify_smp_stack_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let invalid = || QemuError::PayloadFrames {
        command: command.to_owned(),
        output: output_text(output),
    };
    let frames = collect_payload_frames(output).ok_or_else(invalid)?;
    let mut stdout = Vec::new();
    let mut guest_errors = String::new();
    let mut exits = 0;
    for (kind, payload) in &frames {
        match kind {
            FrameKind::Stdout => stdout.extend_from_slice(payload),
            FrameKind::GuestError => guest_errors.push_str(&String::from_utf8_lossy(payload)),
            FrameKind::ProcExit => exits += 1,
            _ => {}
        }
    }
    if stdout != b"b1\nb2\nb3\n"
        || exits != 0
        || !guest_errors.contains("MiniOS kernel stack overflow:")
        || guest_errors.contains("MiniOS kernel trap:")
        || !guest_errors.contains(SMP_STACK_MARKER)
    {
        return Err(invalid());
    }
    Ok(output_text(output))
}

/// irq-uart検査: sched-ioと同じblocked readerのframe列に加えて、stdin待ちの
/// 起床がUART RX割り込みのclaim経由で起きたことを示すmarkerを要求する。
/// markerが無いまま全frameが揃う場合はpollingだけで起床しており、割り込み
/// 経路は検証できていないため失敗とする。
const IRQ_UART_MARKER: &str = "[MINIOS_TEST] irq-uart: ok";

fn verify_irq_uart_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    let text = verify_sched_io_result(command, status, output)?;
    if !has_text(output, IRQ_UART_MARKER) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: text,
        });
    }
    Ok(text)
}

/// irq-blk検査: fileと同じguestを走らせ、file読み取りの完了内容に加えて
/// disk I/Oの完了がvirtioのused-buffer割り込みのclaim経由だったことを示す
/// markerを要求する。markerは追加のDiagnostic frameとして出るため、file側の
/// exact-match検証は使えず、収集したframeの中身を条件で検査する。
/// markerが無いまま全frameが揃う場合はpollingだけで完了しており、割り込み
/// 経路は検証できていないため失敗とする。
const IRQ_BLK_MARKER: &str = "[MINIOS_TEST] irq-blk: ok";

fn verify_irq_blk_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let invalid = || QemuError::PayloadFrames {
        command: command.to_owned(),
        output: output_text(output),
    };
    let frames = collect_payload_frames(output).ok_or_else(invalid)?;
    let mut stdout = Vec::new();
    let mut exit_code = None;
    let mut last_diagnostic = String::new();
    for (kind, payload) in &frames {
        match kind {
            FrameKind::Stdout => stdout.extend_from_slice(payload),
            FrameKind::Exit => {
                exit_code = payload
                    .get(..4)
                    .and_then(|bytes| bytes.try_into().ok())
                    .map(u32::from_le_bytes);
            }
            FrameKind::Diagnostic => {
                last_diagnostic = String::from_utf8_lossy(payload).into_owned();
            }
            _ => {}
        }
    }
    let ok = stdout == b"note inside docs\n"
        && exit_code == Some(42)
        && last_diagnostic == "\r\nMiniOS payload: ok code=42\n"
        && has_text(output, IRQ_BLK_MARKER);
    if !ok {
        return Err(invalid());
    }
    Ok(output_text(output))
}

fn verify_payload_args_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &PAYLOAD_ARGS_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

fn verify_payload_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    if !has_exact_payload_frames(output, &PAYLOAD_EXPECTED_FRAMES) {
        return Err(QemuError::PayloadFrames {
            command: command.to_owned(),
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// stack-budget検査: payload検査と同じhelloが、`exit`のsyscallでtrap stackを予算
/// （48 KiB）より深く、guard pageへは届かない深さまで使ってから終わる。debug buildの
/// kernelはprocessの回収時に塗ったstackを走査し、予算超過の診断とmarkerを出して
/// shutdownする。Exit frameは回収より先に届き、payloadの最後の
/// `MiniOS payload: ok`は届かない。使用量は予算より大きく、stack（64 KiB）以下である。
const STACK_BUDGET_MARKER: &str = "[MINIOS_TEST] stack-budget: over budget detected\r\n";
const STACK_BUDGET_REPORT_PREFIX: &str = "MiniOS payload: kernel stack pid=0 used ";
const STACK_BUDGET_REPORT_SUFFIX: &str = " of 65536 bytes, over the 49152-byte budget\r\n";

fn verify_stack_budget_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let invalid = || QemuError::PayloadFrames {
        command: command.to_owned(),
        output: output_text(output),
    };
    // Ready、spawned、stdout、stderr、Exitまではpayload検査と同じframeである。
    let head = PAYLOAD_EXPECTED_FRAMES[..5].concat();
    let expected = collect_payload_frames(&head).expect("payload frame constants decode");
    let frames = collect_payload_frames(output).ok_or_else(invalid)?;
    let (Some(prefix), Some(rest)) = (frames.get(..expected.len()), frames.get(expected.len()..))
    else {
        return Err(invalid());
    };
    let [
        (FrameKind::GuestError, report),
        (FrameKind::GuestError, marker),
    ] = rest
    else {
        return Err(invalid());
    };
    let used = std::str::from_utf8(report)
        .ok()
        .and_then(|text| text.strip_prefix(STACK_BUDGET_REPORT_PREFIX))
        .and_then(|text| text.strip_suffix(STACK_BUDGET_REPORT_SUFFIX))
        .and_then(|used| used.parse::<usize>().ok());
    if prefix != expected.as_slice()
        || !used.is_some_and(|used| (49_153..=65_536).contains(&used))
        || *marker != STACK_BUDGET_MARKER.as_bytes()
    {
        return Err(invalid());
    }
    Ok(output_text(output))
}

/// Ready前のfirmware出力を許可し、Readyから出力末尾までをpayload control frameとして
/// 完全に消費する。
fn has_exact_payload_frames(output: &[u8], expected_frames: &[&[u8]]) -> bool {
    let Some(start) = output
        .windows(PAYLOAD_READY_FRAME.len())
        .position(|window| window == PAYLOAD_READY_FRAME)
    else {
        return false;
    };
    let mut remaining = &output[start..];
    let mut expected_index = 0;

    while !remaining.is_empty() {
        let Some(header_bytes) = remaining.get(..FRAME_HEADER_LEN) else {
            return false;
        };
        let Ok(header) = FrameHeader::decode(header_bytes) else {
            return false;
        };
        let Ok(payload_len) = usize::try_from(header.payload_len) else {
            return false;
        };
        let Some(frame) = remaining.get(..FRAME_HEADER_LEN + payload_len) else {
            return false;
        };
        let Some(expected) = expected_frames.get(expected_index) else {
            return false;
        };
        if frame != *expected {
            return false;
        }
        expected_index += 1;
        remaining = &remaining[frame.len()..];
    }

    expected_index == expected_frames.len()
}

/// payload検査用の一時MiniBundle file。生成時に書き込み、removeで必ず消す。
struct PayloadBundle {
    path: std::path::PathBuf,
}

impl PayloadBundle {
    fn create() -> Result<Self, QemuError> {
        Self::create_with(payload_bundle_bytes()?)
    }

    fn create_args() -> Result<Self, QemuError> {
        let elf = built_guest_elf_bytes()?;
        Self::create_with(payload_args_bundle_bytes(&elf)?)
    }

    fn create_stdin() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_STDIN_CAT)?;
        Self::create_with(payload_stdin_bundle_bytes(&elf)?)
    }

    fn create_file() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_READ)?;
        Self::create_with(payload_file_bundle_bytes(&elf)?)
    }

    fn create_file_fd() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_FD)?;
        Self::create_with(payload_file_fd_bundle_bytes(&elf)?)
    }

    fn create_file_write() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_WRITE)?;
        Self::create_with(payload_file_write_bundle_bytes(&elf)?)
    }

    fn create_file_unlink() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_UNLINK)?;
        Self::create_with(payload_file_unlink_bundle_bytes(&elf)?)
    }

    fn create_file_seek() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_SEEK)?;
        Self::create_with(payload_file_seek_bundle_bytes(&elf)?)
    }

    fn create_file_rename() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_RENAME)?;
        Self::create_with(payload_file_rename_bundle_bytes(&elf)?)
    }

    fn create_file_mkdir() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_MKDIR)?;
        Self::create_with(payload_file_mkdir_bundle_bytes(&elf)?)
    }

    fn create_file_spawn() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_SPAWN)?;
        Self::create_with(payload_file_spawn_bundle_bytes(&elf)?)
    }

    fn create_file_waitpid() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_WAITPID)?;
        Self::create_with(payload_file_waitpid_bundle_bytes(&elf)?)
    }

    fn create_file_stat() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_STAT)?;
        Self::create_with(payload_file_stat_bundle_bytes(&elf)?)
    }

    fn create_file_readdir() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_READDIR)?;
        Self::create_with(payload_file_readdir_bundle_bytes(&elf)?)
    }

    fn create_file_exec() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_EXEC)?;
        Self::create_with(payload_file_exec_bundle_bytes(&elf)?)
    }

    /// file-fdinherit検査用bundle。
    fn create_file_fdinherit() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_FDINHERIT)?;
        Self::create_with(payload_file_fdinherit_bundle_bytes(&elf)?)
    }

    /// file-pipe検査用bundle。
    fn create_file_pipe() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_FILE_PIPE)?;
        Self::create_with(payload_file_pipe_bundle_bytes(&elf)?)
    }

    /// deadlock検出検査用bundle。read端を保持したまま満杯のpipeへもう
    /// 1 byte書くguestをboot payloadにする。
    fn create_deadlock() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_DEADLOCK)?;
        Self::create_with(assemble_test_bundle(b"version=1\nname=deadlock\n", &elf)?)
    }

    /// user-heap検査用bundle。
    fn create_user_heap() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_USER_HEAP)?;
        Self::create_with(payload_user_heap_bundle_bytes(&elf)?)
    }

    /// user-sleep検査用bundle。
    fn create_user_sleep() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_USER_SLEEP)?;
        Self::create_with(assemble_test_bundle(b"version=1\nname=user-sleep\n", &elf)?)
    }

    /// user-dup検査用bundle。
    fn create_user_dup() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_USER_DUP)?;
        Self::create_with(assemble_test_bundle(b"version=1\nname=user-dup\n", &elf)?)
    }

    /// spawn-args検査用bundle。
    fn create_spawn_args() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_SPAWN_ARGS)?;
        Self::create_with(assemble_test_bundle(b"version=1\nname=spawn-args\n", &elf)?)
    }

    /// user-shell検査用bundle。shellをboot payloadにする。
    fn create_user_shell() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_SH)?;
        Self::create_with(assemble_test_bundle(b"version=1\nname=sh\n", &elf)?)
    }

    /// net-udp検査用bundle。UDP socket syscallを実device経由で試すguest
    /// binaryをboot payloadにする。
    fn create_net_udp() -> Result<Self, QemuError> {
        let elf = built_bin_elf_bytes(crate::guest::GUEST_NET_UDP)?;
        Self::create_with(assemble_test_bundle(b"version=1\nname=net-udp\n", &elf)?)
    }

    /// net-sock検査用bundle。socket tableを満杯にして終了するguestと、
    /// その後でsocketを開いてechoするguestの2 imageをmanifest v2で組む。
    /// 前者が保持したsocketの自動回収を、後者の`socket`成功で検証する。
    /// process indexは宣言順 (net-hog=0, net-udp=1)。
    fn create_net_sock() -> Result<Self, QemuError> {
        let hog = built_bin_elf_bytes(crate::guest::GUEST_NET_HOG)?;
        let udp = built_bin_elf_bytes(crate::guest::GUEST_NET_UDP)?;
        let images = [
            crate::bundle::BundleImage {
                name: "net-hog",
                args: &[],
                elf: &hog,
            },
            crate::bundle::BundleImage {
                name: "net-udp",
                args: &[],
                elf: &udp,
            },
        ];
        let bytes = crate::bundle::build_multi_bundle(&images)
            .map(|bundle| bundle.bytes().to_vec())
            .map_err(|error| QemuError::Bundle {
                stage: "net-sock bundle layout",
                error: error.to_string(),
            })?;
        Self::create_with(bytes)
    }

    fn create_sched() -> Result<Self, QemuError> {
        let spin = built_bin_elf_bytes(crate::guest::GUEST_SCHED_A)?;
        let quick = built_bin_elf_bytes(crate::guest::GUEST_SCHED_B)?;
        Self::create_with(sched_bundle_bytes(&spin, &quick)?)
    }

    /// smp-sched検査とsmp-four検査用: 同じCPU-bound guestを`count`個並べる。
    /// process indexは宣言順 (spin0=0, spin1=1, ...)。
    fn create_smp_sched(count: usize) -> Result<Self, QemuError> {
        let spin = built_bin_elf_bytes(crate::guest::GUEST_SMP_SPIN)?;
        Self::create_with(smp_sched_bundle_bytes(&spin, count)?)
    }

    /// smp-wake検査用: killer（pid 0）と、stdin待ちのvictim三つ（pid 1から3）を
    /// 並べる。
    fn create_smp_wake() -> Result<Self, QemuError> {
        let killer = built_bin_elf_bytes(crate::guest::GUEST_SMP_WAKE)?;
        let victim = built_bin_elf_bytes(crate::guest::GUEST_SCHED_R)?;
        let images = [
            crate::bundle::BundleImage {
                name: "killer",
                args: &[],
                elf: &killer,
            },
            crate::bundle::BundleImage {
                name: "victim1",
                args: &[],
                elf: &victim,
            },
            crate::bundle::BundleImage {
                name: "victim2",
                args: &[],
                elf: &victim,
            },
            crate::bundle::BundleImage {
                name: "victim3",
                args: &[],
                elf: &victim,
            },
        ];
        let bytes = crate::bundle::build_multi_bundle(&images)
            .map(|bundle| bundle.bytes().to_vec())
            .map_err(|error| QemuError::Bundle {
                stage: "smp-wake bundle layout",
                error: error.to_string(),
            })?;
        Self::create_with(bytes)
    }

    /// smp-stack検査用: trap stackを使い切るsched-b（pid 0）と、`yield`を
    /// 繰り返してもう一方のhartで`__run_user`へ入り続けるpartner（pid 1）を並べる。
    fn create_smp_stack() -> Result<Self, QemuError> {
        let trigger = built_bin_elf_bytes(crate::guest::GUEST_SCHED_B)?;
        let partner = built_bin_elf_bytes(crate::guest::GUEST_SMP_YIELD)?;
        let images = [
            crate::bundle::BundleImage {
                name: "trigger",
                args: &[],
                elf: &trigger,
            },
            crate::bundle::BundleImage {
                name: "partner",
                args: &[],
                elf: &partner,
            },
        ];
        let bytes = crate::bundle::build_multi_bundle(&images)
            .map(|bundle| bundle.bytes().to_vec())
            .map_err(|error| QemuError::Bundle {
                stage: "smp-stack bundle layout",
                error: error.to_string(),
            })?;
        Self::create_with(bytes)
    }

    /// smp-kill検査用: killer（pid 0）と、`SMP_KILL_VICTIM_START_MS`の時間だけ
    /// 眠ってから計算を続けるvictim三つ（pid 1から3）を並べる。
    fn create_smp_kill() -> Result<Self, QemuError> {
        let killer = built_bin_elf_bytes(crate::guest::GUEST_SMP_KILL)?;
        let victim = built_bin_elf_bytes(crate::guest::GUEST_SMP_VICTIM)?;
        let args = SMP_KILL_VICTIM_START_MS.map(|millis| [millis.to_string()]);
        let names = ["victim1", "victim2", "victim3"];
        let mut images = vec![crate::bundle::BundleImage {
            name: "killer",
            args: &[],
            elf: &killer,
        }];
        images.extend(
            names
                .iter()
                .zip(&args)
                .map(|(name, args)| crate::bundle::BundleImage {
                    name,
                    args,
                    elf: &victim,
                }),
        );
        let bytes = crate::bundle::build_multi_bundle(&images)
            .map(|bundle| bundle.bytes().to_vec())
            .map_err(|error| QemuError::Bundle {
                stage: "smp-kill bundle layout",
                error: error.to_string(),
            })?;
        Self::create_with(bytes)
    }

    fn create_sched_io() -> Result<Self, QemuError> {
        let reader = built_bin_elf_bytes(crate::guest::GUEST_SCHED_R)?;
        let spin = built_bin_elf_bytes(crate::guest::GUEST_SCHED_A)?;
        let quick = built_bin_elf_bytes(crate::guest::GUEST_SCHED_B)?;
        Self::create_with(sched_io_bundle_bytes(&reader, &spin, &quick)?)
    }

    fn create_with(bytes: Vec<u8>) -> Result<Self, QemuError> {
        let path = std::env::temp_dir().join(format!(
            "minios-payload-{}-{}.mcb",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock must be after Unix epoch")
                .as_nanos()
        ));
        std::fs::write(&path, bytes).map_err(|error| QemuError::Spawn {
            command: path.display().to_string(),
            error: error.to_string(),
        })?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn remove(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for PayloadBundle {
    fn drop(&mut self) {
        self.remove();
    }
}

/// kernelに渡す決定的なpayload MiniBundle (manifest "hello" + payload ELF)。
/// stderr frame経路を担い、正規builderで組み立てる。
fn payload_bundle_bytes() -> Result<Vec<u8>, QemuError> {
    assemble_test_bundle(b"version=1\nname=hello\n", &payload_elf_bytes())
}

/// QEMU検査用bundleを正規builderで組み立てる。手書きのheader組立は持たない。
fn assemble_test_bundle(manifest: &[u8], elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    crate::bundle::build_bundle(manifest, elf)
        .map(|bundle| bundle.bytes().to_vec())
        .map_err(|error| QemuError::Bundle {
            stage: "bundle layout",
            error: error.to_string(),
        })
}

/// build済みRust guestのELF bytesを読み込む。
/// QEMU実行path専用であり、unit testは共有の`guest_bytes`を使う。
/// 並行testが別々にcargoを起動すると成果物の再linkと読み取りが競合するため、
/// test process内のcargo起動は`guest_bytes`の一度だけに絞る。
fn built_guest_elf_bytes() -> Result<Vec<u8>, QemuError> {
    let elf_path = crate::guest::build_guest().map_err(|error| QemuError::Bundle {
        stage: "guest build",
        error: error.to_string(),
    })?;
    std::fs::read(&elf_path).map_err(|error| QemuError::Bundle {
        stage: "guest ELF read",
        error: format!("{}: {error}", elf_path.display()),
    })
}

/// 指定したguest binをbuildしてELF bytesを読み込む。
fn built_bin_elf_bytes(name: &str) -> Result<Vec<u8>, QemuError> {
    let elf_path = crate::guest::build_guest_bin(name).map_err(|error| QemuError::Bundle {
        stage: "guest build",
        error: error.to_string(),
    })?;
    std::fs::read(&elf_path).map_err(|error| QemuError::Bundle {
        stage: "guest ELF read",
        error: format!("{}: {error}", elf_path.display()),
    })
}

/// payload-args検査用bundle: Rust guestのELFと`arg=`付きmanifestを
/// 正規のMiniBundleへ組み立てる。guestはargvを順にstdoutへ出してexit(42)する。
/// 手書きのargv loop ELFはRust guestと役割が重複するため、この経路では使わない。
fn payload_args_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=hello\narg=alpha\narg=bravo\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// sched検証用bundle: markerごとにyieldするguestとすぐ終わるguestの2 imageを
/// manifest v2で組み立てる。process indexは宣言順 (spin=0, quick=1)。
fn sched_bundle_bytes(spin: &[u8], quick: &[u8]) -> Result<Vec<u8>, QemuError> {
    let images = [
        crate::bundle::BundleImage {
            name: "spin",
            args: &[],
            elf: spin,
        },
        crate::bundle::BundleImage {
            name: "quick",
            args: &[],
            elf: quick,
        },
    ];
    crate::bundle::build_multi_bundle(&images)
        .map(|bundle| bundle.bytes().to_vec())
        .map_err(|error| QemuError::Bundle {
            stage: "sched bundle layout",
            error: error.to_string(),
        })
}

/// smp-sched検証用bundle: 同じCPU-bound guestを`count`（4まで）image並べて
/// manifest v2で組み立てる。process indexは宣言順 (spin0=0, spin1=1, ...)。
fn smp_sched_bundle_bytes(spin: &[u8], count: usize) -> Result<Vec<u8>, QemuError> {
    const NAMES: [&str; 4] = ["spin0", "spin1", "spin2", "spin3"];
    let images: Vec<_> = NAMES[..count]
        .iter()
        .map(|&name| crate::bundle::BundleImage {
            name,
            args: &[],
            elf: spin,
        })
        .collect();
    crate::bundle::build_multi_bundle(&images)
        .map(|bundle| bundle.bytes().to_vec())
        .map_err(|error| QemuError::Bundle {
            stage: "smp-sched bundle layout",
            error: error.to_string(),
        })
}

/// sched-io検証用bundle: stdinで待つguest・yieldするguest・すぐ終わる
/// guestの3 imageをmanifest v2で組み立てる。process indexは宣言順
/// (reader=0, spin=1, quick=2)。
fn sched_io_bundle_bytes(reader: &[u8], spin: &[u8], quick: &[u8]) -> Result<Vec<u8>, QemuError> {
    let images = [
        crate::bundle::BundleImage {
            name: "reader",
            args: &[],
            elf: reader,
        },
        crate::bundle::BundleImage {
            name: "spin",
            args: &[],
            elf: spin,
        },
        crate::bundle::BundleImage {
            name: "quick",
            args: &[],
            elf: quick,
        },
    ];
    crate::bundle::build_multi_bundle(&images)
        .map(|bundle| bundle.bytes().to_vec())
        .map_err(|error| QemuError::Bundle {
            stage: "sched-io bundle layout",
            error: error.to_string(),
        })
}

/// payload-stdin検査用bundle: cat guestのELFと引数なしmanifestを
/// 正規のMiniBundleへ組み立てる。guestはstdinをechoしてexit(42)する。
fn payload_stdin_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=stdin-cat\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file検査用bundle: file_read guestのELFと引数なしmanifestを
/// 正規のMiniBundleへ組み立てる。guestは`DOCS/NOTE.TXT`を読んで
/// stdoutへ書きexit(42)する。
fn payload_file_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-read\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-fd検査用bundle: file_fd guestのELFと引数なしmanifestを組み立てる。
/// guestはopen/分割read/closeを確かめて内容をstdoutへ書きexit(42)する。
fn payload_file_fd_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-fd\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-write検査用bundle: file_write guestのELFと引数なしmanifestを
/// 組み立てる。guestはcreate/write/close/再openで内容を往復させてから
/// stdoutへ書きexit(42)する。
fn payload_file_write_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-write\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-unlink検査用bundle: file_unlink guestのELFと引数なしmanifestを
/// 組み立てる。guestはcreate/write/unlink/fd失効/再作成の経路を確かめて
/// 内容をstdoutへ書きexit(42)する。
fn payload_file_unlink_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-unlink\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-seek検査用bundle: file_seek guestのELFと引数なしmanifestを
/// 組み立てる。guestはpread/pwrite/lseekの位置指定I/Oを確かめて
/// `seek verified`をstdoutへ書きexit(42)する。
fn payload_file_seek_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-seek\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-rename検査用bundle: file_rename guestのELFと引数なしmanifestを
/// 組み立てる。guestはrename/fd継続/置き換え/errnoの経路を確かめて
/// `rename verified`をstdoutへ書きexit(42)する。
fn payload_file_rename_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-rename\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-mkdir検査用bundle: file_mkdir guestのELFと引数なしmanifestを
/// 組み立てる。guestはmkdir/中身file/ENOTEMPTY/nested/削除の経路を確かめて
/// `mkdir verified`をstdoutへ書きexit(42)する。
fn payload_file_mkdir_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-mkdir\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-spawn検査用bundle: file_spawn guestのELFと引数なしmanifestを
/// 組み立てる。guestはgetpid/spawnとerrno経路を確かめて`spawn verified`
/// をstdoutへ書きexit(42)し、spawnされた`DOCS/CHILD.ELF`のprocessも
/// `spawn-child`を書いてexit(42)する。
fn payload_file_spawn_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-spawn\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-waitpid検査用bundle: file_waitpid guestのELFと引数なしmanifestを
/// 組み立てる。guestは`DOCS/CHILD.ELF`をspawnし、waitpidでblockされて
/// childの終了code 42を回収し、errno経路を確かめて`waitpid verified`
/// をstdoutへ書きexit(42)する。
fn payload_file_waitpid_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-waitpid\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-stat検査用bundle: file_stat guestのELFと引数なしmanifestを
/// 組み立てる。guestはstat/fstatのfile・directory・errno・EFAULT経路を
/// 確かめて`stat verified`をstdoutへ書きexit(42)する。
fn payload_file_stat_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-stat\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-readdir検査用bundle: file_readdir guestのELFと引数なしmanifestを
/// 組み立てる。guestはreaddirのindex列挙・kind・EOF・errno・EFAULT
/// 経路を確かめて`readdir verified`をstdoutへ書きexit(42)する。
fn payload_file_readdir_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-readdir\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-exec検査用bundle: file_exec guestのELFと引数なしmanifestを
/// 組み立てる。guestはerrno経路を確かめてから`DOCS/CHILD.ELF`へ
/// execし、差し替え後のimageが`spawn-child`を書きexit(41)する。
fn payload_file_exec_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-exec\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-fdinherit検査用bundle: file_fdinherit guestのELFと引数なしmanifestを
/// 組み立てる。guestは`DOCS/NOTE.TXT`を開きoffsetを進めてから
/// `DOCS/FDCHILD.ELF`をspawnし、waitpidでblockされてchildのexit(42)を
/// 回収し、parent側でchildと共有したoffsetを確かめて`fd-inherit verified`
/// をstdoutへ書きexit(42)する。
fn payload_file_fdinherit_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-fdinherit\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// file-pipe検査用bundle: file_pipe guestのELFと引数なしmanifestを
/// 組み立てる。guestは`pipe`で両端を作り`DOCS/PIPECH.ELF`をspawnして
/// pipe経由で11 byteを流し、waitpidで回収してからEOF/EPIPE/slot再利用を
/// 確かめ`pipe verified`をstdoutへ書きexit(42)する。
fn payload_file_pipe_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=file-pipe\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// user-heap検査用bundle: user_heap guestのELFと引数なしmanifestを
/// 組み立てる。guestはsbrkとVec/Stringの割り当てを確かめて`heap verified`
/// をstdoutへ書きexit(42)する。diskは使わない。
fn payload_user_heap_bundle_bytes(elf: &[u8]) -> Result<Vec<u8>, QemuError> {
    const MANIFEST: &[u8] = b"version=1\nname=user-heap\n";
    assemble_test_bundle(MANIFEST, elf)
}

/// payload ELF: stdout "MK6"、stderr "MK6"、exit(42)を順に発行するだけの
/// 決定的な1 segment RV64実行fileである。
fn payload_elf_bytes() -> Vec<u8> {
    const X0: u32 = 0;
    const SP: u32 = 2;
    const T0: u32 = 5;
    const S0: u32 = 8;
    const A0: u32 = 10;
    const A1: u32 = 11;
    const A2: u32 = 12;
    const A7: u32 = 17;
    let addi = |rd: u32, rs1: u32, imm: i16| {
        (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (rd << 7) | 0x0013
    };
    let sb = |rs2: u32, rs1: u32, imm: i16| {
        let imm = imm as u32;
        (((imm >> 5) & 0x7f) << 25) | (rs2 << 20) | (rs1 << 15) | ((imm & 0x1f) << 7) | 0x0023
    };
    let ecall = || 0x0000_0073u32;

    let mut code: Vec<u32> = Vec::new();
    code.push(addi(S0, SP, -64));
    for (offset, byte) in [(0_i16, 0x4d_i16), (1, 0x4b), (2, 0x36)] {
        code.push(addi(T0, X0, byte));
        code.push(sb(T0, S0, offset));
    }
    for descriptor in [1_u32, 2] {
        code.push(addi(A0, X0, descriptor as i16));
        code.push(addi(A1, S0, 0));
        code.push(addi(A2, X0, 3));
        code.push(addi(A7, X0, 1));
        code.push(ecall());
    }
    // exit(42)
    code.push(addi(A0, X0, 42));
    code.push(addi(A7, X0, 2));
    code.push(ecall());
    // 到達しない安全ループ
    code.push(0x0000_006f);

    let code_bytes: Vec<u8> = code.iter().flat_map(|word| word.to_le_bytes()).collect();
    let elf_len = 0x1000 + code_bytes.len();
    let mut bytes = vec![0u8; elf_len];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2;
    bytes[5] = 1;
    bytes[6] = 1;
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
    bytes[18..20].copy_from_slice(&243u16.to_le_bytes());
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
    bytes[24..32].copy_from_slice(&0x0010_0000u64.to_le_bytes());
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
    bytes[56..58].copy_from_slice(&1u16.to_le_bytes());
    let header = 64;
    bytes[header..header + 4].copy_from_slice(&1u32.to_le_bytes());
    bytes[header + 4..header + 8].copy_from_slice(&5u32.to_le_bytes());
    bytes[header + 8..header + 16].copy_from_slice(&0x1000u64.to_le_bytes());
    bytes[header + 16..header + 24].copy_from_slice(&0x0010_0000u64.to_le_bytes());
    bytes[header + 32..header + 40].copy_from_slice(&(code_bytes.len() as u64).to_le_bytes());
    bytes[header + 40..header + 48].copy_from_slice(&0x1000u64.to_le_bytes());
    bytes[header + 48..header + 56].copy_from_slice(&0x1000u64.to_le_bytes());
    bytes[0x1000..].copy_from_slice(&code_bytes);
    bytes
}

fn qemu_command_with_disk(kernel: &Path, harts: usize, disk: &Path) -> (Command, String) {
    let mut args = qemu_args(kernel, harts);
    args.push("-drive".to_owned());
    args.push(format!(
        "file={},format=raw,if=none,id=blk0",
        disk.display()
    ));
    args.push("-global".to_owned());
    args.push("virtio-mmio.force-legacy=false".to_owned());
    args.push("-device".to_owned());
    args.push("virtio-blk-device,drive=blk0,bus=virtio-mmio-bus.0".to_owned());
    let command_line = render_command(QEMU_PROGRAM, &args);
    let mut command = Command::new(QEMU_PROGRAM);
    command.args(&args);
    (command, command_line)
}

fn qemu_command_with_payload_and_disk(
    kernel: &Path,
    harts: usize,
    bundle: &Path,
    disk: &Path,
) -> (Command, String) {
    let mut args = qemu_args(kernel, harts);
    args.push("-device".to_owned());
    args.push(format!(
        "loader,file={},addr=0x87800000,force-raw=on",
        bundle.display()
    ));
    args.push("-drive".to_owned());
    args.push(format!(
        "file={},format=raw,if=none,id=blk0",
        disk.display()
    ));
    args.push("-global".to_owned());
    args.push("virtio-mmio.force-legacy=false".to_owned());
    args.push("-device".to_owned());
    args.push("virtio-blk-device,drive=blk0,bus=virtio-mmio-bus.0".to_owned());
    let command_line = render_command(QEMU_PROGRAM, &args);
    let mut command = Command::new(QEMU_PROGRAM);
    command.args(&args);
    (command, command_line)
}

/// QEMU user-mode networking (`-netdev user`) を持つvirtio-net deviceを
/// 1台だけ載せた構成。guestからのframeはgateway 10.0.2.2を持つ仮想
/// network stackが処理するので、外部host無しでARP replyを受け取れる。
/// `status=off`はconfig空間をMACの6 byteだけにする。driverがMACを8-bit幅
/// で読まずに32-bit loadで代用すると末尾2 byteが範囲外になって`0xff`と
/// 読まれ、`NET_GUEST_MAC_LINE`の照合で失敗する。
fn qemu_command_with_net(kernel: &Path, harts: usize) -> (Command, String) {
    let mut args = qemu_args(kernel, harts);
    args.push("-global".to_owned());
    args.push("virtio-mmio.force-legacy=false".to_owned());
    args.push("-netdev".to_owned());
    args.push("user,id=net0".to_owned());
    args.push("-device".to_owned());
    args.push(format!(
        "virtio-net-device,netdev=net0,bus=virtio-mmio-bus.0,mac={NET_GUEST_MAC},status=off"
    ));
    let command_line = render_command(QEMU_PROGRAM, &args);
    let mut command = Command::new(QEMU_PROGRAM);
    command.args(&args);
    (command, command_line)
}

/// net-udp検査のguestがdatagramを送る`10.0.2.2:7777`に対応するhost側のaddress。
const UDP_ECHO_ADDRESS: &str = "127.0.0.1:7777";

/// net-udp検査で使うhost側UDP echo。`127.0.0.1:7777`へbindし、受け取った
/// datagramを送信元へそのまま返す。QEMUのslirpはguest→`10.0.2.2`の
/// datagramをhost loopback上のこのsocketへ届ける。`stop`でthreadを閉じて
/// portを解放する。
struct UdpEcho {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl UdpEcho {
    fn start() -> Result<Self, QemuError> {
        Self::start_at(UDP_ECHO_ADDRESS)
    }

    fn start_at(address: &str) -> Result<Self, QemuError> {
        let echo_error = |stage, error: String| QemuError::UdpEcho {
            address: address.to_owned(),
            stage,
            error,
        };
        let socket = std::net::UdpSocket::bind(address).map_err(|error| {
            // portを使っているのが前回のtestの残りか別のprogramかは
            // ここでは分からないため、解放を促すだけにする。
            let hint = if error.kind() == io::ErrorKind::AddrInUse {
                "\nanother process is already using this address; stop it and run the test again"
            } else {
                ""
            };
            echo_error("bind", format!("{error}{hint}"))
        })?;
        socket
            .set_read_timeout(Some(Duration::from_millis(50)))
            .map_err(|error| echo_error("read timeout", error.to_string()))?;
        let stop = Arc::new(AtomicBool::new(false));
        let running = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !running.load(Ordering::Relaxed) {
                match socket.recv_from(&mut buf) {
                    Ok((len, peer)) => {
                        let _ = socket.send_to(&buf[..len], peer);
                    }
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            || error.kind() == io::ErrorKind::TimedOut => {}
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// payload bundleとQEMU user-mode networkingを両方載せた構成。guestは
/// `10.0.2.2`（slirpのhost alias）の7777番へdatagramを送り、
/// `UdpEcho::start`が`127.0.0.1:7777`で返すechoを`recvfrom`で待つ。
fn qemu_command_with_payload_and_net(
    kernel: &Path,
    harts: usize,
    bundle: &Path,
) -> (Command, String) {
    let mut args = qemu_args(kernel, harts);
    args.push("-device".to_owned());
    args.push(format!(
        "loader,file={},addr=0x87800000,force-raw=on",
        bundle.display()
    ));
    args.push("-global".to_owned());
    args.push("virtio-mmio.force-legacy=false".to_owned());
    args.push("-netdev".to_owned());
    args.push("user,id=net0".to_owned());
    args.push("-device".to_owned());
    args.push("virtio-net-device,netdev=net0,bus=virtio-mmio-bus.0".to_owned());
    let command_line = render_command(QEMU_PROGRAM, &args);
    let mut command = Command::new(QEMU_PROGRAM);
    command.args(&args);
    (command, command_line)
}

/// user-sleep検査でRTCを始める日時（UTC）。user_sleep guestの`RTC_BASE_MS`と
/// 同じ瞬間である。
const USER_SLEEP_RTC_BASE: &str = "2001-02-03T04:05:06";

/// user-shell検査でRTCを始める日時（UTC）。`ls -l`の日時が`2001-02-03 04:05`
/// になる。
const USER_SHELL_RTC_BASE: &str = "2001-02-03T04:05:00";

/// QEMUのRTCを`base`（UTCの`YYYY-MM-DDTHH:MM:SS`）から始める`-rtc`引数を
/// commandとその表示へ足す。既定のRTCはhostの現在時刻から始まる。
fn with_rtc_base((mut command, command_line): (Command, String), base: &str) -> (Command, String) {
    let value = format!("base={base}");
    command.args(["-rtc", value.as_str()]);
    let command_line = format!(
        "{command_line} {} {}",
        shell_quote("-rtc"),
        shell_quote(&value)
    );
    (command, command_line)
}

fn qemu_command(kernel: &Path, harts: usize) -> (Command, String) {
    let args = qemu_args(kernel, harts);
    let command_line = render_command(QEMU_PROGRAM, &args);
    let mut command = Command::new(QEMU_PROGRAM);
    command.args(&args);
    (command, command_line)
}

#[cfg(test)]
fn qemu_command_line(kernel: &Path) -> String {
    render_command(QEMU_PROGRAM, &qemu_args(kernel, 1))
}

/// QEMUの出力にあるOpenSBIのbannerから、kernelを起動したhartの番号を読む。
/// 2 hartのQEMUでは、OpenSBIが抽選でどちらのhartからkernelへ入るかを決める。
pub fn boot_hart(output: &str) -> Option<&str> {
    output.lines().find_map(|line| {
        let (_, id) = line.strip_prefix("Boot HART ID")?.split_once(':')?;
        Some(id.trim())
    })
}

fn render_command(program: &str, args: &[String]) -> String {
    std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn qemu_args(kernel: &Path, harts: usize) -> Vec<String> {
    vec![
        "-machine".to_owned(),
        "virt".to_owned(),
        "-m".to_owned(),
        "128M".to_owned(),
        "-smp".to_owned(),
        harts.to_string(),
        "-bios".to_owned(),
        "default".to_owned(),
        "-kernel".to_owned(),
        kernel.display().to_string(),
        "-serial".to_owned(),
        "stdio".to_owned(),
        "-monitor".to_owned(),
        "none".to_owned(),
        "-display".to_owned(),
        "none".to_owned(),
    ]
}

#[cfg(test)]
fn contains_pair(args: &[String], flag: &str, value: &str) -> bool {
    args.windows(2)
        .any(|pair| pair[0] == flag && pair[1] == value)
}

fn verify_test_result(
    command: &str,
    kind: TestKind,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let normalized = String::from_utf8_lossy(output).replace("\r\n", "\n");
    if !normalized.lines().any(|line| line == kind.marker()) {
        return Err(QemuError::MissingMarker {
            command: command.to_owned(),
            expected: kind.marker(),
            output: output_text(output),
        });
    }
    if let Some(forbidden) = kind.forbidden_marker()
        && normalized.lines().any(|line| line == forbidden)
    {
        return Err(QemuError::ForbiddenMarker {
            command: command.to_owned(),
            forbidden,
            output: output_text(output),
        });
    }
    if kind == TestKind::UserTrap
        && !normalized
            .lines()
            .any(|line| line == USER_TRAP_FAULT_DIAGNOSTIC)
    {
        return Err(QemuError::MissingMarker {
            command: command.to_owned(),
            expected: USER_TRAP_FAULT_DIAGNOSTIC,
            output: output_text(output),
        });
    }
    if kind == TestKind::UserExit {
        verify_user_exit_control_frames(command, output)?;
    }
    if matches!(kind, TestKind::NetArp | TestKind::NetPing)
        && !normalized.lines().any(reports_net_guest_mac)
    {
        return Err(QemuError::MissingMarker {
            command: command.to_owned(),
            expected: NET_GUEST_MAC_LINE,
            output: output_text(output),
        });
    }
    Ok(output_text(output))
}

/// `line`が`NET_GUEST_MAC_LINE`の形で、QEMUへ与えたMACを報告しているか。
fn reports_net_guest_mac(line: &str) -> bool {
    let (prefix, suffix) = NET_GUEST_MAC_LINE
        .split_once("<base>")
        .expect("NET_GUEST_MAC_LINE has a <base> placeholder");
    line.len() > prefix.len() + suffix.len() && line.starts_with(prefix) && line.ends_with(suffix)
}

fn verify_user_exit_control_frames(command: &str, output: &[u8]) -> Result<(), QemuError> {
    let mut remaining = output;
    for (expected, frame) in [
        ("Stdout(MK5) frame", USER_EXIT_STDOUT_FRAME),
        ("Stderr(MK5) frame", USER_EXIT_STDERR_FRAME),
        ("Exit(42) frame", USER_EXIT_CONTROL_FRAME),
    ] {
        let Some(position) = remaining
            .windows(frame.len())
            .position(|bytes| bytes == frame)
        else {
            return Err(QemuError::MissingControlFrame {
                command: command.to_owned(),
                expected,
                output: output_text(output),
            });
        };
        remaining = &remaining[position + frame.len()..];
    }
    Ok(())
}

fn verify_shell_result(
    command: &str,
    status: Option<i32>,
    output: &[u8],
) -> Result<String, QemuError> {
    if status != Some(0) {
        return Err(QemuError::Failed {
            command: command.to_owned(),
            status,
            output: output_text(output),
        });
    }
    let normalized = String::from_utf8_lossy(output).replace("\r\n", "\n");
    let lines: Vec<_> = normalized.lines().collect();
    let Some(first_prompt) = lines.iter().position(|line| line.starts_with(SHELL_PROMPT)) else {
        return Err(shell_transcript_error(command, "minios> help", output));
    };
    let transcript = &lines[first_prompt..];
    let mut cursor = 0;
    let hart_line = shell_hart_line(&normalized);

    expect_shell_line(transcript, &mut cursor, "minios> help")
        .and_then(|()| {
            expect_shell_line(transcript, &mut cursor, "help      Show available commands")
        })
        .and_then(|()| {
            expect_shell_line(transcript, &mut cursor, "info      Show system information")
        })
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "uptime    Show elapsed time"))
        .and_then(|()| {
            expect_shell_line(
                transcript,
                &mut cursor,
                "memory    Show physical memory statistics",
            )
        })
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "ls        List a directory"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "cat       Read a file"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "rm        Remove a file"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "mkdir     Create a directory"))
        .and_then(|()| {
            expect_shell_line(
                transcript,
                &mut cursor,
                "rmdir     Remove an empty directory",
            )
        })
        .and_then(|()| {
            expect_shell_line(
                transcript,
                &mut cursor,
                "mv        Rename a file or directory",
            )
        })
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "clear     Clear the terminal"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "shutdown  Shut down MiniOS"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> info"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "MiniOS 0.1.0 on RISC-V 64"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, hart_line))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> uptime"))
        .and_then(|()| {
            expect_shell_dynamic_line(
                transcript,
                &mut cursor,
                SHELL_UPTIME_FORMAT,
                line_has_uptime,
            )
        })
        .and_then(|()| {
            expect_shell_dynamic_line(transcript, &mut cursor, SHELL_TICKS_FORMAT, line_has_ticks)
        })
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> memory"))
        .and_then(|()| {
            expect_shell_dynamic_line(
                transcript,
                &mut cursor,
                SHELL_MEMORY_FORMAT,
                line_has_memory_stats,
            )
        })
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> ls"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "        18 HELLO.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "<DIR> DOCS"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "        19 Long File Name.txt"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> ls DOCS"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "        17 NOTE.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "       204 CHILD.ELF"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "       200 FDCHILD.ELF"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "       200 PIPECH.ELF"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> cat DOCS/NOTE.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "note inside docs"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> cat Long File Name.txt"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "long file contents"))
        // `rm`後のlsはLFN fileを列挙しないこと（逐行照合がその行を飛ばさない）
        // と、catがnot foundを返すことを確認する。
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> rm Long File Name.txt"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> ls"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "        18 HELLO.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "<DIR> DOCS"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> cat Long File Name.txt"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "virtio: file not found"))
        // `mkdir`後のlsは新しいdirectoryを列挙し、非空dirへの`rmdir`は
        // エラー、`rmdir`後のlsはそのdirectoryを列挙しないことを確認する。
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> mkdir NEWDIR"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> ls"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "        18 HELLO.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "<DIR> DOCS"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "<DIR> NEWDIR"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> rmdir DOCS"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "virtio: directory not empty"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> rmdir NEWDIR"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> ls"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "        18 HELLO.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "<DIR> DOCS"))
        // `mv`はfileとdirの両方を改名する。file改名後のlsは新名を列挙し、
        // dir改名後は新名のまま中身へ到達できる（`..`は親clusterを指す
        // ため更新不要）。
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> mv HELLO.TXT WORLD.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> ls"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "        18 WORLD.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "<DIR> DOCS"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> mv WORLD.TXT HELLO.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> mv DOCS NOTESD"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> ls"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "        18 HELLO.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "<DIR> NOTESD"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> cat NOTESD/NOTE.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "note inside docs"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> mv NOTESD DOCS"))
        // cross-directory move：fileをdirの中へ移し、新pathで読み、
        // rootへ戻す。`ls`は移動後のroot列挙でHELLO.TXTが消える。
        .and_then(|()| {
            expect_shell_line(
                transcript,
                &mut cursor,
                "minios> mv HELLO.TXT DOCS/MOVED.TXT",
            )
        })
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> ls"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "<DIR> DOCS"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> cat DOCS/MOVED.TXT"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "hello from virtio"))
        .and_then(|()| {
            expect_shell_line(
                transcript,
                &mut cursor,
                "minios> mv DOCS/MOVED.TXT HELLO.TXT",
            )
        })
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> not-a-command"))
        .and_then(|()| {
            expect_shell_line(
                transcript,
                &mut cursor,
                "unknown command: not-a-command; try 'help'",
            )
        })
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "minios> shutdown"))
        .and_then(|()| expect_shell_line(transcript, &mut cursor, "shutting down"))
        .map_err(|expected| shell_transcript_error(command, expected, output))?;

    if transcript[cursor..].iter().any(|line| !line.is_empty()) {
        return Err(shell_transcript_error(
            command,
            "end of shell transcript",
            output,
        ));
    }
    Ok(output_text(output))
}

fn shell_transcript_error(command: &str, expected: &'static str, output: &[u8]) -> QemuError {
    QemuError::MissingShellOutput {
        command: command.to_owned(),
        expected,
        output: output_text(output),
    }
}

/// shellの`info`が出すhart番号の行。kernelはOpenSBIがkernelへ入ったhartを
/// 表示するので、bannerの`Boot HART ID`と同じ番号を期待する。xtaskが起動する
/// QEMUは2 hartまでなので、hart 1から起動した回だけ1になり、bannerが無ければ
/// 1 hartの起動として0を期待する。
fn shell_hart_line(output: &str) -> &'static str {
    match boot_hart(output) {
        Some("1") => "hart id: 1",
        _ => "hart id: 0",
    }
}

fn expect_shell_line(
    lines: &[&str],
    cursor: &mut usize,
    expected: &'static str,
) -> Result<(), &'static str> {
    if lines.get(*cursor).copied() != Some(expected) {
        return Err(expected);
    }
    *cursor += 1;
    Ok(())
}

fn expect_shell_dynamic_line(
    lines: &[&str],
    cursor: &mut usize,
    expected: &'static str,
    matches: fn(&str) -> bool,
) -> Result<(), &'static str> {
    let Some(line) = lines.get(*cursor).copied() else {
        return Err(expected);
    };
    if !matches(line) {
        return Err(expected);
    }
    *cursor += 1;
    Ok(())
}

fn line_has_uptime(line: &str) -> bool {
    line.strip_prefix("uptime: ")
        .and_then(|value| value.strip_suffix(" ms"))
        .is_some_and(|value| !value.is_empty() && value.parse::<u64>().is_ok())
}

fn line_has_ticks(line: &str) -> bool {
    line.strip_prefix("ticks: ")
        .is_some_and(|value| !value.is_empty() && value.parse::<u64>().is_ok())
}

fn line_has_memory_stats(line: &str) -> bool {
    let Some(values) = line.strip_prefix("memory: total=") else {
        return false;
    };
    let Some((total, values)) = values.split_once(" allocated=") else {
        return false;
    };
    let Some((allocated, values)) = values.split_once(" free=") else {
        return false;
    };
    let Some(free) = values.strip_suffix(" pages") else {
        return false;
    };
    [total, allocated, free]
        .into_iter()
        .all(|value| !value.is_empty() && value.parse::<usize>().is_ok())
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::Path,
        process::{self, Command},
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use super::*;

    const TEST_COMMAND: &str = "'qemu-system-riscv64' '-kernel' 'kernel.elf'";

    // Oracle自身が終了status欠落・waiterの早すぎる終了・VM全体のfatalを見逃さない。
    #[test]
    fn proc_fault_validator_requires_both_reaped_faults_and_complete_recovery() {
        let exit =
            |pid, code| control_frame(FrameKind::ProcExit, &ProcExitPayload { pid, code }.encode());
        let frames = vec![
            PAYLOAD_READY_FRAME.to_vec(),
            control_frame(
                FrameKind::Diagnostic,
                b"MiniOS sched: fault pid=1 code=70 scause=0x0000000000000002 stval=0\n",
            ),
            exit(1, 70),
            control_frame(
                FrameKind::Diagnostic,
                b"MiniOS sched: fault pid=2 code=70 scause=0x000000000000000f stval=0\n",
            ),
            exit(2, 70),
            control_frame(FrameKind::Stdout, b"fault waitpid verified\nb3\n"),
            exit(0, 42),
            exit(3, 7),
            control_frame(
                FrameKind::Diagnostic,
                b"\r\nMiniOS payload: ok processes=4 switches=5\n",
            ),
        ];
        let valid = frames.concat();
        verify_proc_fault_result(TEST_COMMAND, Some(0), &valid).unwrap();
        assert!(verify_proc_fault_result(TEST_COMMAND, Some(1), &valid).is_err());
        for omitted in 0..frames.len() {
            let mut incomplete = frames.clone();
            incomplete.remove(omitted);
            assert!(
                verify_proc_fault_result(TEST_COMMAND, Some(0), &incomplete.concat()).is_err(),
                "frame {omitted}欠落を検出する"
            );
        }
        let mut premature = frames.clone();
        premature.swap(2, 6);
        assert!(verify_proc_fault_result(TEST_COMMAND, Some(0), &premature.concat()).is_err());
        let mut fatal = frames.clone();
        fatal.push(control_frame(FrameKind::GuestError, b"payload failed"));
        assert!(verify_proc_fault_result(TEST_COMMAND, Some(0), &fatal.concat()).is_err());
        let mut wrong_code = frames;
        wrong_code[2] = exit(1, 42);
        assert!(verify_proc_fault_result(TEST_COMMAND, Some(0), &wrong_code.concat()).is_err());
    }

    #[test]
    fn vm_and_elf_tests_select_their_features_and_exact_markers() {
        assert_eq!(TestKind::Vm.feature(), "qemu-test-vm");
        assert_eq!(TestKind::Vm.marker(), "[MINIOS_TEST] vm: ok");
        assert_eq!(TestKind::Elf.feature(), "qemu-test-elf");
        assert_eq!(TestKind::Elf.marker(), "[MINIOS_TEST] elf: ok");
        assert_eq!(TestKind::UserEntry.feature(), "qemu-test-user-entry");
        assert_eq!(
            TestKind::UserEntry.marker(),
            "[MINIOS_TEST] user-entry: reached"
        );
        assert_eq!(TestKind::UserTrap.feature(), "qemu-test-user-trap");
        assert_eq!(
            TestKind::UserTrap.marker(),
            "[MINIOS_TEST] user-trap: rejected"
        );
        assert_eq!(
            TestKind::UserTrap.forbidden_marker(),
            Some("[MINIOS_TEST] user-trap: ok")
        );
        assert_eq!(TestKind::UserSyscall.feature(), "qemu-test-user-syscall");
        assert_eq!(
            TestKind::UserSyscall.marker(),
            "[MINIOS_TEST] user-syscall: ok"
        );
        assert_eq!(TestKind::UserExit.feature(), "qemu-test-user-exit");
        assert_eq!(
            TestKind::UserExit.marker(),
            "[MINIOS_TEST] user-exit: ok code=42"
        );
        assert_eq!(TestKind::KernelStack.feature(), "qemu-test-kernel-stack");
        assert_eq!(
            TestKind::KernelStack.marker(),
            "[MINIOS_TEST] kernel-stack: overflow detected"
        );
        assert_eq!(
            TestKind::KernelStack.forbidden_marker(),
            Some("[MINIOS_TEST] user-exit: ok code=42")
        );
        for kind in [
            TestKind::Boot,
            TestKind::Timer,
            TestKind::Trap,
            TestKind::Memory,
            TestKind::Vm,
            TestKind::Elf,
            TestKind::UserEntry,
            TestKind::UserSyscall,
            TestKind::UserExit,
            TestKind::Sched,
            TestKind::Shell,
        ] {
            assert_eq!(kind.forbidden_marker(), None);
        }
    }

    // Catches a rejection test that resumes the guest and reports success
    // alongside the expected diagnostic.
    #[test]
    fn user_trap_rejection_requires_the_marker_and_forbids_the_success_marker() {
        let rejected = "OpenSBI\r\n[MINIOS_TEST] user-trap: rejected\r\n";
        let supervisor_page_rejected = concat!(
            "OpenSBI\r\n",
            "[MINIOS_TEST] user-trap: rejected\r\n",
            "MiniOS user trap: scause=0x000000000000000f ",
            "stval=0x0000000010000000\r\n",
        );

        assert!(
            verify_test_result(
                TEST_COMMAND,
                TestKind::UserTrap,
                Some(0),
                rejected.as_bytes()
            )
            .is_err()
        );
        assert_eq!(
            verify_test_result(
                TEST_COMMAND,
                TestKind::UserTrap,
                Some(0),
                supervisor_page_rejected.as_bytes()
            ),
            Ok(supervisor_page_rejected.to_owned())
        );
        assert_eq!(
            verify_test_result(
                TEST_COMMAND,
                TestKind::UserTrap,
                Some(0),
                "[MINIOS_TEST] user-trap: rejected\r\n[MINIOS_TEST] user-trap: ok\r\n".as_bytes()
            ),
            Err(QemuError::ForbiddenMarker {
                command: TEST_COMMAND.to_owned(),
                forbidden: USER_TRAP_OK_MARKER,
                output: "[MINIOS_TEST] user-trap: rejected\r\n[MINIOS_TEST] user-trap: ok\r\n"
                    .to_owned(),
            })
        );
        assert_eq!(
            verify_test_result(
                TEST_COMMAND,
                TestKind::UserTrap,
                Some(0),
                "[MINIOS_TEST] user-trap: rejected suffix\r\n".as_bytes()
            ),
            Err(QemuError::MissingMarker {
                command: TEST_COMMAND.to_owned(),
                expected: USER_TRAP_REJECTED_MARKER,
                output: "[MINIOS_TEST] user-trap: rejected suffix\r\n".to_owned(),
            })
        );
        assert_eq!(
            verify_test_result(
                TEST_COMMAND,
                TestKind::UserTrap,
                Some(1),
                rejected.as_bytes()
            ),
            Err(QemuError::Failed {
                command: TEST_COMMAND.to_owned(),
                status: Some(1),
                output: rejected.to_owned(),
            })
        );
    }

    // Catches accepting the cleanup marker when the guest write calls failed
    // and only the final Exit frame reached the UART.
    #[test]
    fn user_exit_requires_stdout_stderr_and_exit_control_frames() {
        let output =
            "OpenSBI\nMCF1\u{4}\0\0\0\u{4}\0\0\0*\0\0\0\r\n[MINIOS_TEST] user-exit: ok code=42\r\n";

        assert!(
            verify_test_result(TEST_COMMAND, TestKind::UserExit, Some(0), output.as_bytes())
                .is_err(),
            "the marker alone must not hide missing stdout/stderr frames"
        );

        let complete = concat!(
            "OpenSBI\n",
            "MCF1\u{2}\0\0\0\u{3}\0\0\0MK5",
            "MCF1\u{3}\0\0\0\u{3}\0\0\0MK5",
            "MCF1\u{4}\0\0\0\u{4}\0\0\0*\0\0\0",
            "\r\n[MINIOS_TEST] user-exit: ok code=42\r\n"
        );
        assert_eq!(
            verify_test_result(
                TEST_COMMAND,
                TestKind::UserExit,
                Some(0),
                complete.as_bytes()
            ),
            Ok(complete.to_owned())
        );
    }

    // Catches a net test that passes while the guest misreads its MAC: QEMU's
    // ARP reply goes to whatever address the guest sent, so the address the
    // kernel reports is checked against the one QEMU was given.
    #[test]
    fn net_tests_require_the_mac_given_to_qemu() {
        for (kind, marker) in [
            (TestKind::NetArp, NET_ARP_MARKER),
            (TestKind::NetPing, NET_PING_MARKER),
        ] {
            let reported = format!(
                "OpenSBI\r\n[MINIOS_TEST] net: virtio-net at 0x10001000 mac=[52, 54, 00, 12, 34, 56]\r\n{marker}\r\n"
            );
            assert_eq!(
                verify_test_result(TEST_COMMAND, kind, Some(0), reported.as_bytes()),
                Ok(reported.clone())
            );

            for wrong in [
                // 32-bit loadで読み、status=offの範囲外を0xffと読んだMAC。
                "[MINIOS_TEST] net: virtio-net at 0x10001000 mac=[52, 54, 00, 12, ff, ff]",
                "[MINIOS_TEST] net: virtio-net at  mac=[52, 54, 00, 12, 34, 56]",
                "[MINIOS_TEST] net: virtio-net at 0x10001000 mac=[52, 54, 00, 12, 34, 56] extra",
            ] {
                let output = format!("{wrong}\r\n{marker}\r\n");
                assert_eq!(
                    verify_test_result(TEST_COMMAND, kind, Some(0), output.as_bytes()),
                    Err(QemuError::MissingMarker {
                        command: TEST_COMMAND.to_owned(),
                        expected: NET_GUEST_MAC_LINE,
                        output: output.clone(),
                    }),
                    "{wrong}"
                );
            }
        }
    }

    // Catches the MAC line and the QEMU device drifting apart, or the net
    // device losing the status=off that shrinks its config space to the MAC.
    #[test]
    fn net_device_is_given_the_mac_the_marker_line_expects() {
        let bytes: Vec<u8> = NET_GUEST_MAC
            .split(':')
            .map(|byte| u8::from_str_radix(byte, 16).expect("hex MAC byte"))
            .collect();
        assert_eq!(bytes.len(), 6);
        assert!(NET_GUEST_MAC_LINE.ends_with(&format!(" mac={bytes:02x?}")));

        let (_, line) = qemu_command_with_net(Path::new("kernel.elf"), 1);
        assert!(
            line.contains(&format!("mac={NET_GUEST_MAC},status=off")),
            "{line}"
        );
    }

    #[test]
    fn test_qemu_args_are_headless_and_single_hart() {
        let args = qemu_args(Path::new("kernel.elf"), 1);
        assert!(contains_pair(&args, "-machine", "virt"));
        assert!(contains_pair(&args, "-m", "128M"));
        assert!(contains_pair(&args, "-smp", "1"));
        assert!(contains_pair(&args, "-bios", "default"));
        assert!(contains_pair(&args, "-kernel", "kernel.elf"));
        assert!(contains_pair(&args, "-serial", "stdio"));
        assert!(contains_pair(&args, "-monitor", "none"));
        assert!(contains_pair(&args, "-display", "none"));
    }

    #[test]
    fn qemu_args_and_every_device_builder_take_the_requested_hart_count() {
        let kernel = Path::new("kernel.elf");
        let file = Path::new("payload.mcb");
        assert!(contains_pair(&qemu_args(kernel, 2), "-smp", "2"));
        for (_, line) in [
            qemu_command(kernel, 2),
            qemu_command_with_payload(kernel, 2, file),
            qemu_command_with_disk(kernel, 2, file),
            qemu_command_with_payload_and_disk(kernel, 2, file, file),
            qemu_command_with_net(kernel, 2),
            qemu_command_with_payload_and_net(kernel, 2, file),
        ] {
            assert!(line.contains("'-smp' '2'"), "{line}");
            assert!(!line.contains("'-smp' '1'"), "{line}");
        }
    }

    #[test]
    fn boot_hart_is_read_from_the_opensbi_banner() {
        let banner = "Domain0 Boot HART         : 0\nBoot HART ID              : 1\nBoot HART Domain          : root\n";
        assert_eq!(boot_hart(banner), Some("1"));
        assert_eq!(
            boot_hart("Domain0 Boot HART : 0\n[MINIOS_TEST] boot: ok\n"),
            None
        );
    }

    // Catches an smp test that would follow `--smp` (and so could run on one
    // hart, where it cannot pass), or a plain test pinned to a hart count.
    #[test]
    fn only_the_smp_tests_fix_their_hart_count() {
        for kind in [
            TestKind::SmpBoot,
            TestKind::SmpTimer,
            TestKind::SmpIpi,
            TestKind::SmpIrq,
            TestKind::SmpHeap,
            TestKind::SmpSched,
            TestKind::SmpWake,
            TestKind::SmpStack,
            TestKind::SmpKill,
        ] {
            assert_eq!(kind.fixed_harts(), Some(2), "{kind:?}");
        }
        assert_eq!(TestKind::SmpFour.fixed_harts(), Some(4));
        assert_eq!(TestKind::SmpFour.feature(), TestKind::SmpSched.feature());
        for kind in [
            TestKind::Boot,
            TestKind::Payload,
            TestKind::NetUdp,
            TestKind::Shell,
        ] {
            assert_eq!(kind.fixed_harts(), None, "{kind:?}");
        }
    }

    #[test]
    fn qemu_command_line_shell_quotes_the_program_kernel_and_every_flag() {
        assert_eq!(
            qemu_command_line(Path::new("/tmp/kernel image's.elf")),
            "'qemu-system-riscv64' '-machine' 'virt' '-m' '128M' '-smp' '1' '-bios' 'default' '-kernel' '/tmp/kernel image'\\''s.elf' '-serial' 'stdio' '-monitor' 'none' '-display' 'none'"
        );
    }

    #[test]
    fn successful_boot_requires_the_exact_marker() {
        let output = "MiniOS booting...\n";

        assert_eq!(
            verify_test_result(TEST_COMMAND, TestKind::Boot, Some(0), output.as_bytes()),
            Err(QemuError::MissingMarker {
                command: TEST_COMMAND.to_owned(),
                expected: BOOT_MARKER,
                output: output.to_owned(),
            })
        );
    }

    #[test]
    fn marker_must_be_an_exact_normalized_line() {
        for output in [
            "[MINIOS_TEST] boot: okay\n",
            "prefix [MINIOS_TEST] boot: ok\n",
            "[MINIOS_TEST] boot: ok suffix\n",
        ] {
            assert_eq!(
                verify_test_result(TEST_COMMAND, TestKind::Boot, Some(0), output.as_bytes()),
                Err(QemuError::MissingMarker {
                    command: TEST_COMMAND.to_owned(),
                    expected: BOOT_MARKER,
                    output: output.to_owned(),
                }),
                "accepted a near-match marker: {output:?}"
            );
        }

        assert_eq!(
            verify_test_result(
                TEST_COMMAND,
                TestKind::Boot,
                Some(0),
                "firmware\r\n[MINIOS_TEST] boot: ok\r\n".as_bytes()
            ),
            Ok("firmware\r\n[MINIOS_TEST] boot: ok\r\n".to_owned())
        );
    }

    #[test]
    fn successful_trap_requires_the_exact_trap_marker() {
        let output = "[MINIOS_TEST] boot: ok\n";

        assert_eq!(
            verify_test_result(TEST_COMMAND, TestKind::Trap, Some(0), output.as_bytes()),
            Err(QemuError::MissingMarker {
                command: TEST_COMMAND.to_owned(),
                expected: TRAP_MARKER,
                output: output.to_owned(),
            })
        );
    }

    #[test]
    fn successful_timer_requires_the_exact_timer_marker() {
        let output = "[MINIOS_TEST] boot: ok\n";

        assert_eq!(
            verify_test_result(TEST_COMMAND, TestKind::Timer, Some(0), output.as_bytes()),
            Err(QemuError::MissingMarker {
                command: TEST_COMMAND.to_owned(),
                expected: TIMER_MARKER,
                output: output.to_owned(),
            })
        );
    }

    #[test]
    fn successful_memory_requires_the_exact_memory_marker() {
        let output = "[MINIOS_TEST] timer: ok\n";

        assert_eq!(
            verify_test_result(TEST_COMMAND, TestKind::Memory, Some(0), output.as_bytes()),
            Err(QemuError::MissingMarker {
                command: TEST_COMMAND.to_owned(),
                expected: MEMORY_MARKER,
                output: output.to_owned(),
            })
        );
    }

    #[test]
    fn shell_result_rejects_each_missing_stable_output() {
        let complete = complete_shell_output();

        for missing in [
            "help      Show available commands",
            "info      Show system information",
            "uptime    Show elapsed time",
            "memory    Show physical memory statistics",
            "ls        List a directory",
            "cat       Read a file",
            "rm        Remove a file",
            "mkdir     Create a directory",
            "rmdir     Remove an empty directory",
            "mv        Rename a file or directory",
            "clear     Clear the terminal",
            "shutdown  Shut down MiniOS",
            "MiniOS 0.1.0 on RISC-V 64",
            "hart id: 0",
            "unknown command: not-a-command; try 'help'",
            "shutting down",
        ] {
            let output = complete.replace(missing, "");
            assert_eq!(
                verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
                Err(QemuError::MissingShellOutput {
                    command: TEST_COMMAND.to_owned(),
                    expected: missing,
                    output,
                })
            );
        }
    }

    #[test]
    fn shell_result_rejects_a_nonnumeric_uptime() {
        let output = complete_shell_output().replace("uptime: 10 ms", "uptime: nope ms");

        assert_eq!(
            verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
            Err(QemuError::MissingShellOutput {
                command: TEST_COMMAND.to_owned(),
                expected: "uptime: <number> ms",
                output,
            })
        );
    }

    #[test]
    fn shell_result_requires_hart_zero_immediately_after_info() {
        let output = complete_shell_output().replace("hart id: 0\n", "");

        assert_eq!(
            verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
            Err(QemuError::MissingShellOutput {
                command: TEST_COMMAND.to_owned(),
                expected: "hart id: 0",
                output,
            })
        );
    }

    #[test]
    fn shell_result_requires_numeric_ticks_immediately_after_uptime() {
        let output = complete_shell_output().replace("ticks: 1", "ticks: several");

        assert_eq!(
            verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
            Err(QemuError::MissingShellOutput {
                command: TEST_COMMAND.to_owned(),
                expected: "ticks: <number>",
                output,
            })
        );
    }

    #[test]
    fn shell_result_rejects_nonnumeric_memory_stats() {
        let output = complete_shell_output().replace(
            "memory: total=32231 allocated=0 free=32231 pages",
            "memory: total=many allocated=none free=lots pages",
        );

        assert_eq!(
            verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
            Err(QemuError::MissingShellOutput {
                command: TEST_COMMAND.to_owned(),
                expected: "memory: total=<number> allocated=<number> free=<number> pages",
                output,
            })
        );
    }

    #[test]
    fn shell_result_requires_each_prompt_and_command_echo() {
        for expected in [
            "minios> help",
            "minios> info",
            "minios> uptime",
            "minios> memory",
            "minios> not-a-command",
            "minios> shutdown",
        ] {
            let output = complete_shell_output().replace(expected, "missing prompt and echo");
            assert_eq!(
                verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
                Err(QemuError::MissingShellOutput {
                    command: TEST_COMMAND.to_owned(),
                    expected,
                    output,
                })
            );
        }
    }

    #[test]
    fn shell_result_rejects_prompt_prefix_near_matches() {
        let output = complete_shell_output().replacen("minios> help", "minios> helper", 1);

        assert_eq!(
            verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
            Err(QemuError::MissingShellOutput {
                command: TEST_COMMAND.to_owned(),
                expected: "minios> help",
                output,
            })
        );
    }

    #[test]
    fn shell_result_rejects_out_of_order_responses() {
        let output = complete_shell_output().replace(
            "help      Show available commands\ninfo      Show system information",
            "info      Show system information\nhelp      Show available commands",
        );

        assert_eq!(
            verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
            Err(QemuError::MissingShellOutput {
                command: TEST_COMMAND.to_owned(),
                expected: "help      Show available commands",
                output,
            })
        );
    }

    #[test]
    fn shell_result_rejects_out_of_order_commands() {
        let output = complete_shell_output().replace(
            "minios> uptime\nuptime: 10 ms\nticks: 1\nminios> memory\nmemory: total=32231 allocated=0 free=32231 pages",
            "minios> memory\nmemory: total=32231 allocated=0 free=32231 pages\nminios> uptime\nuptime: 10 ms\nticks: 1",
        );

        assert_eq!(
            verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
            Err(QemuError::MissingShellOutput {
                command: TEST_COMMAND.to_owned(),
                expected: "minios> uptime",
                output,
            })
        );
    }

    // 2 hartのQEMUではOpenSBIがhart 1からkernelを起動することがあり、
    // kernelはそのhartを`info`で表示する。hart 0の固定は、その回だけ
    // `check`の2 hart段階を落とした。
    #[test]
    fn shell_result_expects_the_hart_that_opensbi_booted() {
        let banner = "Boot HART ID              : 1\nMiniOS booting...\nhart id: 1\n";
        let booted_on_one = format!(
            "{banner}{}",
            complete_shell_output().replace("hart id: 0\n", "hart id: 1\n")
        );
        assert!(verify_shell_result(TEST_COMMAND, Some(0), booted_on_one.as_bytes()).is_ok());

        let stale = format!("{banner}{}", complete_shell_output());
        assert_eq!(
            verify_shell_result(TEST_COMMAND, Some(0), stale.as_bytes()),
            Err(QemuError::MissingShellOutput {
                command: TEST_COMMAND.to_owned(),
                expected: "hart id: 1",
                output: stale.clone(),
            })
        );
        let booted_on_zero = format!("Boot HART ID              : 0\n{}", complete_shell_output());
        assert!(verify_shell_result(TEST_COMMAND, Some(0), booted_on_zero.as_bytes()).is_ok());
    }

    #[test]
    fn shell_result_rejects_a_repeated_prompt() {
        let output = complete_shell_output().replace(
            "MiniOS 0.1.0 on RISC-V 64\nhart id: 0",
            "MiniOS 0.1.0 on RISC-V 64\nminios> info\nhart id: 0",
        );

        assert_eq!(
            verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
            Err(QemuError::MissingShellOutput {
                command: TEST_COMMAND.to_owned(),
                expected: "hart id: 0",
                output,
            })
        );
    }

    #[test]
    fn shell_result_rejects_unexpected_output_inside_the_sequence() {
        let output = complete_shell_output().replace(
            "ticks: 1\nminios> memory",
            "ticks: 1\nunexpected\nminios> memory",
        );

        assert_eq!(
            verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
            Err(QemuError::MissingShellOutput {
                command: TEST_COMMAND.to_owned(),
                expected: "minios> memory",
                output,
            })
        );
    }

    #[test]
    fn shell_result_accepts_crlf_and_trailing_blank_lines() {
        let output = complete_shell_output().replace('\n', "\r\n") + "\r\n\r\n";

        assert_eq!(
            verify_shell_result(TEST_COMMAND, Some(0), output.as_bytes()),
            Ok(output)
        );
    }

    #[test]
    fn timeout_error_reports_the_configured_deadline() {
        let error = QemuError::TimedOut {
            command: TEST_COMMAND.to_owned(),
            deadline: Duration::from_millis(1250),
            output: "partial UART transcript".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "QEMU test timed out after 1.250 seconds:\ncommand: 'qemu-system-riscv64' '-kernel' 'kernel.elf'\npartial UART transcript"
        );
    }

    #[test]
    fn udp_echo_error_reports_the_address_stage_and_cause() {
        let error = QemuError::UdpEcho {
            address: UDP_ECHO_ADDRESS.to_owned(),
            stage: "bind",
            error: "Address already in use (os error 98)".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "could not start the host UDP echo on 127.0.0.1:7777 (bind):\nAddress already in use (os error 98)"
        );
    }

    #[test]
    fn udp_echo_names_an_address_already_in_use() {
        let holder = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind an ephemeral port");
        let address = holder.local_addr().expect("local address").to_string();

        let Err(QemuError::UdpEcho {
            address: reported,
            stage,
            error,
        }) = UdpEcho::start_at(&address)
        else {
            panic!("binding an address in use must fail with a UDP echo error");
        };

        assert_eq!(reported, address);
        assert_eq!(stage, "bind");
        assert!(
            error.ends_with(
                "\nanother process is already using this address; stop it and run the test again"
            ),
            "{error}"
        );
    }

    #[test]
    fn bundle_error_reports_the_stage_and_cause() {
        let error = QemuError::Bundle {
            stage: "guest build",
            error: "guest build failed with status 101".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "could not build the QEMU test bundle (guest build):\nguest build failed with status 101"
        );
    }

    fn complete_shell_output() -> String {
        [
            "minios> help",
            "help      Show available commands",
            "info      Show system information",
            "uptime    Show elapsed time",
            "memory    Show physical memory statistics",
            "ls        List a directory",
            "cat       Read a file",
            "rm        Remove a file",
            "mkdir     Create a directory",
            "rmdir     Remove an empty directory",
            "mv        Rename a file or directory",
            "clear     Clear the terminal",
            "shutdown  Shut down MiniOS",
            "minios> info",
            "MiniOS 0.1.0 on RISC-V 64",
            "hart id: 0",
            "minios> uptime",
            "uptime: 10 ms",
            "ticks: 1",
            "minios> memory",
            "memory: total=32231 allocated=0 free=32231 pages",
            "minios> ls",
            "        18 HELLO.TXT",
            "<DIR> DOCS",
            "        19 Long File Name.txt",
            "minios> ls DOCS",
            "        17 NOTE.TXT",
            "       204 CHILD.ELF",
            "       200 FDCHILD.ELF",
            "       200 PIPECH.ELF",
            "minios> cat DOCS/NOTE.TXT",
            "note inside docs",
            "minios> cat Long File Name.txt",
            "long file contents",
            "minios> rm Long File Name.txt",
            "minios> ls",
            "        18 HELLO.TXT",
            "<DIR> DOCS",
            "minios> cat Long File Name.txt",
            "virtio: file not found",
            "minios> mkdir NEWDIR",
            "minios> ls",
            "        18 HELLO.TXT",
            "<DIR> DOCS",
            "<DIR> NEWDIR",
            "minios> rmdir DOCS",
            "virtio: directory not empty",
            "minios> rmdir NEWDIR",
            "minios> ls",
            "        18 HELLO.TXT",
            "<DIR> DOCS",
            "minios> mv HELLO.TXT WORLD.TXT",
            "minios> ls",
            "        18 WORLD.TXT",
            "<DIR> DOCS",
            "minios> mv WORLD.TXT HELLO.TXT",
            "minios> mv DOCS NOTESD",
            "minios> ls",
            "        18 HELLO.TXT",
            "<DIR> NOTESD",
            "minios> cat NOTESD/NOTE.TXT",
            "note inside docs",
            "minios> mv NOTESD DOCS",
            "minios> mv HELLO.TXT DOCS/MOVED.TXT",
            "minios> ls",
            "<DIR> DOCS",
            "minios> cat DOCS/MOVED.TXT",
            "hello from virtio",
            "minios> mv DOCS/MOVED.TXT HELLO.TXT",
            "minios> not-a-command",
            "unknown command: not-a-command; try 'help'",
            "minios> shutdown",
            "shutting down",
        ]
        .join("\n")
    }

    // Catches a bundle whose header, manifest, padding, ELF placement, or
    // digest drifts from the canonical layout the kernel parser validates.
    #[test]
    fn payload_bundle_is_canonical_and_self_consistent() {
        let bundle = payload_bundle_bytes().expect("fixture bundle must build");
        assert_eq!(&bundle[0..8], b"MINICTR\0");
        assert_eq!(&bundle[8..10], &1u16.to_le_bytes());
        let total_len = u64::from_le_bytes(bundle[16..24].try_into().unwrap());
        assert_eq!(total_len as usize, bundle.len());
        let manifest_len = u64::from_le_bytes(bundle[32..40].try_into().unwrap()) as usize;
        assert_eq!(&bundle[96..96 + manifest_len], b"version=1\nname=hello\n");
        let manifest_end = 96 + manifest_len;
        let elf_offset = u64::from_le_bytes(bundle[40..48].try_into().unwrap()) as usize;
        assert_eq!(elf_offset, manifest_end + (8 - manifest_end % 8) % 8);
        assert_eq!(
            bundle[manifest_end..elf_offset],
            vec![0u8; elf_offset - manifest_end]
        );
        assert!(bundle[elf_offset..].starts_with(b"\x7fELF"));
        assert_eq!(
            u64::from_le_bytes(bundle[48..56].try_into().unwrap()),
            (bundle.len() - elf_offset) as u64
        );

        // digestを自力で再計算し、headerのdigest fieldと一致することへ確認する。
        let mut digest_input = Vec::new();
        let mut zeroed = bundle[..96].to_vec();
        zeroed[56..88].fill(0);
        digest_input.extend_from_slice(&zeroed);
        digest_input.extend_from_slice(&bundle[96..]);
        assert_eq!(&bundle[56..88], &crate::bundle::sha256(&digest_input)[..]);
    }

    // Catches a payload ELF that stops emitting stdout/stderr/exit or changes
    // the written bytes the frame assertions depend on.
    #[test]
    fn payload_elf_is_deterministic_and_minimal() {
        assert_eq!(payload_elf_bytes(), payload_elf_bytes());
        assert!(payload_elf_bytes().starts_with(b"\x7fELF"));
        assert_eq!(payload_elf_bytes().len(), 0x1000 + 21 * 4);
        // 最後の命令はecall (exit) であり、その手前はa7=2 (Exit) の設定である。
        let code = &payload_elf_bytes()[0x1000..];
        // 最後は安全ループ (jal x0, 0)、その手前がecall (exit) である。
        assert_eq!(&code[code.len() - 4..], &0x0000_006fu32.to_le_bytes());
        assert_eq!(
            &code[code.len() - 8..code.len() - 4],
            &0x0000_0073u32.to_le_bytes()
        );
    }

    // Catches a loader argument drift that would place the bundle outside the
    // reserved window the kernel validates.
    #[test]
    fn payload_qemu_command_carries_the_reserved_window_loader() {
        let (command, command_line) =
            qemu_command_with_payload(Path::new("kernel.elf"), 1, Path::new("/tmp/hello.mcb"));
        let args: Vec<String> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert!(contains_pair(
            &args,
            "-device",
            "loader,file=/tmp/hello.mcb,addr=0x87800000,force-raw=on"
        ));
        assert!(command_line.contains("loader,file=/tmp/hello.mcb"));
    }

    // Catches an args bundle that stops embedding the built Rust guest, or
    // drifts from the canonical manifest layout the kernel argv collector
    // parses (name first, then arg= lines).
    #[test]
    fn payload_args_bundle_carries_the_built_guest_and_manifest_arguments() {
        let bundle = payload_args_bundle_bytes(crate::guest::guest_bytes())
            .expect("guest bundle must build");
        let manifest_len = u64::from_le_bytes(bundle[32..40].try_into().unwrap()) as usize;
        assert_eq!(
            &bundle[96..96 + manifest_len],
            b"version=1\nname=hello\narg=alpha\narg=bravo\n"
        );
        // ELF payloadはbuild済みRust guestそのものである。
        let elf_offset = u64::from_le_bytes(bundle[40..48].try_into().unwrap()) as usize;
        assert_eq!(&bundle[elf_offset..], crate::guest::guest_bytes());
    }

    // Catches an args run that drops an argument frame, reorders them, or
    // emits anything besides the exact Ready/argv/Exit/cleanup sequence.
    #[test]
    fn payload_args_verification_requires_each_argument_frame_in_order() {
        let mut output = b"OpenSBI\n[ok] traps\n".to_vec();
        for frame in PAYLOAD_ARGS_EXPECTED_FRAMES {
            output.extend_from_slice(frame);
        }
        assert!(verify_payload_args_result(TEST_COMMAND, Some(0), &output).is_ok());

        let mut reordered = b"boot\n".to_vec();
        for index in [0usize, 2, 1, 3, 4, 5] {
            reordered.extend_from_slice(PAYLOAD_ARGS_EXPECTED_FRAMES[index]);
        }
        assert!(matches!(
            verify_payload_args_result(TEST_COMMAND, Some(0), &reordered),
            Err(QemuError::PayloadFrames { .. })
        ));
        assert!(matches!(
            verify_payload_args_result(TEST_COMMAND, Some(1), &output),
            Err(QemuError::Failed { .. })
        ));
    }

    // payload-argsにはstderr frameがないため、二つのpayload検査で共有する
    // 診断がstderrを必須と誤記しないことを確かめる。
    #[test]
    fn payload_frame_error_describes_both_payload_test_variants() {
        let error = QemuError::PayloadFrames {
            command: TEST_COMMAND.to_owned(),
            output: "boot output".to_owned(),
        };
        let message = error.to_string();

        assert!(message.contains("expected control-frame sequence"));
        assert!(!message.contains("stdout/stderr"));
    }

    // Catches a payload run that misses any of the five control frames or
    // reorders them.
    #[test]
    fn payload_verification_requires_the_exact_frame_sequence() {
        let output = complete_payload_output();
        assert_eq!(
            verify_payload_result(TEST_COMMAND, Some(0), &output).map(|_| ()),
            Ok(())
        );

        let truncated = {
            let expected = PAYLOAD_EXPECTED_FRAMES.concat();
            [b"boot\n".as_slice(), &expected[..expected.len() - 4]].concat()
        };
        assert!(matches!(
            verify_payload_result(TEST_COMMAND, Some(0), &truncated),
            Err(QemuError::PayloadFrames { .. })
        ));
        assert!(matches!(
            verify_payload_result(TEST_COMMAND, Some(1), &output),
            Err(QemuError::Failed { .. })
        ));
    }

    // Catches accepting UART text after Ready, where the payload contract
    // requires every remaining byte to belong to a control frame.
    #[test]
    fn payload_verification_rejects_plain_uart_after_ready() {
        let mut output = complete_payload_output();
        output.push(b'!');

        assert!(matches!(
            verify_payload_result(TEST_COMMAND, Some(0), &output),
            Err(QemuError::PayloadFrames { .. })
        ));
    }

    // Catches accepting a complete but unsupported control frame after the
    // expected payload result.
    #[test]
    fn payload_verification_rejects_unknown_frame_after_ready() {
        let mut output = complete_payload_output();
        output.extend_from_slice(b"MCF1\x7f\0\0\0\0\0\0\0");

        assert!(matches!(
            verify_payload_result(TEST_COMMAND, Some(0), &output),
            Err(QemuError::PayloadFrames { .. })
        ));
    }

    // Catches accepting a second Ready frame after the expected sequence.
    #[test]
    fn payload_verification_rejects_out_of_order_frame_after_ready() {
        let mut output = complete_payload_output();
        output.extend_from_slice(PAYLOAD_READY_FRAME);

        assert!(matches!(
            verify_payload_result(TEST_COMMAND, Some(0), &output),
            Err(QemuError::PayloadFrames { .. })
        ));
    }

    // Catches accepting a partial header that leaves unconsumed bytes after
    // the expected frame sequence.
    #[test]
    fn payload_verification_rejects_truncated_frame_after_ready() {
        let mut output = complete_payload_output();
        output.extend_from_slice(b"MCF1\x02");

        assert!(matches!(
            verify_payload_result(TEST_COMMAND, Some(0), &output),
            Err(QemuError::PayloadFrames { .. })
        ));
    }

    #[test]
    fn drains_large_stdout_and_stderr_before_the_deadline() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "yes stdout | head -c 131072; yes stderr | head -c 131072 >&2; printf '[MINIOS_TEST] boot: ok'",
        ]);

        let completed = run_command_with_capture(
            command,
            "'sh' '-c' 'large-output fixture'".to_owned(),
            Duration::from_secs(2),
        )
        .expect("concurrently drained process must complete");

        assert_eq!(completed.status.code(), Some(0));
        assert!(completed.output.len() >= 262_144);
        assert!(has_text(&completed.output, BOOT_MARKER));
    }

    // Catches the capture turning bytes that are not UTF-8, such as a control
    // frame's length byte 0x85, into replacement characters before a verifier
    // reads the frames.
    #[test]
    fn capture_keeps_bytes_that_are_not_utf8() {
        let mut command = Command::new("sh");
        command.args(["-c", r"printf 'A\205\377\310B'"]);

        let completed = run_command_with_capture(
            command,
            "'sh' '-c' 'non-UTF-8 fixture'".to_owned(),
            Duration::from_secs(2),
        )
        .expect("fixture process must complete");

        assert_eq!(completed.status.code(), Some(0));
        assert_eq!(completed.output, b"A\x85\xff\xc8B");
    }

    // Catches a payload verifier reading frames from a lossy string again: a
    // frame whose payload is 128 bytes or longer has a length byte of 0x80 or
    // above, which is not UTF-8 on its own.
    #[test]
    fn exact_frame_verification_reads_frames_of_128_bytes_or_more() {
        let stdout = control_frame(FrameKind::Stdout, &[b'x'; 200]);
        let expected: [&[u8]; 3] = [PAYLOAD_READY_FRAME, &stdout, PAYLOAD_EXIT_FRAME];
        let output = [b"OpenSBI\n".as_slice(), &expected.concat()].concat();

        assert!(String::from_utf8(output.clone()).is_err());
        assert!(verify_exact_frames(TEST_COMMAND, Some(0), &output, &expected).is_ok());
    }

    #[test]
    fn timeout_reaps_process_and_preserves_both_streams() {
        let pid_file = std::env::temp_dir().join(format!(
            "minios-qemu-test-pid-{}-{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock must be after Unix epoch")
                .as_nanos()
        ));
        let mut command = Command::new("sh");
        command.args([
            "-c",
            &format!(
                "echo $$ > '{}'; printf stdout-before-timeout; printf stderr-before-timeout >&2; exec sleep 30",
                shell_quote_path(&pid_file)
            ),
        ]);

        let command_line = "'sh' '-c' 'timeout fixture'".to_owned();
        let error =
            run_command_with_capture(command, command_line.clone(), Duration::from_millis(50))
                .expect_err("sleeping process must time out");
        let display = error.to_string();
        let output = match error {
            QemuError::TimedOut {
                command, output, ..
            } => {
                assert_eq!(command, command_line);
                output
            }
            other => panic!("expected timeout, got {other:?}"),
        };

        assert!(output.contains("stdout-before-timeout"));
        assert!(output.contains("stderr-before-timeout"));
        assert!(display.contains("command: 'sh' '-c' 'timeout fixture'"));
        assert!(display.contains("stdout-before-timeout"));
        assert!(display.contains("stderr-before-timeout"));
        let pid = fs::read_to_string(&pid_file).expect("timed-out process must record its PID");
        let status = Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .expect("kill must start");
        let _ = fs::remove_file(&pid_file);
        assert!(!status.success(), "timed-out child must have been reaped");
    }

    // Catches the user-trap path bypassing the shared timeout cleanup after
    // emitting its expected rejection diagnostic.
    #[test]
    fn user_trap_harness_reaps_a_timed_out_negative_result() {
        let pid_file = std::env::temp_dir().join(format!(
            "minios-user-trap-pid-{}-{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock must be after Unix epoch")
                .as_nanos()
        ));
        let mut command = Command::new("sh");
        command.args([
            "-c",
            &format!(
                "echo $$ > '{}'; printf '{}'; exec sleep 30",
                shell_quote_path(&pid_file),
                USER_TRAP_REJECTED_MARKER,
            ),
        ]);

        let command_line = "'sh' '-c' 'user-trap timeout fixture'".to_owned();
        let error = run_marker_test(
            TestKind::UserTrap,
            command,
            command_line.clone(),
            Duration::from_millis(50),
        )
        .expect_err("the sleeping user-trap fixture must time out");
        let output = match error {
            QemuError::TimedOut {
                command, output, ..
            } => {
                assert_eq!(command, command_line);
                output
            }
            other => panic!("expected timeout, got {other:?}"),
        };

        assert!(output.contains(USER_TRAP_REJECTED_MARKER));
        assert!(!output.contains(USER_TRAP_OK_MARKER));
        let pid = fs::read_to_string(&pid_file).expect("timed-out process must record its PID");
        let status = Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .expect("kill must start");
        let _ = fs::remove_file(&pid_file);
        assert!(
            !status.success(),
            "the timed-out user-test child must be killed and reaped"
        );
    }

    // Catches a sched run whose two processes executed strictly one after the
    // other (no preemption evidence), or that never reported a timer switch.
    #[test]
    fn sched_verification_requires_interleaved_output_and_switches() {
        let proc_exit = |pid: u32, code: u32| {
            control_frame(FrameKind::ProcExit, &ProcExitPayload { pid, code }.encode())
        };

        let mut interleaved = b"OpenSBI\n".to_vec();
        interleaved.extend_from_slice(PAYLOAD_READY_FRAME);
        interleaved.extend(control_frame(
            FrameKind::Diagnostic,
            b"MiniOS sched: spawned pid=0 name=spin\n",
        ));
        interleaved.extend(control_frame(
            FrameKind::Diagnostic,
            b"MiniOS sched: spawned pid=1 name=quick\n",
        ));
        interleaved.extend(control_frame(FrameKind::Stdout, b"a1\n"));
        interleaved.extend(control_frame(FrameKind::Stdout, b"b1\nb2\nb3\n"));
        interleaved.extend(proc_exit(1, 7));
        interleaved.extend(control_frame(FrameKind::Stdout, b"a2\na3\n"));
        interleaved.extend(proc_exit(0, 0));
        interleaved.extend(control_frame(
            FrameKind::Diagnostic,
            b"\r\nMiniOS payload: ok processes=2 switches=3\n",
        ));
        assert_eq!(
            verify_sched_result(TEST_COMMAND, 1, Some(0), &interleaved).map(|_| ()),
            Ok(())
        );

        // 逐次実行: process Aが完走してからB — プリエンプションは起きていない。
        let mut sequential = b"OpenSBI\n".to_vec();
        sequential.extend_from_slice(PAYLOAD_READY_FRAME);
        sequential.extend(control_frame(FrameKind::Stdout, b"a1\na2\na3\n"));
        sequential.extend(control_frame(FrameKind::Stdout, b"b1\nb2\nb3\n"));
        sequential.extend(proc_exit(0, 0));
        sequential.extend(proc_exit(1, 7));
        sequential.extend(control_frame(
            FrameKind::Diagnostic,
            b"\r\nMiniOS payload: ok processes=2 switches=0\n",
        ));
        assert!(matches!(
            verify_sched_result(TEST_COMMAND, 1, Some(0), &sequential),
            Err(QemuError::PayloadFrames { .. })
        ));

        // 交差していてもswitches=0ならtimer切り替えの証拠にならない。
        let no_switches = replaced(&interleaved, b"switches=3", b"switches=0");
        assert!(matches!(
            verify_sched_result(TEST_COMMAND, 1, Some(0), &no_switches),
            Err(QemuError::PayloadFrames { .. })
        ));

        // 2 hartでは同時に走れるため、交差も切り替えも要求しない。
        for run in [&interleaved, &sequential, &no_switches] {
            assert_eq!(
                verify_sched_result(TEST_COMMAND, 2, Some(0), run).map(|_| ()),
                Ok(())
            );
        }
        // それでもprocess内のmarker順序と両方の終了は要求する。
        let reordered = replaced(&sequential, b"a1\na2\na3\n", b"a2\na1\na3\n");
        let lost_exit = replaced(&sequential, &proc_exit(1, 7), b"");
        for run in [&reordered, &lost_exit] {
            assert!(matches!(
                verify_sched_result(TEST_COMMAND, 2, Some(0), run),
                Err(QemuError::PayloadFrames { .. })
            ));
        }
    }

    /// smp-sched検査の出力。`processes`個のspinを報告し、`done`回の
    /// "spin done"、`exits`の`ProcExit`、`marker`の順に並べる。
    fn smp_sched_output(
        processes: usize,
        marker: &str,
        exits: &[(u32, u32)],
        done: usize,
    ) -> Vec<u8> {
        let mut output = b"OpenSBI\n".to_vec();
        output.extend_from_slice(PAYLOAD_READY_FRAME);
        for pid in 0..processes {
            output.extend(control_frame(
                FrameKind::Diagnostic,
                format!("MiniOS sched: spawned pid={pid} name=spin{pid}\n").as_bytes(),
            ));
        }
        for _ in 0..done {
            output.extend(control_frame(FrameKind::Stdout, b"spin done\n"));
        }
        for &(pid, code) in exits {
            output.extend(control_frame(
                FrameKind::ProcExit,
                &ProcExitPayload { pid, code }.encode(),
            ));
        }
        output.extend(control_frame(
            FrameKind::Diagnostic,
            format!("{marker}\r\n").as_bytes(),
        ));
        output.extend(control_frame(
            FrameKind::Diagnostic,
            format!("\r\nMiniOS payload: ok processes={processes} switches=0\n").as_bytes(),
        ));
        output
    }

    // Catches an smp-sched run whose processes never ran on two harts at
    // once, lost an exit, failed, or did not finish both spins.
    #[test]
    fn smp_sched_verification_requires_the_parallel_marker_and_both_exits() {
        let run = |marker: &str, exits: &[(u32, u32)], done: usize| {
            smp_sched_output(2, marker, exits, done)
        };
        let parallel = "[MINIOS_TEST] smp-sched: ok harts=2 parallel=2 dispatches=1,1";
        assert_eq!(
            verify_smp_sched_result(
                TEST_COMMAND,
                2,
                Some(0),
                &run(parallel, &[(1, 0), (0, 0)], 2)
            )
            .map(|_| ()),
            Ok(())
        );

        let serial = "[MINIOS_TEST] smp-sched: failed harts=2 parallel=1 dispatches=2,0";
        for output in [
            run(serial, &[(0, 0), (1, 0)], 2),
            run(parallel, &[(0, 0)], 2),
            run(parallel, &[(0, 0), (1, 3)], 2),
            run(parallel, &[(0, 0), (1, 0)], 1),
        ] {
            assert!(matches!(
                verify_smp_sched_result(TEST_COMMAND, 2, Some(0), &output),
                Err(QemuError::PayloadFrames { .. })
            ));
        }
        assert!(matches!(
            verify_smp_sched_result(
                TEST_COMMAND,
                2,
                Some(1),
                &run(parallel, &[(0, 0), (1, 0)], 2)
            ),
            Err(QemuError::Failed { .. })
        ));
    }

    // Catches an smp-four run that started fewer than four harts, never had
    // all four in U-mode at once, or lost one of the four spins.
    #[test]
    fn smp_four_verification_requires_all_four_harts_in_parallel() {
        let all = [(3, 0), (1, 0), (0, 0), (2, 0)];
        let parallel = "[MINIOS_TEST] smp-sched: ok harts=4 parallel=4 dispatches=1,2,1,1";
        assert_eq!(
            verify_smp_sched_result(
                TEST_COMMAND,
                4,
                Some(0),
                &smp_sched_output(4, parallel, &all, 4)
            )
            .map(|_| ()),
            Ok(())
        );

        for output in [
            // 3 hartしか同時に走らなかった。
            smp_sched_output(
                4,
                "[MINIOS_TEST] smp-sched: failed harts=4 parallel=3 dispatches=1,1,1,1",
                &all,
                4,
            ),
            // secondary hartを一つしか起こさなかった。
            smp_sched_output(
                4,
                "[MINIOS_TEST] smp-sched: failed harts=2 parallel=2 dispatches=2,2",
                &all,
                4,
            ),
            // 2 hartのmarkerは、4 hartの検査では成功にならない。
            smp_sched_output(
                4,
                "[MINIOS_TEST] smp-sched: ok harts=2 parallel=2 dispatches=2,2",
                &all,
                4,
            ),
            smp_sched_output(4, parallel, &all[..3], 4),
            smp_sched_output(4, parallel, &all, 3),
            smp_sched_output(2, parallel, &all, 4),
        ] {
            assert!(matches!(
                verify_smp_sched_result(TEST_COMMAND, 4, Some(0), &output),
                Err(QemuError::PayloadFrames { .. })
            ));
        }
    }

    // Catches an smp-wake run whose idle hart was never woken by an IPI, whose
    // victims were reaped only after the killer gave up its hart, which lost an
    // exit, or which did not finish the killer.
    #[test]
    fn smp_wake_verification_requires_the_ipi_marker_and_early_reaps() {
        let proc_exit = |pid: u32, code: u32| {
            control_frame(FrameKind::ProcExit, &ProcExitPayload { pid, code }.encode())
        };
        // `exits`は届いた順に並べる。"killer done"はkillerの終了の直前に出る。
        let run = |marker: &str, exits: &[(u32, u32)], done: usize| {
            let mut output = b"OpenSBI\n".to_vec();
            output.extend_from_slice(PAYLOAD_READY_FRAME);
            output.extend(control_frame(
                FrameKind::Diagnostic,
                b"MiniOS sched: spawned pid=0 name=killer\n",
            ));
            for pid in 1..=3 {
                output.extend(control_frame(
                    FrameKind::Diagnostic,
                    format!("MiniOS sched: spawned pid={pid} name=victim{pid}\n").as_bytes(),
                ));
                output.extend(control_frame(FrameKind::Stdout, b"r1\n"));
            }
            for &(pid, code) in exits {
                if pid == 0 {
                    for _ in 0..done {
                        output.extend(control_frame(FrameKind::Stdout, b"killer done\n"));
                    }
                }
                output.extend(proc_exit(pid, code));
            }
            output.extend(control_frame(
                FrameKind::Diagnostic,
                format!("{marker}\r\n").as_bytes(),
            ));
            output.extend(control_frame(
                FrameKind::Diagnostic,
                b"\r\nMiniOS payload: ok processes=4 switches=3\n",
            ));
            output
        };
        let woken = "[MINIOS_TEST] smp-wake: ok harts=2 ipi_wakes=3";
        let reaped_early = [(1, 75), (2, 75), (3, 75), (0, 0)];
        assert_eq!(
            verify_smp_wake_result(TEST_COMMAND, Some(0), &run(woken, &reaped_early, 1))
                .map(|_| ()),
            Ok(())
        );

        let ticked = "[MINIOS_TEST] smp-wake: failed harts=2 ipi_wakes=0";
        for output in [
            // IPIで起きたhartがいない。
            run(ticked, &reaped_early, 1),
            // 最後のvictimがkillerの終了後に回収された。
            run(woken, &[(1, 75), (2, 75), (0, 0), (3, 75)], 1),
            run(woken, &[(1, 75), (2, 75), (0, 0)], 1),
            run(woken, &[(1, 75), (2, 3), (3, 75), (0, 0)], 1),
            run(woken, &reaped_early, 0),
        ] {
            assert!(matches!(
                verify_smp_wake_result(TEST_COMMAND, Some(0), &output),
                Err(QemuError::PayloadFrames { .. })
            ));
        }
        assert!(matches!(
            verify_smp_wake_result(TEST_COMMAND, Some(1), &run(woken, &reaped_early, 1)),
            Err(QemuError::Failed { .. })
        ));
    }

    // Catches an smp-kill run whose busy victims were stopped only by the next
    // tick instead of the killer's IPI, which reaped a victim after the killer,
    // which lost an exit or the killer's output, or whose kernel did not report
    // all four processes.
    #[test]
    fn smp_kill_verification_requires_the_kill_kicks_and_early_reaps() {
        let proc_exit = |pid: u32, code: u32| {
            control_frame(FrameKind::ProcExit, &ProcExitPayload { pid, code }.encode())
        };
        // `exits`は届いた順に並べる。"killer done"はkillerの終了の直前に出る。
        let run = |marker: &str, exits: &[(u32, u32)], done: usize, summary: &str| {
            let mut output = b"OpenSBI\n".to_vec();
            output.extend_from_slice(PAYLOAD_READY_FRAME);
            output.extend(control_frame(
                FrameKind::Diagnostic,
                b"MiniOS sched: spawned pid=0 name=killer\n",
            ));
            for pid in 1..=3 {
                output.extend(control_frame(
                    FrameKind::Diagnostic,
                    format!("MiniOS sched: spawned pid={pid} name=victim{pid}\n").as_bytes(),
                ));
            }
            for &(pid, code) in exits {
                if pid == 0 {
                    for _ in 0..done {
                        output.extend(control_frame(FrameKind::Stdout, b"killer done\n"));
                    }
                }
                output.extend(proc_exit(pid, code));
            }
            output.extend(control_frame(
                FrameKind::Diagnostic,
                format!("{marker}\r\n").as_bytes(),
            ));
            output.extend(control_frame(FrameKind::Diagnostic, summary.as_bytes()));
            output
        };
        let kicked = "[MINIOS_TEST] smp-kill: ok harts=2 kicks=3";
        let reaped_early = [(1, 75), (2, 75), (3, 75), (0, 0)];
        let summary = "\r\nMiniOS payload: ok processes=4 switches=6\n";
        assert_eq!(
            verify_smp_kill_result(
                TEST_COMMAND,
                Some(0),
                &run(kicked, &reaped_early, 1, summary)
            )
            .map(|_| ()),
            Ok(())
        );

        let ticked = "[MINIOS_TEST] smp-kill: failed harts=2 kicks=0";
        for output in [
            // IPIで戻ったvictimがいない。
            run(ticked, &reaped_early, 1, summary),
            // 最後のvictimがkillerの終了後に回収された。
            run(kicked, &[(1, 75), (2, 75), (0, 0), (3, 75)], 1, summary),
            run(kicked, &[(1, 75), (2, 75), (0, 0)], 1, summary),
            // victimがkillされずに終わった。
            run(kicked, &[(1, 75), (2, 1), (3, 75), (0, 0)], 1, summary),
            run(kicked, &reaped_early, 0, summary),
            run(kicked, &reaped_early, 2, summary),
            run(
                kicked,
                &reaped_early,
                1,
                "\r\nMiniOS payload: ok processes=3 switches=6\n",
            ),
        ] {
            assert!(matches!(
                verify_smp_kill_result(TEST_COMMAND, Some(0), &output),
                Err(QemuError::PayloadFrames { .. })
            ));
        }
        assert!(matches!(
            verify_smp_kill_result(
                TEST_COMMAND,
                Some(1),
                &run(kicked, &reaped_early, 1, summary)
            ),
            Err(QemuError::Failed { .. })
        ));
    }

    // Catches an smp-stack run whose overflow was blamed on the other hart's
    // stack (the old shared stack top), which lost the trigger's output, which
    // let a process finish `exit`, or whose kernel never reached the marker.
    #[test]
    fn smp_stack_verification_requires_the_overflow_on_the_trigger_stack() {
        // 実機の診断と同じ133 byte。長さのbyteが0x85になり、UTF-8へ直すと壊れる。
        const OVERFLOW: &str = "\r\nMiniOS kernel stack overflow: sepc=0x00000000802281ea stval=0x0000000080308ef8 sp=0x0000000080308ee0 stack_top=0x0000000080319000\r\n";
        const TRAP: &str = "\r\nMiniOS kernel trap: scause=0x000000000000000f sepc=0x00000000802281ea stval=0x0000000080308ef8 sp=0x0000000080308ee0\r\n";
        assert!((128..256).contains(&OVERFLOW.len()));
        let run = |stdout: &[&str], errors: &[&str], exits: &[u32]| {
            let mut output = b"OpenSBI\n".to_vec();
            output.extend_from_slice(PAYLOAD_READY_FRAME);
            output.extend(control_frame(
                FrameKind::Diagnostic,
                b"MiniOS sched: spawned pid=0 name=trigger\n",
            ));
            output.extend(control_frame(
                FrameKind::Diagnostic,
                b"MiniOS sched: spawned pid=1 name=partner\n",
            ));
            for text in stdout {
                output.extend(control_frame(FrameKind::Stdout, text.as_bytes()));
            }
            for &pid in exits {
                output.extend(control_frame(
                    FrameKind::ProcExit,
                    &ProcExitPayload { pid, code: 7 }.encode(),
                ));
            }
            for text in errors {
                output.extend(control_frame(FrameKind::GuestError, text.as_bytes()));
            }
            output
        };
        let printed = ["b1\n", "b2\n", "b3\n"];
        let marker = "[MINIOS_TEST] smp-stack: overflow detected\r\n";
        let passing = run(&printed, &[OVERFLOW, marker], &[]);
        assert_eq!(
            verify_smp_stack_result(TEST_COMMAND, Some(0), &passing).map(|_| ()),
            Ok(())
        );
        // UTF-8へ直した出力からは、長さのbyteが置き換わってframeを読めない。
        let lossy = String::from_utf8_lossy(&passing).into_owned();
        assert!(collect_payload_frames(lossy.as_bytes()).is_none());

        for output in [
            // 溢れをもう一方のhartのstackと照合し、guard pageと診断できなかった。
            run(&printed, &[TRAP], &[]),
            run(&printed, &[TRAP, marker], &[]),
            run(&printed, &[OVERFLOW], &[]),
            run(&printed[..2], &[OVERFLOW, marker], &[]),
            run(&printed, &[OVERFLOW, marker], &[0]),
        ] {
            assert!(matches!(
                verify_smp_stack_result(TEST_COMMAND, Some(0), &output),
                Err(QemuError::PayloadFrames { .. })
            ));
        }
        assert!(matches!(
            verify_smp_stack_result(TEST_COMMAND, Some(1), &run(&printed, &[TRAP], &[])),
            Err(QemuError::Failed { .. })
        ));
    }

    // Catches a stack-budget run whose kernel let the over-budget stack pass,
    // reported a depth within the budget, overflowed into the guard page
    // instead, lost a hello frame, or still reached the payload's final
    // diagnostic after the report.
    #[test]
    fn stack_budget_verification_requires_an_over_budget_report_after_exit() {
        const REPORT: &str = "MiniOS payload: kernel stack pid=0 used 53520 of 65536 bytes, over the 49152-byte budget\r\n";
        const OVERFLOW: &str = "\r\nMiniOS kernel stack overflow: sepc=0x00000000802281ea stval=0x0000000080308ef8 sp=0x0000000080308ee0 stack_top=0x0000000080319000\r\n";
        let marker = "[MINIOS_TEST] stack-budget: over budget detected\r\n";
        let run = |head: &[&[u8]], errors: &[&str]| {
            let mut output = b"OpenSBI\n".to_vec();
            for frame in head {
                output.extend_from_slice(frame);
            }
            for text in errors {
                output.extend(control_frame(FrameKind::GuestError, text.as_bytes()));
            }
            output
        };
        let hello = &PAYLOAD_EXPECTED_FRAMES[..5];
        assert_eq!(
            verify_stack_budget_result(TEST_COMMAND, Some(0), &run(hello, &[REPORT, marker]))
                .map(|_| ()),
            Ok(())
        );

        let at_budget = REPORT.replace("53520", "49152");
        for output in [
            run(hello, &[REPORT]),
            run(hello, &[at_budget.as_str(), marker]),
            run(hello, &[OVERFLOW, marker]),
            run(&hello[..4], &[REPORT, marker]),
            run(&PAYLOAD_EXPECTED_FRAMES[..], &[REPORT, marker]),
        ] {
            assert!(matches!(
                verify_stack_budget_result(TEST_COMMAND, Some(0), &output),
                Err(QemuError::PayloadFrames { .. })
            ));
        }
        assert!(matches!(
            verify_stack_budget_result(TEST_COMMAND, Some(1), &run(hello, &[REPORT])),
            Err(QemuError::Failed { .. })
        ));
    }

    // Catches a sched-io run where the reader never blocked (r2 before b3
    // would mean input arrived instantly, which the marker-triggered write
    // makes impossible), a missing ProcExit, or a missing processes=3 report.
    #[test]
    fn sched_io_verification_requires_blocked_window_and_all_exits() {
        let proc_exit = |pid: u32, code: u32| {
            control_frame(FrameKind::ProcExit, &ProcExitPayload { pid, code }.encode())
        };

        // readerがblock中にquickとspinが進み、stdin到着後にr2が出る列。
        let mut blocked = b"OpenSBI\n".to_vec();
        blocked.extend_from_slice(PAYLOAD_READY_FRAME);
        blocked.extend(control_frame(FrameKind::Stdout, b"r1\n"));
        blocked.extend(control_frame(FrameKind::Stdout, b"b1\nb2\nb3\n"));
        blocked.extend(proc_exit(2, 7));
        blocked.extend(control_frame(FrameKind::Stdout, b"a1\n"));
        blocked.extend(control_frame(FrameKind::Stdout, b"r2\n"));
        blocked.extend(proc_exit(0, 5));
        blocked.extend(control_frame(FrameKind::Stdout, b"a2\na3\n"));
        blocked.extend(proc_exit(1, 0));
        blocked.extend(control_frame(
            FrameKind::Diagnostic,
            b"\r\nMiniOS payload: ok processes=3 switches=5\n",
        ));
        assert_eq!(
            verify_sched_io_result(TEST_COMMAND, Some(0), &blocked).map(|_| ()),
            Ok(())
        );

        // r2がb3より前にある＝readerがblockせず走り切った列は弾く。
        let mut not_blocked = b"OpenSBI\n".to_vec();
        not_blocked.extend_from_slice(PAYLOAD_READY_FRAME);
        not_blocked.extend(control_frame(FrameKind::Stdout, b"r1\nr2\n"));
        not_blocked.extend(control_frame(FrameKind::Stdout, b"b1\nb2\nb3\n"));
        not_blocked.extend(proc_exit(2, 7));
        not_blocked.extend(control_frame(FrameKind::Stdout, b"a1\na2\na3\n"));
        not_blocked.extend(proc_exit(1, 0));
        not_blocked.extend(proc_exit(0, 5));
        not_blocked.extend(control_frame(
            FrameKind::Diagnostic,
            b"\r\nMiniOS payload: ok processes=3 switches=3\n",
        ));
        assert!(matches!(
            verify_sched_io_result(TEST_COMMAND, Some(0), &not_blocked),
            Err(QemuError::PayloadFrames { .. })
        ));

        // ProcExitが欠けた列は弾く。
        let missing_exit = replaced(&blocked, &proc_exit(1, 0), b"");
        assert!(matches!(
            verify_sched_io_result(TEST_COMMAND, Some(0), &missing_exit),
            Err(QemuError::PayloadFrames { .. })
        ));
    }

    fn complete_payload_output() -> Vec<u8> {
        let mut output = b"OpenSBI\n[ok] traps\n".to_vec();
        for frame in PAYLOAD_EXPECTED_FRAMES {
            output.extend_from_slice(frame);
        }
        output
    }

    /// `haystack`にある`from`を全て`to`へ置き換えたbyte列。
    fn replaced(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(haystack.len());
        let mut rest = haystack;
        while let Some(position) = rest.windows(from.len()).position(|window| window == from) {
            output.extend_from_slice(&rest[..position]);
            output.extend_from_slice(to);
            rest = &rest[position + from.len()..];
        }
        output.extend_from_slice(rest);
        output
    }

    fn shell_quote_path(path: &Path) -> String {
        path.display().to_string().replace('\'', "'\\''")
    }
}
