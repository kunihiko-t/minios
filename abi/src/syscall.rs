#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyscallNumber {
    Write = 1,
    Exit = 2,
    Read = 3,
    ReadFile = 4,
    Open = 5,
    Close = 6,
    Create = 7,
    Unlink = 8,
    Lseek = 9,
    Pread = 10,
    Pwrite = 11,
    Rename = 12,
    Mkdir = 13,
    Rmdir = 14,
    /// 呼び出しprocessのpidを返す。
    Getpid = 15,
    /// `a0`/`a1`が指すFAT32 pathのELF fileを新processとして起動し、
    /// childのpidを返す。childは親と独立してscheduleされる。
    /// childは呼び出し側のfd tableを引き継ぎ、file fdはoffsetを共有する。
    /// `a2`は`a3`個の`SPAWN_ARG_LEN` byte entryを指し、childのargvになる。
    /// `a3`=0なら`a2`は読まず、childのargvはpathのbasename 1個だけである。
    Spawn = 16,
    /// `a0`のpidを持つprocessの終了を待ち、その終了codeを返す。
    /// 対象がまだliveなら呼び出しprocessをblockし、対象の終了で
    /// 再実行される。
    Waitpid = 17,
    /// `a0`/`a1`が指すFAT32 pathのmetadataを`a2`のuser bufferへ
    /// 8 byteの`Stat`として書き込む。fileとdirectory両方を受理する。
    Stat = 18,
    /// `a0`のfile descriptorが指すfileのmetadataを`a1`のuser bufferへ
    /// 8 byteの`Stat`として書き込む。
    Fstat = 19,
    /// `a0`/`a1`が指すdirectoryの`a2`番目のentryを`a3`のuser bufferへ
    /// `DirEnt`として書き込む。`a1`=0は作業directory（既定はroot）を指し、
    /// indexが末尾を越えれば0を返す。
    Readdir = 20,
    /// `a0`/`a1`が指すFAT32 pathのELFで呼び出しprocessのimageを
    /// 置き換える。pidとfd tableは引き継ぎ、成功時は新imageの
    /// entryから始まるため戻らない。失敗時のみ負のerrnoを返す。
    Exec = 21,
    /// `a0`が指すwritableな8 byte領域へ`[read_fd: u32, write_fd: u32]`
    /// をLEで書き込み、8を返す。両端は`spawn`したchildへ継承され、
    /// kernel所有のbounded bufferを介してbyteをやり取りする。
    Pipe = 22,
    /// `a0`の符号付きincrementだけ呼び出しprocessのheap breakを動かし、
    /// 旧breakを返す。0は現在のbreakを返す。負のincrementはbreakを戻し、
    /// 丸ごと空いたpageをunmapしてframeを返す。heap先頭より下へ戻す要求は
    /// `EINVAL`、上限超過やframe不足は`ENOMEM`で、どちらもbreakを動かさない。
    Sbrk = 23,
    /// boot以降の経過時間をmillisecondで返す。分解能はtimer tickの10 ms。
    Clock = 24,
    /// `a0`のmillisecond以上が経過するまで呼び出しprocessをblockし、
    /// 0を返す。待つ間は他processが走る。0はyieldと同じ扱いである。
    Sleep = 25,
    /// 現在のtime sliceを手放してschedulerへ戻り、0を返す。他に
    /// runnable processがなければすぐに自分へ戻る。
    Yield = 26,
    /// `a1`のfdを閉じてから`a0`のfdと同じentryを指させ、`a1`を返す。
    /// file fdの複製は同じopen file descriptionを指し、offsetを共有する。
    /// `a0`が未割当、またはどちらかがfd tableの範囲外なら`EBADF`。
    /// `a0 == a1`は何も変えずに`a1`を返す。fd 0/1/2も対象になる。
    Dup2 = 27,
    /// `a0`のpidを持つlive processの終了を要求し、0を返す。対象は
    /// scheduleされずに回収され、終了codeは`EXIT_CODE_KILLED`（75、
    /// `'K'`）として`waitpid`から回収できる。対象不在は`ECHILD`、
    /// 自分自身（`exit`を使うこと）は`EINVAL`。
    Kill = 28,
    /// UDP socketを開く。引数なし。戻り値はsocket index（0から採番）で、
    /// file fdとは別の名前空間である。socket table満杯は`EMFILE`、
    /// network device未接続は`ENODEV`。
    Socket = 29,
    /// `a0`のsocket indexから`a1`が指す`a2` byteのpayloadを、`a3`が指す
    /// `SOCKADDR_LEN` byteの`SockAddr`宛にUDP datagramとして送る。
    /// 戻り値は送ったbyte数。socket未割当は`EBADF`、1 ethernet frameに
    /// 収まらないdatagramは`EINVAL`、network device未接続は`ENODEV`。
    SendTo = 30,
    /// `a0`のsocket indexの受信queueから1 datagramを`a1`へ最大`a2` byte
    /// 取り、`a3`が指す`SOCKADDR_LEN` byteへ送信元`SockAddr`を書き戻す。
    /// 戻り値は受信byte数。queueが空ならcallerを`BlockedOnIo`へ回し、
    /// datagram到着で同じecallがやり直される。
    RecvFrom = 31,
    /// `a0`のfdのfd flagを読み書きする。`a1`=`F_GETFD`は現在のflag
    /// （`FD_CLOEXEC`か0）を返し、`a1`=`F_SETFD`は`a2`のflagを設定して
    /// 0を返す。`FD_CLOEXEC`の立ったfdは`spawn`したchildへ継承されず、
    /// `exec`の成功時に閉じられる。fdが未割当か範囲外なら`EBADF`、
    /// 未知のcommandや`FD_CLOEXEC`以外のflag bitは`EINVAL`。
    Fcntl = 32,
    /// `a0`/`a1`が指すpathのdirectoryを呼び出しprocessの作業directoryに
    /// して0を返す。相対pathは今の作業directory基準で、`/`始まりはroot
    /// からの絶対pathである。不在は`ENOENT`、fileは`ENOTDIR`。
    Chdir = 33,
    /// 作業directoryを`/`始まりの絶対pathとして`a0`の`a1` byteへ書き、
    /// 書いたbyte数を返す（NUL終端しない）。bufferが短ければ`EINVAL`。
    Getcwd = 34,
    /// Unix epoch（1970-01-01 00:00:00 UTC）からの経過時間をmillisecondで
    /// 返す。kernelは起動時にRTCを1回だけ読み、以後は`time` CSRで進める。
    /// RTCを持たないmachineでは`ENODEV`。
    Realtime = 35,
    /// process tableの`a0`番目（pidの小さい順）のprocessを`a1`のuser bufferへ
    /// `PROCINFO_LEN` byteの`ProcInfo`として書き込み、`PROCINFO_LEN`を返す。
    /// indexが末尾を越えれば0。書けないbufferは`EFAULT`。
    Procinfo = 36,
}

pub const STDIN: usize = 0;
pub const STDOUT: usize = 1;
pub const STDERR: usize = 2;
pub const MAX_WRITE_LEN: usize = 4096;
pub const MAX_READ_LEN: usize = 4096;
pub const MAX_PATH_LEN: usize = 256;
pub const FIRST_FILE_FD: usize = 3;
/// 同時に生存できるprocess数の上限。manifestが宣言できるimage数
/// （`manifest::IMAGE_MAX_COUNT`）とは別で、残りの枠を`spawn`が使う。
/// 満杯のtableへの`spawn`は`ENOMEM`。
pub const MAX_PROCESSES: usize = 8;
/// 同時にliveなpipeの本数の上限。枯渇時の`pipe`は`ENOMEM`。
pub const MAX_PIPES: usize = 8;
pub const MAX_OPEN_FILES: usize = 16;
/// processごとのfd tableの長さ。fd 0〜2のconsole entryと、
/// `FIRST_FILE_FD`から始まる`MAX_OPEN_FILES`個のslotを合わせた数。
/// `dup2`の`newfd`はこの値未満でなければならない。
pub const FD_TABLE_LEN: usize = FIRST_FILE_FD + MAX_OPEN_FILES;

/// `spawn`の`a2`が指すargv entry 1個のbyte長。`[pointer: u64, length: u64]`
/// のLE列で、文字列はuser memory上でNUL終端しない。
pub const SPAWN_ARG_LEN: usize = 16;
/// `spawn`の`a3` (argc) の上限。manifest経路のchildと同じく、program name
/// 1個と`ARG_MAX_COUNT`個の引数までを受理する。各文字列の上限は`ARG_MAX_LEN`。
pub const SPAWN_MAX_ARGC: usize = crate::manifest::ARG_MAX_COUNT + 1;

/// `lseek`の`a2`が取る基準位置。file先頭からの絶対offset。
pub const SEEK_SET: usize = 0;
/// 現在のfd offsetからの相対offset。
pub const SEEK_CUR: usize = 1;
/// file末尾からの相対offset。
pub const SEEK_END: usize = 2;

/// `Stat::kind`の値。通常のfile。
pub const STAT_KIND_FILE: u32 = 0;
/// `Stat::kind`の値。directory。
pub const STAT_KIND_DIR: u32 = 1;
/// `Stat::kind`の値。`pipe`が生成したfdの端。`size`は常に0。
pub const STAT_KIND_PIPE: u32 = 2;
/// `Stat::kind`の値。consoleのstdin/stdout/stderrを指すfd。`size`は常に0。
pub const STAT_KIND_CONSOLE: u32 = 3;
/// `stat`/`fstat`が`out` pointerへ書き込む`Stat`のbyte長。
pub const STAT_LEN: usize = 16;

/// `stat`/`fstat`がuser bufferへ書き込むmetadata。`size`はfileの
/// byte数（directoryはFAT32の規約で0）、`kind`は`STAT_KIND_*`。
/// `mtime`は最終更新日時のUnix時刻（秒）で、日時を持たないentry、
/// root directory、pipe端とconsoleは0である。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub size: u32,
    pub kind: u32,
    pub mtime: u64,
}

impl Stat {
    /// `size`、`kind`、`mtime`の順にLEの16 byteへserializeする。guestは
    /// 同じlayoutで読み戻す。
    pub fn to_le_bytes(self) -> [u8; STAT_LEN] {
        let mut out = [0u8; STAT_LEN];
        out[0..4].copy_from_slice(&self.size.to_le_bytes());
        out[4..8].copy_from_slice(&self.kind.to_le_bytes());
        out[8..16].copy_from_slice(&self.mtime.to_le_bytes());
        out
    }

    /// `to_le_bytes`が書いた形式から読み戻す。guest側のdecodeに使う。
    pub fn from_le_bytes(bytes: [u8; STAT_LEN]) -> Self {
        Self {
            size: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            kind: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            mtime: u64::from_le_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                bytes[15],
            ]),
        }
    }
}

/// `DirEnt::name`の容量。FAT32のLFN上限255 charと同じ。
pub const DIRENT_NAME_LEN: usize = 255;
/// `DirEnt`のうち名前より前のfield（`name_len`、`kind`、`size`、`mtime`）の
/// byte長。
pub const DIRENT_HEADER_LEN: usize = 4 + 4 + 4 + 8;
/// `readdir`が`out` pointerへ書き込む`DirEnt`のbyte長。
pub const DIRENT_LEN: usize = DIRENT_HEADER_LEN + DIRENT_NAME_LEN;

/// `sendto`/`recvfrom`の`SockAddr`のbyte長。`{ip: u32, port: u16, pad: u16}`
/// のLE列（8 byte）。`ip`はIPv4 addressをdotted-quad順の整数として持つ
/// （`10.0.2.15`なら`0x0A00020F`）。
pub const SOCKADDR_LEN: usize = 8;

/// `fcntl`の`a1`。fd flagを読む。
pub const F_GETFD: usize = 1;
/// `fcntl`の`a1`。fd flagを`a2`で置き換える。
pub const F_SETFD: usize = 2;
/// fd flag。`spawn`で継承せず、`exec`で閉じる。
pub const FD_CLOEXEC: usize = 1;

/// `pipe`が`a0`のuser bufferへ書き込むfd pairのbyte長。
/// `[read_fd: u32, write_fd: u32]`のLE列。
pub const PIPE_OUT_LEN: usize = 8;

/// `ProcInfo::state`の値。dispatchを待っているか、いま走っている。
pub const PROC_STATE_RUNNABLE: u32 = 0;
/// `sleep`の経過を待っている。
pub const PROC_STATE_SLEEPING: u32 = 1;
/// `waitpid`で他のprocessの終了を待っている。
pub const PROC_STATE_WAITING: u32 = 2;
/// stdinへの入力を待っている。
pub const PROC_STATE_STDIN: u32 = 3;
/// pipeの読み書きができるようになるのを待っている。
pub const PROC_STATE_PIPE: u32 = 4;
/// block deviceの完了を待っている。
pub const PROC_STATE_IO: u32 = 5;
/// `kill`で終了を要求され、run loopの回収を待っている。
pub const PROC_STATE_KILLED: u32 = 6;
/// `ProcInfo::name`の容量。長いprocess名はUTF-8の文字境界で切り詰める。
pub const PROC_NAME_LEN: usize = 32;
/// `procinfo`が`a1`のuser bufferへ書き込む`ProcInfo`のbyte長。
pub const PROCINFO_LEN: usize = 4 + 4 + 4 + PROC_NAME_LEN;

/// `procinfo`がuser bufferへ書き込むprocess 1個の記述。`state`は
/// `PROC_STATE_*`、`name_len`は`name`内の有効byte数である。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: u32,
    pub state: u32,
    pub name_len: u32,
    pub name: [u8; PROC_NAME_LEN],
}

impl ProcInfo {
    /// `pid`、`state`、`name_len`、`name`の順にLEの`PROCINFO_LEN` byteへ
    /// serializeする。
    pub fn to_le_bytes(&self) -> [u8; PROCINFO_LEN] {
        let mut out = [0u8; PROCINFO_LEN];
        out[0..4].copy_from_slice(&self.pid.to_le_bytes());
        out[4..8].copy_from_slice(&self.state.to_le_bytes());
        out[8..12].copy_from_slice(&self.name_len.to_le_bytes());
        out[12..].copy_from_slice(&self.name);
        out
    }

    /// `to_le_bytes`が書いた形式から読み戻す。guest側のdecodeに使う。
    pub fn from_le_bytes(bytes: [u8; PROCINFO_LEN]) -> Self {
        let word = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        let mut name = [0u8; PROC_NAME_LEN];
        name.copy_from_slice(&bytes[12..]);
        Self {
            pid: word(0),
            state: word(4),
            name_len: word(8),
            name,
        }
    }
}

/// `readdir`がuser bufferへ書き込むdirectory entry。`name_len`は
/// `name`内の有効byte数で、`kind`は`STAT_KIND_*`を再利用する。`size`と
/// `mtime`は同じentryへの`stat`と同じ値で、`ls -l`がentryごとに`stat`を
/// 呼ばずに済む。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEnt {
    pub name_len: u32,
    pub kind: u32,
    pub size: u32,
    pub mtime: u64,
    pub name: [u8; DIRENT_NAME_LEN],
}

impl DirEnt {
    /// `name_len`、`kind`、`size`、`mtime`、`name`の順にLEの`DIRENT_LEN`
    /// byteへserializeする。`name`の未使用部は0。
    pub fn to_le_bytes(&self) -> [u8; DIRENT_LEN] {
        let mut out = [0u8; DIRENT_LEN];
        out[0..4].copy_from_slice(&self.name_len.to_le_bytes());
        out[4..8].copy_from_slice(&self.kind.to_le_bytes());
        out[8..12].copy_from_slice(&self.size.to_le_bytes());
        out[12..20].copy_from_slice(&self.mtime.to_le_bytes());
        out[DIRENT_HEADER_LEN..].copy_from_slice(&self.name);
        out
    }

    /// `to_le_bytes`が書いた形式から読み戻す。guest側のdecodeに使う。
    pub fn from_le_bytes(bytes: [u8; DIRENT_LEN]) -> Self {
        let field = |range: core::ops::Range<usize>| {
            let mut value = [0u8; 8];
            value[..range.len()].copy_from_slice(&bytes[range]);
            u64::from_le_bytes(value)
        };
        let mut name = [0u8; DIRENT_NAME_LEN];
        name.copy_from_slice(&bytes[DIRENT_HEADER_LEN..]);
        Self {
            name_len: field(0..4) as u32,
            kind: field(4..8) as u32,
            size: field(8..12) as u32,
            mtime: field(12..20),
            name,
        }
    }
}

pub const ENOENT: isize = -2;
pub const EIO: isize = -5;
pub const EBADF: isize = -9;
pub const ECHILD: isize = -10;
/// kernel内部のsignalとして使う。control層がcallerをblockedへmark
/// した上で`Err(EAGAIN)`を返すとdispatchがecallへ巻き戻して再実行する。
/// guestへ表面化しない。
pub const EAGAIN: isize = -11;
pub const ENOMEM: isize = -12;
pub const EFAULT: isize = -14;
pub const EEXIST: isize = -17;
pub const ENODEV: isize = -19;
pub const ENOTDIR: isize = -20;
pub const EISDIR: isize = -21;
pub const EINVAL: isize = -22;
pub const EMFILE: isize = -24;
pub const ENOSPC: isize = -28;
/// `lseek`/`pread`/`pwrite`の対象fdがpipe端だった。
pub const ESPIPE: isize = -29;
/// read端がすべて閉じたpipeへ`write`した。
pub const EPIPE: isize = -32;
pub const ENOSYS: isize = -38;
pub const ENOTEMPTY: isize = -39;

/// `kill`で終了させたprocessが`waitpid`と`PROC_EXIT` frameへ記録する
/// 終了code。fatal trapの`USER_FAULT_EXIT_CODE` (70、`'F'`) と同じく
/// 原因を一字で表す約束。guestが同じ値で`exit`すれば同じ記録になる
/// （区別は慣例のみ）点は70と同じである。
pub const EXIT_CODE_KILLED: u32 = 75;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syscall_numbers_and_descriptors_are_stable() {
        assert_eq!(SyscallNumber::Write as usize, 1);
        assert_eq!(SyscallNumber::Exit as usize, 2);
        assert_eq!(SyscallNumber::Read as usize, 3);
        assert_eq!(SyscallNumber::ReadFile as usize, 4);
        assert_eq!(SyscallNumber::Open as usize, 5);
        assert_eq!(SyscallNumber::Close as usize, 6);
        assert_eq!(SyscallNumber::Create as usize, 7);
        assert_eq!(SyscallNumber::Unlink as usize, 8);
        assert_eq!(SyscallNumber::Lseek as usize, 9);
        assert_eq!(SyscallNumber::Pread as usize, 10);
        assert_eq!(SyscallNumber::Pwrite as usize, 11);
        assert_eq!(SyscallNumber::Rename as usize, 12);
        assert_eq!(SyscallNumber::Mkdir as usize, 13);
        assert_eq!(SyscallNumber::Rmdir as usize, 14);
        assert_eq!(SyscallNumber::Getpid as usize, 15);
        assert_eq!(SyscallNumber::Spawn as usize, 16);
        assert_eq!(SyscallNumber::Waitpid as usize, 17);
        assert_eq!(SyscallNumber::Stat as usize, 18);
        assert_eq!(SyscallNumber::Fstat as usize, 19);
        assert_eq!(SyscallNumber::Readdir as usize, 20);
        assert_eq!(SyscallNumber::Exec as usize, 21);
        assert_eq!(SyscallNumber::Pipe as usize, 22);
        assert_eq!(SyscallNumber::Sbrk as usize, 23);
        assert_eq!(SyscallNumber::Clock as usize, 24);
        assert_eq!(SyscallNumber::Sleep as usize, 25);
        assert_eq!(SyscallNumber::Yield as usize, 26);
        assert_eq!(SyscallNumber::Dup2 as usize, 27);
        assert_eq!(SyscallNumber::Kill as usize, 28);
        assert_eq!(SyscallNumber::Socket as usize, 29);
        assert_eq!(SyscallNumber::SendTo as usize, 30);
        assert_eq!(SyscallNumber::RecvFrom as usize, 31);
        assert_eq!(SyscallNumber::Fcntl as usize, 32);
        assert_eq!(SyscallNumber::Chdir as usize, 33);
        assert_eq!(SyscallNumber::Getcwd as usize, 34);
        assert_eq!(SyscallNumber::Realtime as usize, 35);
        assert_eq!(SyscallNumber::Procinfo as usize, 36);
        assert_eq!((F_GETFD, F_SETFD, FD_CLOEXEC), (1, 2, 1));
        assert_eq!(SEEK_SET, 0);
        assert_eq!(SEEK_CUR, 1);
        assert_eq!(SEEK_END, 2);
        assert_eq!(STDIN, 0);
        assert_eq!(STDOUT, 1);
        assert_eq!(STDERR, 2);
        assert_eq!(MAX_WRITE_LEN, 4096);
        assert_eq!(MAX_READ_LEN, 4096);
        assert_eq!(MAX_PATH_LEN, 256);
        assert_eq!(FIRST_FILE_FD, 3);
        assert_eq!(MAX_OPEN_FILES, 16);
        assert_eq!(FD_TABLE_LEN, 19);
        assert_eq!(SPAWN_ARG_LEN, 16);
        assert_eq!(SPAWN_MAX_ARGC, 17);
        assert_eq!(ENOENT, -2);
        assert_eq!(EIO, -5);
        assert_eq!(EBADF, -9);
        assert_eq!(ECHILD, -10);
        assert_eq!(EAGAIN, -11);
        assert_eq!(ENOMEM, -12);
        assert_eq!(EFAULT, -14);
        assert_eq!(EEXIST, -17);
        assert_eq!(ENODEV, -19);
        assert_eq!(ENOTDIR, -20);
        assert_eq!(EISDIR, -21);
        assert_eq!(EINVAL, -22);
        assert_eq!(EMFILE, -24);
        assert_eq!(ENOSPC, -28);
        assert_eq!(ESPIPE, -29);
        assert_eq!(EPIPE, -32);
        assert_eq!(ENOSYS, -38);
        assert_eq!(ENOTEMPTY, -39);
        assert_eq!(STAT_KIND_FILE, 0);
        assert_eq!(STAT_KIND_DIR, 1);
        assert_eq!(STAT_KIND_PIPE, 2);
        assert_eq!(STAT_KIND_CONSOLE, 3);
        assert_eq!(STAT_LEN, 16);
        assert_eq!(PIPE_OUT_LEN, 8);
    }

    // Catches the Stat wire layout drifting: size must occupy the first
    // four LE bytes, kind the next four and mtime the last eight, matching
    // what the guest reads.
    #[test]
    fn stat_serializes_size_kind_and_mtime_as_le_bytes() {
        let stat = Stat {
            size: 0x0102_0304,
            kind: STAT_KIND_DIR,
            mtime: 0x0a0b_0c0d_0e0f_1011,
        };
        assert_eq!(
            stat.to_le_bytes(),
            [
                0x04, 0x03, 0x02, 0x01, 0x01, 0x00, 0x00, 0x00, 0x11, 0x10, 0x0f, 0x0e, 0x0d, 0x0c,
                0x0b, 0x0a
            ]
        );
        assert_eq!(Stat::from_le_bytes(stat.to_le_bytes()), stat);
    }

    // Catches the ProcInfo wire layout drifting: pid, state and name_len
    // as LE words, then the zero-padded name — matching what `ps` decodes.
    #[test]
    fn procinfo_serializes_pid_state_and_a_zero_padded_name() {
        let mut name = [0u8; PROC_NAME_LEN];
        name[..5].copy_from_slice(b"sleep");
        let info = ProcInfo {
            pid: 0x0102,
            state: PROC_STATE_SLEEPING,
            name_len: 5,
            name,
        };
        let bytes = info.to_le_bytes();
        assert_eq!(&bytes[..12], &[2, 1, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0]);
        assert_eq!(&bytes[12..17], b"sleep");
        assert!(bytes[17..].iter().all(|byte| *byte == 0));
        assert_eq!(ProcInfo::from_le_bytes(bytes), info);
        assert_eq!(PROCINFO_LEN, 44);
    }

    // Catches the DirEnt wire layout drifting: name_len first, then kind,
    // size and mtime, then the zero-padded name — matching what the guest
    // decodes.
    #[test]
    fn dirent_serializes_its_header_and_a_zero_padded_name() {
        let mut name = [0u8; DIRENT_NAME_LEN];
        name[..9].copy_from_slice(b"HELLO.TXT");
        let dirent = DirEnt {
            name_len: 9,
            kind: STAT_KIND_FILE,
            size: 18,
            mtime: 315_532_800,
            name,
        };
        let bytes = dirent.to_le_bytes();
        assert_eq!(&bytes[..12], &[9, 0, 0, 0, 0, 0, 0, 0, 18, 0, 0, 0]);
        assert_eq!(&bytes[12..20], &315_532_800u64.to_le_bytes());
        assert_eq!(&bytes[20..29], b"HELLO.TXT");
        assert!(bytes[29..].iter().all(|byte| *byte == 0));
        assert_eq!(DirEnt::from_le_bytes(bytes), dirent);
        assert_eq!((DIRENT_HEADER_LEN, DIRENT_LEN), (20, 275));
    }
}
