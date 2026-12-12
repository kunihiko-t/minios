use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Setup,
    Build,
    Run,
    /// user shell（`SH.ELF`）をboot payloadにして端末から対話的に使う。
    Sh(ShOptions),
    Bundle(BundleOptions),
    Test(TestRequest),
    Check,
    Fuzz(FuzzOptions),
}

/// `cargo xtask sh`の入力。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShOptions {
    /// `Some(path)`ならdisk imageをそのpathへ置いて終了後も残す。
    pub disk: Option<PathBuf>,
    /// QEMU `virt`のhart数。1から`MAX_SMP_HARTS`までで、2以上ならsecondary
    /// hartもuser processを実行する。
    pub harts: usize,
}

impl Default for ShOptions {
    fn default() -> Self {
        Self {
            disk: None,
            harts: 1,
        }
    }
}

/// `cargo xtask bundle`の入力。`None`の項目はbundle側の既定値を使う。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BundleOptions {
    pub name: Option<String>,
    pub args: Vec<String>,
    /// 複数image (manifest v2) bundleのguest bin名。空なら単一image v1を生成する。
    pub images: Vec<String>,
    pub output: Option<PathBuf>,
}

/// `cargo xtask fuzz`の入力。`None`の項目はfuzz側の既定値を使う。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FuzzOptions {
    /// 対象parser名。`fat32`、`elf`、`boot-payload`、`net`のいずれか。
    pub target: Option<String>,
    pub seed: Option<u64>,
    pub iters: Option<u64>,
    pub max_bytes: Option<usize>,
    /// 入力あたりtimeout(秒)。
    pub input_timeout: Option<u64>,
    /// 全体の制限時間(秒)。`None`は無制限。
    pub time_limit: Option<u64>,
    /// 入力あたりallocation上限(bytes)。
    pub alloc_cap: Option<usize>,
    pub corpus_dir: Option<PathBuf>,
    pub output_dir: Option<PathBuf>,
    /// 指定時はこの一つのfileを変異なしで再生する。
    pub input: Option<PathBuf>,
}

/// `cargo xtask test`の入力。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TestRequest {
    pub filter: TestFilter,
    /// QEMU `virt`のhart数。1から`MAX_SMP_HARTS`までで、2以上なら`smp-*`以外の
    /// QEMU testもそのhart数で起動する。
    pub harts: usize,
    /// 計画全体を続けて実行する回数。最初の失敗で止まる。
    pub repeat: usize,
}

impl TestRequest {
    /// `filter`を1 hartで1回だけ実行する要求。
    pub const fn new(filter: TestFilter) -> Self {
        Self {
            filter,
            harts: 1,
            repeat: 1,
        }
    }
}

/// `--repeat`の上限。打ち間違えた大きな値で計画を作らないためのもの。
pub const MAX_TEST_REPEAT: usize = 1000;

/// `--smp`で選べるhart数の上限。kernelが`HartLocal`を持てるhartの数
/// （`kernel/src/hart.rs`の`MAX_HARTS`）と同じにする。
pub const MAX_SMP_HARTS: usize = 4;

/// `cargo xtask test`が受け付けるtest名。helpの一覧と同じ順に並べる。
pub(crate) const TEST_NAMES: [(&str, TestFilter); 60] = [
    ("all", TestFilter::All),
    ("boot", TestFilter::Boot),
    ("trap", TestFilter::Trap),
    ("timer", TestFilter::Timer),
    ("memory", TestFilter::Memory),
    ("vm", TestFilter::Vm),
    ("elf", TestFilter::Elf),
    ("user-entry", TestFilter::UserEntry),
    ("user-trap", TestFilter::UserTrap),
    ("user-syscall", TestFilter::UserSyscall),
    ("user-exit", TestFilter::UserExit),
    ("kernel-stack", TestFilter::KernelStack),
    ("fdt", TestFilter::Fdt),
    ("heap", TestFilter::Heap),
    ("virtio", TestFilter::Virtio),
    ("payload", TestFilter::Payload),
    ("payload-args", TestFilter::PayloadArgs),
    ("payload-stdin", TestFilter::PayloadStdin),
    ("file", TestFilter::File),
    ("file-fd", TestFilter::FileFd),
    ("file-write", TestFilter::FileWrite),
    ("file-unlink", TestFilter::FileUnlink),
    ("file-seek", TestFilter::FileSeek),
    ("file-rename", TestFilter::FileRename),
    ("file-mkdir", TestFilter::FileMkdir),
    ("file-spawn", TestFilter::FileSpawn),
    ("file-waitpid", TestFilter::FileWaitpid),
    ("file-stat", TestFilter::FileStat),
    ("file-readdir", TestFilter::FileReaddir),
    ("file-exec", TestFilter::FileExec),
    ("file-fdinherit", TestFilter::FileFdinherit),
    ("file-pipe", TestFilter::FilePipe),
    ("user-heap", TestFilter::UserHeap),
    ("user-sleep", TestFilter::UserSleep),
    ("user-dup", TestFilter::UserDup),
    ("spawn-args", TestFilter::SpawnArgs),
    ("user-shell", TestFilter::UserShell),
    ("sched", TestFilter::Sched),
    ("sched-io", TestFilter::SchedIo),
    ("sched-io-partial", TestFilter::SchedIoPartial),
    ("irq-uart", TestFilter::IrqUart),
    ("irq-blk", TestFilter::IrqBlk),
    ("net-arp", TestFilter::NetArp),
    ("net-ping", TestFilter::NetPing),
    ("net-udp", TestFilter::NetUdp),
    ("net-sock", TestFilter::NetSock),
    ("proc-fault", TestFilter::ProcFault),
    ("proc-kill", TestFilter::ProcKill),
    ("stack-budget", TestFilter::StackBudget),
    ("shell", TestFilter::Shell),
    ("smp-boot", TestFilter::SmpBoot),
    ("smp-timer", TestFilter::SmpTimer),
    ("smp-ipi", TestFilter::SmpIpi),
    ("smp-irq", TestFilter::SmpIrq),
    ("smp-heap", TestFilter::SmpHeap),
    ("smp-sched", TestFilter::SmpSched),
    ("smp-wake", TestFilter::SmpWake),
    ("smp-stack", TestFilter::SmpStack),
    ("smp-kill", TestFilter::SmpKill),
    ("smp-four", TestFilter::SmpFour),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestFilter {
    All,
    Boot,
    Trap,
    Timer,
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
    PayloadArgs,
    PayloadStdin,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    MissingCommand,
    UnknownCommand(String),
    InvalidBundleOptions(String),
    InvalidFuzzOptions(String),
    InvalidShOptions(String),
    InvalidTestOptions(String),
}

pub fn help() -> &'static str {
    "MiniOS development commands:\n\
  cargo xtask setup\n\
  cargo xtask build\n\
  cargo xtask run\n\
  cargo xtask sh [--disk <path>] [--smp <1-4>]\n\
  cargo xtask bundle [--name <name>] [--arg <value>]... [--output <path>]\n\
  cargo xtask bundle --image <guest-bin> [--image <guest-bin>]... [--output <path>]\n\
  cargo xtask test [--smp <1-4>] [--repeat <n>] [all|boot|trap|timer|memory|vm|elf|user-entry|user-trap|user-syscall|user-exit|kernel-stack|fdt|heap|virtio|payload|payload-args|payload-stdin|file|file-fd|file-write|file-unlink|file-seek|file-rename|file-mkdir|file-spawn|file-waitpid|file-stat|file-readdir|file-exec|file-fdinherit|file-pipe|user-heap|user-sleep|user-dup|spawn-args|user-shell|sched|sched-io|sched-io-partial|irq-uart|irq-blk|net-arp|net-ping|net-udp|net-sock|proc-fault|proc-kill|stack-budget|shell|smp-boot|smp-timer|smp-ipi|smp-irq|smp-heap|smp-sched|smp-wake|smp-stack|smp-kill|smp-four]\n\
  cargo xtask check\n\
  cargo xtask fuzz --target <fat32|elf|boot-payload|net|fdt|fat32-write> [--seed <n>] [--iters <n>] [--max-bytes <n>] [--input-timeout <secs>] [--time-limit <secs>] [--alloc-cap <n>] [--corpus <dir>] [--output <dir>]\n\
  cargo xtask fuzz --target <fat32|elf|boot-payload|net|fdt|fat32-write> --input <file>"
}

pub fn parse(args: &[String]) -> Result<Command, CliError> {
    match args {
        [command] if command == "setup" => Ok(Command::Setup),
        [command] if command == "build" => Ok(Command::Build),
        [command] if command == "run" => Ok(Command::Run),
        [command, options @ ..] if command == "sh" => parse_sh_options(options).map(Command::Sh),
        [command, options @ ..] if command == "test" => {
            parse_test_options(options).map(Command::Test)
        }
        [command] if command == "check" => Ok(Command::Check),
        [command, options @ ..] if command == "bundle" => {
            parse_bundle_options(options).map(Command::Bundle)
        }
        [command, options @ ..] if command == "fuzz" => {
            parse_fuzz_options(options).map(Command::Fuzz)
        }
        [] => Err(CliError::MissingCommand),
        [command, ..] => Err(CliError::UnknownCommand(command.clone())),
    }
}

/// `test`以降をparseする。`--smp <1-4>`と`--repeat <n>`はそれぞれ一回まで、
/// test名の前後どちらにも置ける。test名は一つまでで、省略は`all`と同じである。
fn parse_test_options(options: &[String]) -> Result<TestRequest, CliError> {
    let invalid = CliError::InvalidTestOptions;
    let mut request = TestRequest::new(TestFilter::All);
    let mut seen_smp = false;
    let mut seen_repeat = false;
    let mut seen_name = false;
    let mut options = options.iter();
    while let Some(option) = options.next() {
        match option.as_str() {
            "--smp" if seen_smp => {
                return Err(invalid("duplicate test option: --smp".to_owned()));
            }
            "--smp" => {
                seen_smp = true;
                let Some(value) = options.next() else {
                    return Err(invalid(smp_missing()));
                };
                request.harts = parse_harts(value).map_err(invalid)?;
            }
            "--repeat" if seen_repeat => {
                return Err(invalid("duplicate test option: --repeat".to_owned()));
            }
            "--repeat" => {
                seen_repeat = true;
                let Some(value) = options.next() else {
                    return Err(invalid(format!(
                        "--repeat requires a count (1 to {MAX_TEST_REPEAT})"
                    )));
                };
                request.repeat = value
                    .parse::<usize>()
                    .ok()
                    .filter(|count| (1..=MAX_TEST_REPEAT).contains(count))
                    .ok_or_else(|| {
                        invalid(format!(
                            "--repeat expects a count from 1 to {MAX_TEST_REPEAT}, got {value}"
                        ))
                    })?;
            }
            option if option.starts_with("--") => {
                return Err(invalid(format!("unknown test option: {option}")));
            }
            name if seen_name => {
                return Err(invalid(format!("unexpected test argument: {name}")));
            }
            name => {
                seen_name = true;
                request.filter =
                    test_filter(name).ok_or_else(|| invalid(format!("unknown test: {name}")))?;
            }
        }
    }
    Ok(request)
}

/// `--smp`に値がないときのerror。
fn smp_missing() -> String {
    format!("--smp requires a hart count (1 to {MAX_SMP_HARTS})")
}

/// `--smp`の値を、1から`MAX_SMP_HARTS`までのhart数として読む。
fn parse_harts(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .ok()
        .filter(|harts| (1..=MAX_SMP_HARTS).contains(harts))
        .ok_or_else(|| format!("--smp expects 1 to {MAX_SMP_HARTS} harts, got {value}"))
}

/// test名に対応する`TestFilter`。知らない名前は`None`である。
fn test_filter(name: &str) -> Option<TestFilter> {
    TEST_NAMES
        .iter()
        .find(|(known, _)| *known == name)
        .map(|&(_, filter)| filter)
}

/// `sh`以降のoption列をparseする。`--disk <path>`と`--smp <1-4>`を
/// 任意の順で一度ずつ受け付ける。
fn parse_sh_options(options: &[String]) -> Result<ShOptions, CliError> {
    let mut parsed = ShOptions::default();
    let mut seen_disk = false;
    let mut seen_smp = false;
    let mut index = 0;
    while index < options.len() {
        let flag = options[index].as_str();
        let Some(value) = options.get(index + 1) else {
            return Err(CliError::InvalidShOptions(match flag {
                "--disk" => "--disk requires a path".to_owned(),
                "--smp" => smp_missing(),
                _ => format!("unknown sh option: {flag}"),
            }));
        };
        match flag {
            "--disk" if seen_disk => {
                return Err(CliError::InvalidShOptions(
                    "duplicate sh option: --disk".to_owned(),
                ));
            }
            "--disk" => {
                seen_disk = true;
                parsed.disk = Some(PathBuf::from(value));
            }
            "--smp" if seen_smp => {
                return Err(CliError::InvalidShOptions(
                    "duplicate sh option: --smp".to_owned(),
                ));
            }
            "--smp" => {
                seen_smp = true;
                parsed.harts = parse_harts(value).map_err(CliError::InvalidShOptions)?;
            }
            _ => {
                return Err(CliError::InvalidShOptions(format!(
                    "unknown sh option: {flag}"
                )));
            }
        }
        index += 2;
    }
    Ok(parsed)
}

/// `bundle`以降のoption列をparseする。`--arg`だけが繰り返し可能で、
/// 値の意味検査 (文字種や上限) はbundle生成側の責務である。
fn parse_bundle_options(options: &[String]) -> Result<BundleOptions, CliError> {
    let mut parsed = BundleOptions::default();
    let mut index = 0;
    while index < options.len() {
        let flag = options[index].as_str();
        match flag {
            "--name" | "--arg" | "--output" | "--image" => {
                let Some(value) = options.get(index + 1) else {
                    return Err(CliError::InvalidBundleOptions(format!(
                        "bundle option {flag} requires a value"
                    )));
                };
                match flag {
                    "--name" => {
                        if parsed.name.replace(value.clone()).is_some() {
                            return Err(CliError::InvalidBundleOptions(
                                "duplicate bundle option: --name".to_owned(),
                            ));
                        }
                    }
                    "--arg" => parsed.args.push(value.clone()),
                    "--image" => parsed.images.push(value.clone()),
                    _ => {
                        if parsed.output.replace(PathBuf::from(value)).is_some() {
                            return Err(CliError::InvalidBundleOptions(
                                "duplicate bundle option: --output".to_owned(),
                            ));
                        }
                    }
                }
                index += 2;
            }
            other => {
                return Err(CliError::InvalidBundleOptions(format!(
                    "unknown bundle option: {other}"
                )));
            }
        }
    }
    // 複数imageモードでは`--name`/`--arg`は単一image専用のため併用不可にし、
    // image数はmanifest format上限と同じ4までに制限する。
    if !parsed.images.is_empty() && (parsed.name.is_some() || !parsed.args.is_empty()) {
        return Err(CliError::InvalidBundleOptions(
            "--image cannot be combined with --name or --arg".to_owned(),
        ));
    }
    if parsed.images.len() > minios_abi::manifest::IMAGE_MAX_COUNT {
        return Err(CliError::InvalidBundleOptions(format!(
            "too many --image options (max {})",
            minios_abi::manifest::IMAGE_MAX_COUNT
        )));
    }
    Ok(parsed)
}

/// `fuzz`以降のoption列をparseする。数値とpathの意味検査 (上限や存在確認)
/// はfuzz実行側の責務である。`--target`の必須化もここで行う。
fn parse_fuzz_options(options: &[String]) -> Result<FuzzOptions, CliError> {
    let mut parsed = FuzzOptions::default();
    let mut index = 0;
    while index < options.len() {
        let flag = options[index].as_str();
        let Some(value) = options.get(index + 1) else {
            return Err(CliError::InvalidFuzzOptions(format!(
                "fuzz option {flag} requires a value"
            )));
        };
        match flag {
            "--target" => set_once(&mut parsed.target, value.clone(), flag)?,
            "--seed" => set_once(&mut parsed.seed, parse_num(value, flag)?, flag)?,
            "--iters" => set_once(&mut parsed.iters, parse_num(value, flag)?, flag)?,
            "--max-bytes" => set_once(&mut parsed.max_bytes, parse_num(value, flag)?, flag)?,
            "--input-timeout" => {
                set_once(&mut parsed.input_timeout, parse_num(value, flag)?, flag)?
            }
            "--time-limit" => set_once(&mut parsed.time_limit, parse_num(value, flag)?, flag)?,
            "--alloc-cap" => set_once(&mut parsed.alloc_cap, parse_num(value, flag)?, flag)?,
            "--corpus" => set_once(&mut parsed.corpus_dir, PathBuf::from(value), flag)?,
            "--output" => set_once(&mut parsed.output_dir, PathBuf::from(value), flag)?,
            "--input" => set_once(&mut parsed.input, PathBuf::from(value), flag)?,
            other => {
                return Err(CliError::InvalidFuzzOptions(format!(
                    "unknown fuzz option: {other}"
                )));
            }
        }
        index += 2;
    }
    if parsed.target.is_none() {
        return Err(CliError::InvalidFuzzOptions(format!(
            "fuzz requires --target <{}>",
            crate::fuzz::FuzzTarget::cli_names()
        )));
    }
    Ok(parsed)
}

fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), CliError> {
    if slot.replace(value).is_some() {
        return Err(CliError::InvalidFuzzOptions(format!(
            "duplicate fuzz option: {flag}"
        )));
    }
    Ok(())
}

fn parse_num<T: std::str::FromStr>(value: &str, flag: &str) -> Result<T, CliError> {
    value.parse::<T>().map_err(|_| {
        CliError::InvalidFuzzOptions(format!("fuzz option {flag} expects a number: {value}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn parses_all_public_commands() {
        assert_eq!(parse(&owned(&["setup"])), Ok(Command::Setup));
        assert_eq!(parse(&owned(&["build"])), Ok(Command::Build));
        assert_eq!(parse(&owned(&["run"])), Ok(Command::Run));
        assert_eq!(
            parse(&owned(&["sh"])),
            Ok(Command::Sh(ShOptions::default()))
        );
        assert_eq!(
            parse(&owned(&["sh", "--disk", "work.img"])),
            Ok(Command::Sh(ShOptions {
                disk: Some(PathBuf::from("work.img")),
                harts: 1,
            }))
        );
        assert!(matches!(
            parse(&owned(&["sh", "--disk"])),
            Err(CliError::InvalidShOptions(_))
        ));
        assert!(matches!(
            parse(&owned(&["sh", "--keep"])),
            Err(CliError::InvalidShOptions(_))
        ));
        assert_eq!(
            parse(&owned(&["test"])),
            Ok(Command::Test(TestRequest::new(TestFilter::All)))
        );
        assert_eq!(
            parse(&owned(&["test", "timer"])),
            Ok(Command::Test(TestRequest::new(TestFilter::Timer)))
        );
        assert_eq!(parse(&owned(&["check"])), Ok(Command::Check));
        assert_eq!(
            parse(&owned(&["fuzz", "--target", "elf"])),
            Ok(Command::Fuzz(FuzzOptions {
                target: Some("elf".to_owned()),
                ..FuzzOptions::default()
            }))
        );
    }

    #[test]
    fn parses_fuzz_options_and_rejects_bad_ones() {
        assert_eq!(
            parse(&owned(&[
                "fuzz",
                "--target",
                "fat32",
                "--seed",
                "9",
                "--iters",
                "250",
                "--max-bytes",
                "4096",
                "--input-timeout",
                "2",
                "--time-limit",
                "60",
                "--alloc-cap",
                "1048576",
                "--corpus",
                "corpus",
                "--output",
                "out",
            ])),
            Ok(Command::Fuzz(FuzzOptions {
                target: Some("fat32".to_owned()),
                seed: Some(9),
                iters: Some(250),
                max_bytes: Some(4096),
                input_timeout: Some(2),
                time_limit: Some(60),
                alloc_cap: Some(1048576),
                corpus_dir: Some(PathBuf::from("corpus")),
                output_dir: Some(PathBuf::from("out")),
                input: None,
            }))
        );
        assert_eq!(
            parse(&owned(&[
                "fuzz",
                "--target",
                "boot-payload",
                "--input",
                "finding.bin",
            ])),
            Ok(Command::Fuzz(FuzzOptions {
                target: Some("boot-payload".to_owned()),
                input: Some(PathBuf::from("finding.bin")),
                ..FuzzOptions::default()
            }))
        );
        assert!(matches!(
            parse(&owned(&["fuzz"])),
            Err(CliError::InvalidFuzzOptions(_))
        ));
        assert!(matches!(
            parse(&owned(&["fuzz", "--iters", "1"])),
            Err(CliError::InvalidFuzzOptions(_))
        ));
        assert!(matches!(
            parse(&owned(&["fuzz", "--target", "elf", "--seed"])),
            Err(CliError::InvalidFuzzOptions(_))
        ));
        assert!(matches!(
            parse(&owned(&["fuzz", "--target", "elf", "--seed", "abc"])),
            Err(CliError::InvalidFuzzOptions(_))
        ));
        assert!(matches!(
            parse(&owned(&["fuzz", "--target", "elf", "--target", "fat32"])),
            Err(CliError::InvalidFuzzOptions(_))
        ));
        assert!(matches!(
            parse(&owned(&["fuzz", "--target", "elf", "--bogus", "1"])),
            Err(CliError::InvalidFuzzOptions(_))
        ));
    }

    #[test]
    fn parses_explicit_all_and_every_individual_test_filter() {
        for (args, expected) in [
            (vec!["test", "all"], TestFilter::All),
            (vec!["test", "boot"], TestFilter::Boot),
            (vec!["test", "trap"], TestFilter::Trap),
            (vec!["test", "timer"], TestFilter::Timer),
            (vec!["test", "memory"], TestFilter::Memory),
            (vec!["test", "vm"], TestFilter::Vm),
            (vec!["test", "elf"], TestFilter::Elf),
            (vec!["test", "user-entry"], TestFilter::UserEntry),
            (vec!["test", "user-trap"], TestFilter::UserTrap),
            (vec!["test", "user-syscall"], TestFilter::UserSyscall),
            (vec!["test", "user-exit"], TestFilter::UserExit),
            (vec!["test", "kernel-stack"], TestFilter::KernelStack),
            (vec!["test", "fdt"], TestFilter::Fdt),
            (vec!["test", "heap"], TestFilter::Heap),
            (vec!["test", "virtio"], TestFilter::Virtio),
            (vec!["test", "payload"], TestFilter::Payload),
            (vec!["test", "payload-args"], TestFilter::PayloadArgs),
            (vec!["test", "payload-stdin"], TestFilter::PayloadStdin),
            (vec!["test", "file"], TestFilter::File),
            (vec!["test", "file-fd"], TestFilter::FileFd),
            (vec!["test", "file-write"], TestFilter::FileWrite),
            (vec!["test", "file-unlink"], TestFilter::FileUnlink),
            (vec!["test", "file-seek"], TestFilter::FileSeek),
            (vec!["test", "file-rename"], TestFilter::FileRename),
            (vec!["test", "file-mkdir"], TestFilter::FileMkdir),
            (vec!["test", "file-spawn"], TestFilter::FileSpawn),
            (vec!["test", "file-waitpid"], TestFilter::FileWaitpid),
            (vec!["test", "file-stat"], TestFilter::FileStat),
            (vec!["test", "file-readdir"], TestFilter::FileReaddir),
            (vec!["test", "file-exec"], TestFilter::FileExec),
            (vec!["test", "file-fdinherit"], TestFilter::FileFdinherit),
            (vec!["test", "file-pipe"], TestFilter::FilePipe),
            (vec!["test", "user-heap"], TestFilter::UserHeap),
            (vec!["test", "user-sleep"], TestFilter::UserSleep),
            (vec!["test", "user-dup"], TestFilter::UserDup),
            (vec!["test", "spawn-args"], TestFilter::SpawnArgs),
            (vec!["test", "user-shell"], TestFilter::UserShell),
            (vec!["test", "sched"], TestFilter::Sched),
            (vec!["test", "sched-io"], TestFilter::SchedIo),
            (vec!["test", "sched-io-partial"], TestFilter::SchedIoPartial),
            (vec!["test", "irq-uart"], TestFilter::IrqUart),
            (vec!["test", "irq-blk"], TestFilter::IrqBlk),
            (vec!["test", "net-arp"], TestFilter::NetArp),
            (vec!["test", "net-ping"], TestFilter::NetPing),
            (vec!["test", "net-udp"], TestFilter::NetUdp),
            (vec!["test", "net-sock"], TestFilter::NetSock),
            (vec!["test", "proc-fault"], TestFilter::ProcFault),
            (vec!["test", "proc-kill"], TestFilter::ProcKill),
            (vec!["test", "stack-budget"], TestFilter::StackBudget),
            (vec!["test", "shell"], TestFilter::Shell),
            (vec!["test", "smp-boot"], TestFilter::SmpBoot),
            (vec!["test", "smp-timer"], TestFilter::SmpTimer),
            (vec!["test", "smp-ipi"], TestFilter::SmpIpi),
            (vec!["test", "smp-irq"], TestFilter::SmpIrq),
            (vec!["test", "smp-heap"], TestFilter::SmpHeap),
            (vec!["test", "smp-sched"], TestFilter::SmpSched),
            (vec!["test", "smp-wake"], TestFilter::SmpWake),
            (vec!["test", "smp-stack"], TestFilter::SmpStack),
            (vec!["test", "smp-kill"], TestFilter::SmpKill),
            (vec!["test", "smp-four"], TestFilter::SmpFour),
        ] {
            assert_eq!(
                parse(&owned(&args)),
                Ok(Command::Test(TestRequest::new(expected)))
            );
        }
    }

    #[test]
    fn parses_hart_count_and_repeat_around_the_test_filter() {
        let request = |filter, harts, repeat| {
            Ok(Command::Test(TestRequest {
                filter,
                harts,
                repeat,
            }))
        };
        assert_eq!(
            parse(&owned(&["test", "--smp", "2"])),
            request(TestFilter::All, 2, 1)
        );
        assert_eq!(
            parse(&owned(&["test", "--smp", "2", "net-udp"])),
            request(TestFilter::NetUdp, 2, 1)
        );
        assert_eq!(
            parse(&owned(&["test", "--smp", "1", "boot"])),
            request(TestFilter::Boot, 1, 1)
        );
        assert_eq!(
            parse(&owned(&["test", "--smp", "3", "sched"])),
            request(TestFilter::Sched, 3, 1)
        );
        assert_eq!(
            parse(&owned(&["test", "user-shell", "--smp", "4"])),
            request(TestFilter::UserShell, MAX_SMP_HARTS, 1)
        );
        assert_eq!(
            parse(&owned(&["test", "--repeat", "5", "smp-kill"])),
            request(TestFilter::SmpKill, 1, 5)
        );
        // optionはtest名の前後どちらにも、どの順にも置ける。
        for args in [
            &["test", "--smp", "2", "--repeat", "10", "boot"][..],
            &["test", "--repeat", "10", "--smp", "2", "boot"][..],
            &["test", "boot", "--smp", "2", "--repeat", "10"][..],
            &["test", "--repeat", "10", "boot", "--smp", "2"][..],
        ] {
            assert_eq!(
                parse(&owned(args)),
                request(TestFilter::Boot, 2, 10),
                "{args:?}"
            );
        }
        assert_eq!(
            parse(&owned(&["test", "--repeat", "1000"])),
            request(TestFilter::All, 1, MAX_TEST_REPEAT)
        );
        for args in [
            &["test", "--smp"][..],
            &["test", "--smp", "0", "boot"][..],
            &["test", "--smp", "5", "boot"][..],
            &["test", "--smp", "-2", "boot"][..],
            &["test", "--smp", "two"][..],
            &["test", "--smp", "2", "--smp", "2", "boot"][..],
            &["test", "--repeat"][..],
            &["test", "--repeat", "0", "boot"][..],
            &["test", "--repeat", "1001", "boot"][..],
            &["test", "--repeat", "-1", "boot"][..],
            &["test", "--repeat", "many", "boot"][..],
            &["test", "--repeat", "2", "--repeat", "2", "boot"][..],
            &["test", "--forever", "boot"][..],
            &["test", "boot", "trap"][..],
            &["test", "bogus"][..],
        ] {
            assert!(
                matches!(parse(&owned(args)), Err(CliError::InvalidTestOptions(_))),
                "{args:?}"
            );
        }
        assert_eq!(
            parse(&owned(&["test", "--smp", "2", "bogus"])),
            Err(CliError::InvalidTestOptions(
                "unknown test: bogus".to_owned()
            ))
        );
        assert_eq!(
            parse(&owned(&["test", "--smp", "8"])),
            Err(CliError::InvalidTestOptions(
                "--smp expects 1 to 4 harts, got 8".to_owned()
            ))
        );
        assert_eq!(
            parse(&owned(&["test", "--smp"])),
            Err(CliError::InvalidTestOptions(
                "--smp requires a hart count (1 to 4)".to_owned()
            ))
        );
    }

    // Catches the CLI offering more harts than the kernel has `HartLocal`
    // slots for: the extra harts would stay stopped while the test or shell
    // claimed to use them.
    #[test]
    fn smp_hart_limit_matches_the_kernel_hart_slots() {
        let hart_rs = include_str!("../../kernel/src/hart.rs");
        let declaration = format!("pub(crate) const MAX_HARTS: usize = {MAX_SMP_HARTS};");
        assert!(
            hart_rs.contains(&declaration),
            "kernel/src/hart.rs must declare `{declaration}`"
        );
    }

    #[test]
    fn rejects_unknown_command_with_helpful_name() {
        let args = vec!["unknown".to_owned()];
        assert_eq!(
            parse(&args),
            Err(CliError::UnknownCommand("unknown".to_owned()))
        );
    }

    #[test]
    fn help_advertises_every_public_command_and_test_filter() {
        let help = help();

        for command in [
            "cargo xtask setup",
            "cargo xtask build",
            "cargo xtask run",
            "cargo xtask bundle [--name <name>] [--arg <value>]... [--output <path>]",
            "cargo xtask bundle --image <guest-bin> [--image <guest-bin>]... [--output <path>]",
            "cargo xtask test [--smp <1-4>] [--repeat <n>] [all|boot|trap|timer|memory|vm|elf|user-entry|user-trap|user-syscall|user-exit|kernel-stack|fdt|heap|virtio|payload|payload-args|payload-stdin|file|file-fd|file-write|file-unlink|file-seek|file-rename|file-mkdir|file-spawn|file-waitpid|file-stat|file-readdir|file-exec|file-fdinherit|file-pipe|user-heap|user-sleep|user-dup|spawn-args|user-shell|sched|sched-io|sched-io-partial|irq-uart|irq-blk|net-arp|net-ping|net-udp|net-sock|proc-fault|proc-kill|stack-budget|shell|smp-boot|smp-timer|smp-ipi|smp-irq|smp-heap|smp-sched|smp-wake|smp-stack|smp-kill|smp-four]",
            "cargo xtask check",
        ] {
            assert!(help.contains(command), "missing help entry: {command}");
        }
        let names: Vec<&str> = TEST_NAMES.iter().map(|(name, _)| *name).collect();
        assert!(
            help.contains(&format!("[{}]", names.join("|"))),
            "the help must list every test name in table order"
        );
        let targets = crate::fuzz::FuzzTarget::cli_names();
        for usage in [
            format!("cargo xtask fuzz --target <{targets}> [--seed <n>]"),
            format!("cargo xtask fuzz --target <{targets}> --input <file>"),
        ] {
            assert!(help.contains(&usage), "missing help entry: {usage}");
        }
        assert_eq!(
            parse(&owned(&["fuzz"])),
            Err(CliError::InvalidFuzzOptions(format!(
                "fuzz requires --target <{targets}>"
            )))
        );
    }

    /// 第1章は`cargo xtask`を引数なしで実行した出力を載せ、開発commandの
    /// 入口として読ませる。helpだけを変えて章が古くならないよう、全文が
    /// そのまま含まれることを確かめる。
    #[test]
    fn the_introduction_chapter_shows_the_current_help() {
        let path = crate::workspace_root().join("docs/guide/01-introduction.md");
        let chapter = std::fs::read_to_string(&path).expect("must read chapter 1");
        assert!(
            chapter.contains(help()),
            "{} must show the output of `cargo xtask` verbatim:\n{}",
            path.display(),
            help()
        );
    }

    #[test]
    fn parses_bundle_with_defaults() {
        assert_eq!(
            parse(&owned(&["bundle"])),
            Ok(Command::Bundle(BundleOptions::default()))
        );
    }

    #[test]
    fn parses_bundle_with_name_repeated_args_and_output() {
        assert_eq!(
            parse(&owned(&[
                "bundle",
                "--name",
                "hello",
                "--arg",
                "alpha",
                "--arg",
                "bravo",
                "--output",
                "target/hello.mcb",
            ])),
            Ok(Command::Bundle(BundleOptions {
                name: Some("hello".to_owned()),
                args: vec!["alpha".to_owned(), "bravo".to_owned()],
                images: vec![],
                output: Some(PathBuf::from("target/hello.mcb")),
            }))
        );
    }

    #[test]
    fn parses_bundle_with_multiple_images() {
        assert_eq!(
            parse(&owned(&[
                "bundle",
                "--image",
                "sched-a",
                "--image",
                "sched-b",
                "--output",
                "target/multi.mcb",
            ])),
            Ok(Command::Bundle(BundleOptions {
                name: None,
                args: vec![],
                images: vec!["sched-a".to_owned(), "sched-b".to_owned()],
                output: Some(PathBuf::from("target/multi.mcb")),
            }))
        );
    }

    #[test]
    fn rejects_mixing_images_with_single_image_options() {
        for extra in ["--name", "--arg"] {
            assert_eq!(
                parse(&owned(&["bundle", "--image", "a", extra, "x"])),
                Err(CliError::InvalidBundleOptions(
                    "--image cannot be combined with --name or --arg".to_owned()
                )),
                "extra={extra}"
            );
        }
    }

    #[test]
    fn rejects_more_images_than_the_manifest_limit() {
        let mut args = vec!["bundle"];
        for name in ["a", "b", "c", "d", "e"] {
            args.push("--image");
            args.push(name);
        }
        assert_eq!(
            parse(&owned(&args)),
            Err(CliError::InvalidBundleOptions(
                "too many --image options (max 4)".to_owned()
            ))
        );
    }

    #[test]
    fn rejects_bundle_option_without_a_value() {
        assert_eq!(
            parse(&owned(&["bundle", "--name"])),
            Err(CliError::InvalidBundleOptions(
                "bundle option --name requires a value".to_owned()
            ))
        );
    }

    #[test]
    fn rejects_unknown_bundle_option_by_name() {
        assert_eq!(
            parse(&owned(&["bundle", "--compress"])),
            Err(CliError::InvalidBundleOptions(
                "unknown bundle option: --compress".to_owned()
            ))
        );
    }

    #[test]
    fn rejects_duplicate_bundle_name_and_output() {
        assert_eq!(
            parse(&owned(&["bundle", "--name", "a", "--name", "b"])),
            Err(CliError::InvalidBundleOptions(
                "duplicate bundle option: --name".to_owned()
            ))
        );
        assert_eq!(
            parse(&owned(&["bundle", "--output", "a", "--output", "b"])),
            Err(CliError::InvalidBundleOptions(
                "duplicate bundle option: --output".to_owned()
            ))
        );
    }

    // Catches `sh` dropping the hart count, accepting it only in one position,
    // or silently taking a repeated, out-of-range or trailing option.
    #[test]
    fn sh_accepts_disk_and_hart_count_in_either_order() {
        let expected = Command::Sh(ShOptions {
            disk: Some(PathBuf::from("work.img")),
            harts: 2,
        });
        assert_eq!(
            parse(&owned(&["sh", "--smp", "2", "--disk", "work.img"])),
            Ok(expected.clone())
        );
        assert_eq!(
            parse(&owned(&["sh", "--disk", "work.img", "--smp", "2"])),
            Ok(expected)
        );
        assert_eq!(
            parse(&owned(&["sh", "--smp", "1"])),
            Ok(Command::Sh(ShOptions::default()))
        );
        assert_eq!(
            parse(&owned(&["sh", "--smp", "4"])),
            Ok(Command::Sh(ShOptions {
                disk: None,
                harts: MAX_SMP_HARTS,
            }))
        );
        for args in [
            &["sh", "--smp"][..],
            &["sh", "--smp", "5"][..],
            &["sh", "--smp", "0"][..],
            &["sh", "--smp", "two"][..],
            &["sh", "--smp", "2", "--smp", "2"][..],
            &["sh", "--disk", "a.img", "--disk", "b.img"][..],
            &["sh", "--smp", "2", "extra"][..],
        ] {
            assert!(
                matches!(parse(&owned(args)), Err(CliError::InvalidShOptions(_))),
                "{args:?}"
            );
        }
    }
}
