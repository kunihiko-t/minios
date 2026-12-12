//! Rust guest (`minios-guest`) のビルドと、kernel ELF loader契約のhost検査。

use std::{fmt, path::PathBuf, process::Command};

/// guest package名。ビルド成果物のbin名も同じである。
pub const GUEST_PACKAGE: &str = "minios-guest";
/// stdin転送sampleのbin名。
pub const GUEST_STDIN_CAT: &str = "minios-guest-stdin-cat";
/// read_file sampleのbin名。
pub const GUEST_FILE_READ: &str = "minios-guest-file-read";
/// open/read/close sampleのbin名。
pub const GUEST_FILE_FD: &str = "minios-guest-file-fd";
/// create/write sampleのbin名。
pub const GUEST_FILE_WRITE: &str = "minios-guest-file-write";

/// `unlink` syscallを検証するguest bin名。
pub const GUEST_FILE_UNLINK: &str = "minios-guest-file-unlink";
/// `lseek`/`pread`/`pwrite` syscallを検証するguest bin名。
pub const GUEST_FILE_SEEK: &str = "minios-guest-file-seek";
pub const GUEST_FILE_RENAME: &str = "minios-guest-file-rename";
pub const GUEST_FILE_MKDIR: &str = "minios-guest-file-mkdir";
pub const GUEST_FILE_SPAWN: &str = "minios-guest-file-spawn";
/// `waitpid` syscallのblock/reap/errno経路を検証するguest bin名。
pub const GUEST_FILE_WAITPID: &str = "minios-guest-file-waitpid";

/// `stat`/`fstat`のmetadataとerrno経路を検証するguest bin名。
pub const GUEST_FILE_STAT: &str = "minios-guest-file-stat";

/// `readdir`のindex列挙とerrno経路を検証するguest bin名。
pub const GUEST_FILE_READDIR: &str = "minios-guest-file-readdir";

/// `exec`のimage差し替えとerrno経路を検証するguest bin名。
pub const GUEST_FILE_EXEC: &str = "minios-guest-file-exec";
pub const GUEST_FILE_FDINHERIT: &str = "minios-guest-file-fdinherit";
/// `pipe`のfd継承・block・EOF/EPIPE・slot再利用を検証するguest bin名。
pub const GUEST_FILE_PIPE: &str = "minios-guest-file-pipe";
/// pipe待ちだけが残るdeadlockを再現するguest bin名。
pub const GUEST_DEADLOCK: &str = "minios-guest-deadlock";
/// `sbrk`とheap割り当て（`Vec`/`String`）を検証するguest bin名。
pub const GUEST_USER_HEAP: &str = "minios-guest-user-heap";
/// `clock`/`sleep`/`yield`を検証するguest bin名。
pub const GUEST_USER_SLEEP: &str = "minios-guest-user-sleep";
/// `dup2`でchildのstdoutをpipeへ向ける検証のguest bin名。
pub const GUEST_USER_DUP: &str = "minios-guest-user-dup";
/// `spawn`のargv受け渡しとerrno経路を検証するguest bin名。
pub const GUEST_SPAWN_ARGS: &str = "minios-guest-spawn-args";
/// user shellと、shellが`BIN/`から起動するtoolのbin名。
pub const GUEST_SH: &str = "minios-guest-sh";
pub const GUEST_CAT: &str = "minios-guest-cat";
pub const GUEST_WC: &str = "minios-guest-wc";
pub const GUEST_ECHO: &str = "minios-guest-echo";
pub const GUEST_LS: &str = "minios-guest-ls";
pub const GUEST_MKDIR: &str = "minios-guest-mkdir";
pub const GUEST_RMDIR: &str = "minios-guest-rmdir";
pub const GUEST_RM: &str = "minios-guest-rm";
pub const GUEST_MV: &str = "minios-guest-mv";
pub const GUEST_CP: &str = "minios-guest-cp";
pub const GUEST_DATE: &str = "minios-guest-date";
pub const GUEST_SLEEP: &str = "minios-guest-sleep";
pub const GUEST_PS: &str = "minios-guest-ps";
pub const GUEST_HEAD: &str = "minios-guest-head";
pub const GUEST_TAIL: &str = "minios-guest-tail";
pub const GUEST_SORT: &str = "minios-guest-sort";
pub const GUEST_UNIQ: &str = "minios-guest-uniq";
pub const GUEST_GREP: &str = "minios-guest-grep";
/// user shellの`BIN/`へ置くtool。`(disk上のpath, guest bin名)`。shell自身も
/// `BIN/SH.ELF`として置き、`sh FILE`でscriptを実行できるようにする。
pub const SHELL_TOOLS: [(&str, &str); 18] = [
    ("BIN/CAT.ELF", GUEST_CAT),
    ("BIN/WC.ELF", GUEST_WC),
    ("BIN/ECHO.ELF", GUEST_ECHO),
    ("BIN/LS.ELF", GUEST_LS),
    ("BIN/MKDIR.ELF", GUEST_MKDIR),
    ("BIN/RMDIR.ELF", GUEST_RMDIR),
    ("BIN/RM.ELF", GUEST_RM),
    ("BIN/MV.ELF", GUEST_MV),
    ("BIN/CP.ELF", GUEST_CP),
    ("BIN/DATE.ELF", GUEST_DATE),
    ("BIN/SLEEP.ELF", GUEST_SLEEP),
    ("BIN/PS.ELF", GUEST_PS),
    ("BIN/HEAD.ELF", GUEST_HEAD),
    ("BIN/TAIL.ELF", GUEST_TAIL),
    ("BIN/SORT.ELF", GUEST_SORT),
    ("BIN/UNIQ.ELF", GUEST_UNIQ),
    ("BIN/GREP.ELF", GUEST_GREP),
    ("BIN/SH.ELF", GUEST_SH),
];
/// scheduler検証のCPU-bound側bin名。
pub const GUEST_SCHED_A: &str = "minios-guest-sched-a";
/// scheduler検証の短命側bin名。
pub const GUEST_SCHED_B: &str = "minios-guest-sched-b";
/// scheduler検証のstdin待ち側bin名。
pub const GUEST_SCHED_R: &str = "minios-guest-sched-r";
/// multi-hart scheduler検証で、二つ並べて同時に実行させるCPU-bound bin名。
pub const GUEST_SMP_SPIN: &str = "minios-guest-smp-spin";
/// multi-hartのIPI起床検証で、stdin待ちのvictimをkillするbin名。
pub const GUEST_SMP_WAKE: &str = "minios-guest-smp-wake";
/// multi-hartのkernel stack溢れ診断の検証で、`yield`を繰り返すpartnerのbin名。
pub const GUEST_SMP_YIELD: &str = "minios-guest-smp-yield";
/// multi-hartのkill検証で、別のhartが計算中のvictimをkillするbin名。
pub const GUEST_SMP_KILL: &str = "minios-guest-smp-kill";
/// multi-hartのkill検証で、引数の時間だけ眠ってからsyscallなしで計算を続けるvictimのbin名。
pub const GUEST_SMP_VICTIM: &str = "minios-guest-smp-victim";

/// guestのUDP echo検査binary。`sendto`/`recvfrom`を実device経由で試す。
pub const GUEST_NET_UDP: &str = "minios-guest-net-udp";
/// socket tableを満杯にして終了する検査binary。所有socketの自動回収を
/// 後続processの`socket`成功で確認する。
pub const GUEST_NET_HOG: &str = "minios-guest-net-hog";
/// guest build target。
pub const GUEST_TARGET: &str = "riscv64gc-unknown-none-elf";
/// linker scriptが_startへ置くentry address (=USER_START)。
pub const GUEST_ENTRY: u64 = 0x0010_0000;

/// guestのビルドと検査に失敗した理由。
#[derive(Debug)]
pub enum GuestError {
    /// cargoがguest binaryをbuildできなかった。
    Build { status: Option<i32>, log: String },
    /// 成果物の読み取りが失敗した。
    Io(String),
}

impl fmt::Display for GuestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Build { status, log } => write!(
                formatter,
                "guest build failed with status {}:\
                 {log}",
                status
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "unknown".to_owned())
            ),
            Self::Io(message) => write!(formatter, "guest io failed: {message}"),
        }
    }
}

impl std::error::Error for GuestError {}

/// guest binaryをrelease profileでbuildし、そのpathを返す。
pub fn build_guest() -> Result<PathBuf, GuestError> {
    build_guest_bin(GUEST_PACKAGE)
}

/// 指定binだけをrelease profileでbuildし、そのpathを返す。
pub fn build_guest_bin(name: &str) -> Result<PathBuf, GuestError> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let output = Command::new(cargo)
        .current_dir(crate::workspace_root())
        .args([
            "build",
            "-p",
            GUEST_PACKAGE,
            "--bin",
            name,
            "--target",
            GUEST_TARGET,
            "--release",
            "--locked",
        ])
        .output()
        .map_err(|error| GuestError::Io(error.to_string()))?;
    if !output.status.success() {
        return Err(GuestError::Build {
            status: output.status.code(),
            log: format!(
                "\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        });
    }
    Ok(crate::workspace_root()
        .join("target")
        .join(GUEST_TARGET)
        .join("release")
        .join(name))
}

/// テスト間で共有する、ビルド済みguest ELFのbytes。
///
/// 並行testがそれぞれcargoを起動して同じ成果物を競合させないよう、
/// 一度だけbuildして読み込んだ中身をprocess全体で共有する。
/// bundle検査も同じ実体を使い、guestの再buildを避ける。
#[cfg(test)]
pub(crate) fn guest_bytes() -> &'static [u8] {
    use std::sync::OnceLock;
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let path = build_guest().expect("guest binary must build");
        std::fs::read(&path).expect("built guest ELF must be readable")
    })
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::{GUEST_ENTRY, GuestError, guest_bytes};
    use minios_kernel::elf::{ElfImage, LoadPlan, USER_GUARD_BOTTOM, USER_START};

    // kernel本体のparserとload planでguestを検査する。
    // 独自parserを挟まないため、PT_INTERPやheader欄など、kernelが拒否する
    // 条件すべてがこの検査と実行時の判定で一致する。
    #[test]
    fn guest_elf_passes_the_kernel_loader_contract() {
        let bytes = guest_bytes();

        let image = ElfImage::parse(bytes).expect("kernel parser must accept the guest ELF");
        let plan = LoadPlan::new(&image).expect("kernel load plan must accept the guest ELF");

        assert_eq!(image.entry().as_u64(), GUEST_ENTRY);
        assert!(plan.segments().count() >= 1);

        for segment in plan.segments() {
            let flags = segment.flags();
            assert!(flags.read(), "every mapped page must be readable");
            assert!(
                !flags.write() || !flags.execute(),
                "no segment may be writable and executable"
            );
            let vaddr = segment.virtual_start().as_u64();
            let memory_end = vaddr + segment.memory_len() as u64;
            assert!(vaddr >= USER_START, "segment below USER_START");
            assert!(
                memory_end <= USER_GUARD_BOTTOM,
                "segment must stay below the guard page"
            );
        }
    }

    // Catches build and I/O failures losing their status, cargo log or reason
    // when printed. The cargo log starts on its own line.
    #[test]
    fn guest_errors_print_their_status_log_and_reason() {
        let build = GuestError::Build {
            status: Some(101),
            log: "\nerror[E0425]: cannot find value\n".into(),
        };
        assert_eq!(
            std::string::ToString::to_string(&build),
            "guest build failed with status 101:\nerror[E0425]: cannot find value\n"
        );
        let signalled = GuestError::Build {
            status: None,
            log: "\n".into(),
        };
        assert_eq!(
            std::string::ToString::to_string(&signalled),
            "guest build failed with status unknown:\n"
        );
        let io = GuestError::Io("permission denied".into());
        assert_eq!(
            std::string::ToString::to_string(&io),
            "guest io failed: permission denied"
        );
    }

    // entryが実行可能segmentの先頭pageに乗っていることはparser契約
    // (EntryNotExecutable) が保証する。ここでは文書化された配置
    // (entry=USER_START) を明示的に固定する。
    #[test]
    fn guest_entry_stays_at_the_documented_user_start() {
        let bytes = guest_bytes();
        let image = ElfImage::parse(bytes).expect("kernel parser must accept the guest ELF");
        assert_eq!(image.entry().as_u64(), USER_START);
    }
}
