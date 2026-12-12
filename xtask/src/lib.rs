pub mod bundle;
pub mod cargo;
pub mod cli;
pub mod console;
pub mod disk;
pub mod docs;
pub mod fuzz;
pub mod guest;
mod imem;
pub mod qemu;
#[cfg(test)]
mod source_limits;
pub mod tools;

use std::{fmt, io::Write, path::Path, time::Instant};

use cli::{Command, TestFilter, TestRequest};

#[derive(Debug)]
pub enum XtaskError {
    Bundle(bundle::BundleError),
    Cargo(cargo::CargoError),
    Imem(String),
    Docs(docs::DocsError),
    Fuzz(fuzz::FuzzError),
    Qemu(qemu::QemuError),
    /// `check`の2 hart段階で失敗したtestの名前と、そのerror。
    OnTwoHarts {
        test: String,
        error: qemu::QemuError,
    },
    Tool(tools::ToolError),
}

impl fmt::Display for XtaskError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bundle(error) => error.fmt(formatter),
            Self::Cargo(error) => error.fmt(formatter),
            Self::Imem(error) => formatter.write_str(error),
            Self::Docs(error) => error.fmt(formatter),
            Self::Fuzz(error) => error.fmt(formatter),
            Self::Qemu(error) => error.fmt(formatter),
            Self::OnTwoHarts { test, error } => write!(formatter, "{test} failed: {error}"),
            Self::Tool(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for XtaskError {}

impl From<bundle::BundleError> for XtaskError {
    fn from(error: bundle::BundleError) -> Self {
        Self::Bundle(error)
    }
}

impl From<tools::ToolError> for XtaskError {
    fn from(error: tools::ToolError) -> Self {
        Self::Tool(error)
    }
}

impl From<cargo::CargoError> for XtaskError {
    fn from(error: cargo::CargoError) -> Self {
        Self::Cargo(error)
    }
}

impl From<fuzz::FuzzError> for XtaskError {
    fn from(error: fuzz::FuzzError) -> Self {
        Self::Fuzz(error)
    }
}

impl From<docs::DocsError> for XtaskError {
    fn from(error: docs::DocsError) -> Self {
        Self::Docs(error)
    }
}

impl From<qemu::QemuError> for XtaskError {
    fn from(error: qemu::QemuError) -> Self {
        Self::Qemu(error)
    }
}

pub(crate) fn workspace_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask must be in the workspace root")
        .to_path_buf()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Format,
    DocsLinks,
    DocsGuideStructure,
    DocsPublicationFiles,
    ClippyXtask,
    ClippyAbi,
    ClippyGuest,
    ClippyKernelLib,
    ClippyKernelBin,
    ClippyKernelRv32Bin,
    BuildKernel,
    BuildKernelRv32,
    AbiUnitTests,
    KernelUnitTests,
    GuestUnitTests,
    XtaskUnitTests,
    Qemu(qemu::TestKind),
    /// 同じQEMU testを、2以上のhart数のQEMU `virt`で実行する
    /// （`cargo xtask test --smp 2`など）。
    QemuOnHarts(qemu::TestKind, usize),
    /// `smp-*`以外の全QEMU testを、2 hartのQEMU `virt`でもう一度実行する。
    QemuAllOnTwoHarts,
}

impl Phase {
    fn cargo_args(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Format => Some(&["fmt", "--all", "--", "--check"]),
            Self::DocsLinks | Self::DocsGuideStructure | Self::DocsPublicationFiles => None,
            Self::ClippyXtask => Some(&[
                "clippy",
                "-p",
                "xtask",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ]),
            Self::ClippyAbi => Some(&[
                "clippy",
                "-p",
                "minios-abi",
                "--all-targets",
                "--locked",
                "--",
                "-D",
                "warnings",
            ]),
            Self::ClippyGuest => Some(&[
                "clippy",
                "-p",
                "minios-guest",
                "--target",
                "riscv64gc-unknown-none-elf",
                "--release",
                "--locked",
                "--",
                "-D",
                "warnings",
            ]),
            Self::ClippyKernelLib => Some(&[
                "clippy",
                "-p",
                "minios-kernel",
                "--lib",
                "--tests",
                "--locked",
                "--",
                "-D",
                "warnings",
            ]),
            Self::ClippyKernelBin => Some(&[
                "clippy",
                "-p",
                "minios-kernel",
                "--bin",
                "minios-kernel",
                "--target",
                "riscv64gc-unknown-none-elf",
                "--locked",
                "--",
                "-D",
                "warnings",
            ]),
            Self::ClippyKernelRv32Bin => Some(&[
                "clippy",
                "-p",
                "minios-kernel",
                "--bin",
                "minios-kernel",
                "--target",
                "riscv32im-unknown-none-elf",
                "--release",
                "--locked",
                "--",
                "-D",
                "warnings",
            ]),
            Self::BuildKernel => Some(&[
                "build",
                "-p",
                "minios-kernel",
                "--bin",
                "minios-kernel",
                "--target",
                "riscv64gc-unknown-none-elf",
                "--locked",
            ]),
            Self::BuildKernelRv32 => Some(&[
                "build",
                "-p",
                "minios-kernel",
                "--bin",
                "minios-kernel",
                "--target",
                "riscv32im-unknown-none-elf",
                "--release",
                "--locked",
            ]),
            Self::AbiUnitTests => Some(&["test", "-p", "minios-abi", "--locked"]),
            Self::KernelUnitTests => Some(&["test", "-p", "minios-kernel", "--lib", "--locked"]),
            Self::GuestUnitTests => Some(&["test", "-p", "minios-guest", "--lib", "--locked"]),
            Self::XtaskUnitTests => Some(&["test", "-p", "xtask", "--locked"]),
            Self::Qemu(_) | Self::QemuOnHarts(..) | Self::QemuAllOnTwoHarts => None,
        }
    }

    fn command(self) -> String {
        if let Some(args) = self.cargo_args() {
            return format!("cargo {}", args.join(" "));
        }
        match self {
            Self::DocsLinks => "check local Markdown links".to_owned(),
            Self::DocsGuideStructure => "check guide chapter structure".to_owned(),
            Self::DocsPublicationFiles => "check public publication files".to_owned(),
            Self::QemuOnHarts(kind, harts) => {
                format!("{} on {}", Self::Qemu(kind).command(), harts_phrase(harts))
            }
            Self::QemuAllOnTwoHarts => "QEMU tests on two harts".to_owned(),
            Self::Qemu(qemu::TestKind::Boot) => "QEMU boot test".to_owned(),
            Self::Qemu(qemu::TestKind::Trap) => "QEMU trap test".to_owned(),
            Self::Qemu(qemu::TestKind::Timer) => "QEMU timer test".to_owned(),
            Self::Qemu(qemu::TestKind::Memory) => "QEMU memory test".to_owned(),
            Self::Qemu(qemu::TestKind::Vm) => "QEMU VM test".to_owned(),
            Self::Qemu(qemu::TestKind::Elf) => "QEMU ELF test".to_owned(),
            Self::Qemu(qemu::TestKind::UserEntry) => "QEMU user-entry test".to_owned(),
            Self::Qemu(qemu::TestKind::UserTrap) => "QEMU user-trap test".to_owned(),
            Self::Qemu(qemu::TestKind::UserSyscall) => "QEMU user-syscall test".to_owned(),
            Self::Qemu(qemu::TestKind::UserExit) => "QEMU user-exit test".to_owned(),
            Self::Qemu(qemu::TestKind::KernelStack) => "QEMU kernel-stack test".to_owned(),
            Self::Qemu(qemu::TestKind::Fdt) => "QEMU fdt test".to_owned(),
            Self::Qemu(qemu::TestKind::Heap) => "QEMU heap test".to_owned(),
            Self::Qemu(qemu::TestKind::Virtio) => "QEMU virtio test".to_owned(),
            Self::Qemu(qemu::TestKind::Payload) => "QEMU payload test".to_owned(),
            Self::Qemu(qemu::TestKind::PayloadArgs) => "QEMU payload-args test".to_owned(),
            Self::Qemu(qemu::TestKind::PayloadStdin) => "QEMU payload-stdin test".to_owned(),
            Self::Qemu(qemu::TestKind::File) => "QEMU file test".to_owned(),
            Self::Qemu(qemu::TestKind::FileFd) => "QEMU file-fd test".to_owned(),
            Self::Qemu(qemu::TestKind::FileWrite) => "QEMU file-write test".to_owned(),
            Self::Qemu(qemu::TestKind::FileUnlink) => "QEMU file-unlink test".to_owned(),
            Self::Qemu(qemu::TestKind::FileSeek) => "QEMU file-seek test".to_owned(),
            Self::Qemu(qemu::TestKind::FileRename) => "QEMU file-rename test".to_owned(),
            Self::Qemu(qemu::TestKind::FileMkdir) => "QEMU file-mkdir test".to_owned(),
            Self::Qemu(qemu::TestKind::FileSpawn) => "QEMU file-spawn test".to_owned(),
            Self::Qemu(qemu::TestKind::FileWaitpid) => "QEMU file-waitpid test".to_owned(),
            Self::Qemu(qemu::TestKind::FileStat) => "QEMU file-stat test".to_owned(),
            Self::Qemu(qemu::TestKind::FileReaddir) => "QEMU file-readdir test".to_owned(),
            Self::Qemu(qemu::TestKind::FileExec) => "QEMU file-exec test".to_owned(),
            Self::Qemu(qemu::TestKind::FileFdinherit) => "QEMU file-fdinherit test".to_owned(),
            Self::Qemu(qemu::TestKind::FilePipe) => "QEMU file-pipe test".to_owned(),
            Self::Qemu(qemu::TestKind::UserHeap) => "QEMU user-heap test".to_owned(),
            Self::Qemu(qemu::TestKind::UserSleep) => "QEMU user-sleep test".to_owned(),
            Self::Qemu(qemu::TestKind::UserDup) => "QEMU user-dup test".to_owned(),
            Self::Qemu(qemu::TestKind::SpawnArgs) => "QEMU spawn-args test".to_owned(),
            Self::Qemu(qemu::TestKind::UserShell) => "QEMU user-shell test".to_owned(),
            Self::Qemu(qemu::TestKind::Sched) => "QEMU sched test".to_owned(),
            Self::Qemu(qemu::TestKind::SchedIo) => "QEMU sched-io test".to_owned(),
            Self::Qemu(qemu::TestKind::SchedIoPartial) => "QEMU sched-io-partial test".to_owned(),
            Self::Qemu(qemu::TestKind::IrqUart) => "QEMU irq-uart test".to_owned(),
            Self::Qemu(qemu::TestKind::IrqBlk) => "QEMU irq-blk test".to_owned(),
            Self::Qemu(qemu::TestKind::NetArp) => "QEMU net-arp test".to_owned(),
            Self::Qemu(qemu::TestKind::NetPing) => "QEMU net-ping test".to_owned(),
            Self::Qemu(qemu::TestKind::NetUdp) => "QEMU net-udp test".to_owned(),
            Self::Qemu(qemu::TestKind::NetSock) => "QEMU net-sock test".to_owned(),
            Self::Qemu(qemu::TestKind::ProcFault) => "QEMU proc-fault test".to_owned(),
            Self::Qemu(qemu::TestKind::ProcKill) => "QEMU proc-kill test".to_owned(),
            Self::Qemu(qemu::TestKind::StackBudget) => "QEMU stack-budget test".to_owned(),
            Self::Qemu(qemu::TestKind::Shell) => "QEMU shell test".to_owned(),
            Self::Qemu(qemu::TestKind::SmpBoot) => "QEMU smp-boot test".to_owned(),
            Self::Qemu(qemu::TestKind::SmpTimer) => "QEMU smp-timer test".to_owned(),
            Self::Qemu(qemu::TestKind::SmpIpi) => "QEMU smp-ipi test".to_owned(),
            Self::Qemu(qemu::TestKind::SmpIrq) => "QEMU smp-irq test".to_owned(),
            Self::Qemu(qemu::TestKind::SmpHeap) => "QEMU smp-heap test".to_owned(),
            Self::Qemu(qemu::TestKind::SmpSched) => "QEMU smp-sched test".to_owned(),
            Self::Qemu(qemu::TestKind::SmpWake) => "QEMU smp-wake test".to_owned(),
            Self::Qemu(qemu::TestKind::SmpStack) => "QEMU smp-stack test".to_owned(),
            Self::Qemu(qemu::TestKind::SmpKill) => "QEMU smp-kill test".to_owned(),
            Self::Qemu(qemu::TestKind::SmpFour) => "QEMU smp-four test".to_owned(),
            _ => unreachable!("Cargo phases returned above"),
        }
    }
}

/// 段階名に入れるhart数の英語表記。`--smp`の範囲は語で、それ以外は数字で書く。
fn harts_phrase(harts: usize) -> String {
    match harts {
        2 => "two harts".to_owned(),
        3 => "three harts".to_owned(),
        4 => "four harts".to_owned(),
        harts => format!("{harts} harts"),
    }
}

fn test_phases() -> Vec<Phase> {
    vec![
        Phase::KernelUnitTests,
        Phase::GuestUnitTests,
        Phase::XtaskUnitTests,
        Phase::Qemu(qemu::TestKind::Boot),
        Phase::Qemu(qemu::TestKind::Trap),
        Phase::Qemu(qemu::TestKind::Timer),
        Phase::Qemu(qemu::TestKind::Memory),
        Phase::Qemu(qemu::TestKind::Vm),
        Phase::Qemu(qemu::TestKind::Elf),
        Phase::Qemu(qemu::TestKind::UserEntry),
        Phase::Qemu(qemu::TestKind::UserTrap),
        Phase::Qemu(qemu::TestKind::UserSyscall),
        Phase::Qemu(qemu::TestKind::UserExit),
        Phase::Qemu(qemu::TestKind::KernelStack),
        Phase::Qemu(qemu::TestKind::Fdt),
        Phase::Qemu(qemu::TestKind::Heap),
        Phase::Qemu(qemu::TestKind::Virtio),
        Phase::Qemu(qemu::TestKind::Payload),
        Phase::Qemu(qemu::TestKind::PayloadArgs),
        Phase::Qemu(qemu::TestKind::PayloadStdin),
        Phase::Qemu(qemu::TestKind::File),
        Phase::Qemu(qemu::TestKind::FileFd),
        Phase::Qemu(qemu::TestKind::FileWrite),
        Phase::Qemu(qemu::TestKind::FileUnlink),
        Phase::Qemu(qemu::TestKind::FileSeek),
        Phase::Qemu(qemu::TestKind::FileRename),
        Phase::Qemu(qemu::TestKind::FileMkdir),
        Phase::Qemu(qemu::TestKind::FileSpawn),
        Phase::Qemu(qemu::TestKind::FileWaitpid),
        Phase::Qemu(qemu::TestKind::FileStat),
        Phase::Qemu(qemu::TestKind::FileReaddir),
        Phase::Qemu(qemu::TestKind::FileExec),
        Phase::Qemu(qemu::TestKind::FileFdinherit),
        Phase::Qemu(qemu::TestKind::FilePipe),
        Phase::Qemu(qemu::TestKind::UserHeap),
        Phase::Qemu(qemu::TestKind::UserSleep),
        Phase::Qemu(qemu::TestKind::UserDup),
        Phase::Qemu(qemu::TestKind::SpawnArgs),
        Phase::Qemu(qemu::TestKind::UserShell),
        Phase::Qemu(qemu::TestKind::Sched),
        Phase::Qemu(qemu::TestKind::SchedIo),
        Phase::Qemu(qemu::TestKind::SchedIoPartial),
        Phase::Qemu(qemu::TestKind::IrqUart),
        Phase::Qemu(qemu::TestKind::IrqBlk),
        Phase::Qemu(qemu::TestKind::NetArp),
        Phase::Qemu(qemu::TestKind::NetPing),
        Phase::Qemu(qemu::TestKind::NetUdp),
        Phase::Qemu(qemu::TestKind::NetSock),
        Phase::Qemu(qemu::TestKind::ProcFault),
        Phase::Qemu(qemu::TestKind::ProcKill),
        Phase::Qemu(qemu::TestKind::StackBudget),
        Phase::Qemu(qemu::TestKind::Shell),
        Phase::Qemu(qemu::TestKind::SmpBoot),
        Phase::Qemu(qemu::TestKind::SmpTimer),
        Phase::Qemu(qemu::TestKind::SmpIpi),
        Phase::Qemu(qemu::TestKind::SmpIrq),
        Phase::Qemu(qemu::TestKind::SmpHeap),
        Phase::Qemu(qemu::TestKind::SmpSched),
        Phase::Qemu(qemu::TestKind::SmpWake),
        Phase::Qemu(qemu::TestKind::SmpStack),
        Phase::Qemu(qemu::TestKind::SmpKill),
        Phase::Qemu(qemu::TestKind::SmpFour),
    ]
}

/// 2 hartでもう一度実行するQEMU test。`test all`の順のうち、hart数が
/// 決まっている`smp-*`を除いたものである。
fn two_hart_kinds() -> Vec<qemu::TestKind> {
    test_phases()
        .into_iter()
        .filter_map(|phase| match phase {
            Phase::Qemu(kind) if kind.fixed_harts().is_none() => Some(kind),
            _ => None,
        })
        .collect()
}

/// 計画のQEMU testを`harts`個のhartで実行する段階へ置き換える。`smp-*`は
/// 元からhart数が決まっているので、そのまま残す。
fn on_harts(phases: Vec<Phase>, harts: usize) -> Vec<Phase> {
    phases
        .into_iter()
        .map(|phase| match phase {
            Phase::Qemu(kind) if kind.fixed_harts().is_none() => Phase::QemuOnHarts(kind, harts),
            phase => phase,
        })
        .collect()
}

fn check_phases() -> Vec<Phase> {
    vec![
        Phase::Format,
        Phase::DocsLinks,
        Phase::DocsGuideStructure,
        Phase::DocsPublicationFiles,
        Phase::ClippyXtask,
        Phase::ClippyAbi,
        Phase::ClippyGuest,
        Phase::ClippyKernelLib,
        Phase::ClippyKernelBin,
        Phase::ClippyKernelRv32Bin,
        Phase::BuildKernel,
        Phase::BuildKernelRv32,
        Phase::AbiUnitTests,
        Phase::KernelUnitTests,
        Phase::GuestUnitTests,
        Phase::XtaskUnitTests,
        Phase::Qemu(qemu::TestKind::Boot),
        Phase::Qemu(qemu::TestKind::Trap),
        Phase::Qemu(qemu::TestKind::Timer),
        Phase::Qemu(qemu::TestKind::Memory),
        Phase::Qemu(qemu::TestKind::Vm),
        Phase::Qemu(qemu::TestKind::Elf),
        Phase::Qemu(qemu::TestKind::UserEntry),
        Phase::Qemu(qemu::TestKind::UserTrap),
        Phase::Qemu(qemu::TestKind::UserSyscall),
        Phase::Qemu(qemu::TestKind::UserExit),
        Phase::Qemu(qemu::TestKind::KernelStack),
        Phase::Qemu(qemu::TestKind::Fdt),
        Phase::Qemu(qemu::TestKind::Heap),
        Phase::Qemu(qemu::TestKind::Virtio),
        Phase::Qemu(qemu::TestKind::Payload),
        Phase::Qemu(qemu::TestKind::PayloadArgs),
        Phase::Qemu(qemu::TestKind::PayloadStdin),
        Phase::Qemu(qemu::TestKind::File),
        Phase::Qemu(qemu::TestKind::FileFd),
        Phase::Qemu(qemu::TestKind::FileWrite),
        Phase::Qemu(qemu::TestKind::FileUnlink),
        Phase::Qemu(qemu::TestKind::FileSeek),
        Phase::Qemu(qemu::TestKind::FileRename),
        Phase::Qemu(qemu::TestKind::FileMkdir),
        Phase::Qemu(qemu::TestKind::FileSpawn),
        Phase::Qemu(qemu::TestKind::FileWaitpid),
        Phase::Qemu(qemu::TestKind::FileStat),
        Phase::Qemu(qemu::TestKind::FileReaddir),
        Phase::Qemu(qemu::TestKind::FileExec),
        Phase::Qemu(qemu::TestKind::FileFdinherit),
        Phase::Qemu(qemu::TestKind::FilePipe),
        Phase::Qemu(qemu::TestKind::UserHeap),
        Phase::Qemu(qemu::TestKind::UserSleep),
        Phase::Qemu(qemu::TestKind::UserDup),
        Phase::Qemu(qemu::TestKind::SpawnArgs),
        Phase::Qemu(qemu::TestKind::UserShell),
        Phase::Qemu(qemu::TestKind::Sched),
        Phase::Qemu(qemu::TestKind::SchedIo),
        Phase::Qemu(qemu::TestKind::SchedIoPartial),
        Phase::Qemu(qemu::TestKind::IrqUart),
        Phase::Qemu(qemu::TestKind::IrqBlk),
        Phase::Qemu(qemu::TestKind::NetArp),
        Phase::Qemu(qemu::TestKind::NetPing),
        Phase::Qemu(qemu::TestKind::NetUdp),
        Phase::Qemu(qemu::TestKind::NetSock),
        Phase::Qemu(qemu::TestKind::ProcFault),
        Phase::Qemu(qemu::TestKind::ProcKill),
        Phase::Qemu(qemu::TestKind::StackBudget),
        Phase::Qemu(qemu::TestKind::Shell),
        Phase::Qemu(qemu::TestKind::SmpBoot),
        Phase::Qemu(qemu::TestKind::SmpTimer),
        Phase::Qemu(qemu::TestKind::SmpIpi),
        Phase::Qemu(qemu::TestKind::SmpIrq),
        Phase::Qemu(qemu::TestKind::SmpHeap),
        Phase::Qemu(qemu::TestKind::SmpSched),
        Phase::Qemu(qemu::TestKind::SmpWake),
        Phase::Qemu(qemu::TestKind::SmpStack),
        Phase::Qemu(qemu::TestKind::SmpKill),
        Phase::Qemu(qemu::TestKind::SmpFour),
        Phase::QemuAllOnTwoHarts,
    ]
}

fn run_phases<E>(
    phases: &[Phase],
    output: &mut impl Write,
    mut action: impl FnMut(Phase) -> Result<String, E>,
) -> Result<(), E> {
    let all_started = Instant::now();
    for (index, phase) in phases.iter().copied().enumerate() {
        let number = index + 1;
        let _ = writeln!(output, "[{number}/{}] {}", phases.len(), phase.command());
        let started = Instant::now();
        match action(phase) {
            Ok(transcript) => {
                if !transcript.is_empty() {
                    let _ = write!(output, "{transcript}");
                    if !transcript.ends_with('\n') {
                        let _ = writeln!(output);
                    }
                }
                let _ = writeln!(
                    output,
                    "phase {number}/{} passed (elapsed: {:.3}s)",
                    phases.len(),
                    started.elapsed().as_secs_f64()
                );
            }
            Err(error) => {
                let _ = writeln!(
                    output,
                    "phase {number}/{} failed (elapsed: {:.3}s)",
                    phases.len(),
                    started.elapsed().as_secs_f64()
                );
                let _ = writeln!(
                    output,
                    "summary: FAILED at phase {number}/{}; {index} passed, 1 failed (elapsed: {:.3}s)",
                    phases.len(),
                    all_started.elapsed().as_secs_f64()
                );
                return Err(error);
            }
        }
    }
    let _ = writeln!(
        output,
        "summary: PASSED all {} phases (elapsed: {:.3}s)",
        phases.len(),
        all_started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn execute_phase(phase: Phase) -> Result<String, XtaskError> {
    if let Some(args) = phase.cargo_args() {
        if phase == Phase::BuildKernelRv32 {
            // 環境のCARGO_TARGET_DIRにより古いELFを読むことを防ぐ。
            let target = workspace_root().join("target");
            let target_text = target.to_string_lossy();
            let mut build_args = args.to_vec();
            build_args.extend(["--target-dir", &target_text]);
            let mut transcript = cargo::run(&build_args).map_err(XtaskError::Cargo)?;
            transcript.push_str(
                &imem::report(&target.join("riscv32im-unknown-none-elf/release/minios-kernel"))
                    .map_err(XtaskError::Imem)?,
            );
            return Ok(transcript);
        }
        return cargo::run(args).map_err(XtaskError::Cargo);
    }
    let workspace = workspace_root();
    match phase {
        Phase::DocsLinks => {
            docs::check_local_links(&workspace)?;
            return Ok(String::new());
        }
        Phase::DocsGuideStructure => {
            docs::check_guide_structure(&workspace)?;
            let commands: Vec<String> = check_phases().into_iter().map(Phase::command).collect();
            docs::check_harness_example(&workspace, &commands)?;
            docs::check_hand_written_phase_counts(&workspace)?;
            return Ok(String::new());
        }
        Phase::DocsPublicationFiles => {
            docs::check_publication_files(&workspace)?;
            return Ok(String::new());
        }
        _ => {}
    }
    match phase {
        Phase::Qemu(kind) => qemu::run_test(kind, 1, kind.deadline()).map_err(XtaskError::Qemu),
        Phase::QemuOnHarts(kind, harts) => {
            qemu::run_test(kind, harts, kind.deadline()).map_err(XtaskError::Qemu)
        }
        Phase::QemuAllOnTwoHarts => run_on_two_harts(&two_hart_kinds(), |kind| {
            qemu::run_test(kind, 2, kind.deadline())
        }),
        _ => unreachable!("non-QEMU phases returned above"),
    }
}

/// `kinds`を順に2 hartで実行し、各testの結果を1行ずつ返す。OpenSBIが
/// kernelを起動したhartも出し、hart 1からの起動を通った検査が分かるようにする。
/// 最初の失敗で止まり、どのtestが2 hartで失敗したかをerrorに含める。
fn run_on_two_harts(
    kinds: &[qemu::TestKind],
    mut run: impl FnMut(qemu::TestKind) -> Result<String, qemu::QemuError>,
) -> Result<String, XtaskError> {
    use std::fmt::Write as _;
    let mut transcript = String::new();
    for &kind in kinds {
        let test = Phase::QemuOnHarts(kind, 2).command();
        let started = Instant::now();
        let output = run(kind).map_err(|error| XtaskError::OnTwoHarts {
            test: test.clone(),
            error,
        })?;
        let _ = writeln!(
            transcript,
            "{test}: passed (boot hart {}, elapsed: {:.3}s)",
            qemu::boot_hart(&output).unwrap_or("unknown"),
            started.elapsed().as_secs_f64()
        );
    }
    Ok(transcript)
}

fn run_phase_plan(phases: &[Phase]) -> Result<(), XtaskError> {
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    run_phases(phases, &mut output, execute_phase)
}

fn phase_plan_for(command: &Command) -> Option<Vec<Phase>> {
    match command {
        Command::Test(request) => Some(test_plan(request)),
        Command::Check => Some(check_phases()),
        Command::Setup
        | Command::Build
        | Command::Run
        | Command::Sh(_)
        | Command::Bundle(_)
        | Command::Fuzz(_) => None,
    }
}

/// `cargo xtask test`の計画。test名の段階を選び、2 hart以上なら`smp-*`以外の
/// QEMU testをそのhart数の段階へ置き換えてから、全体を`repeat`回並べる。
fn test_plan(request: &TestRequest) -> Vec<Phase> {
    let phases = match test_kind(request.filter) {
        Some(kind) => vec![Phase::Qemu(kind)],
        None => test_phases(),
    };
    let phases = if request.harts >= 2 {
        on_harts(phases, request.harts)
    } else {
        phases
    };
    phases.repeat(request.repeat)
}

/// test名が選ぶQEMU test。`all`は一つに決まらないため`None`である。
fn test_kind(filter: TestFilter) -> Option<qemu::TestKind> {
    use qemu::TestKind as Kind;
    Some(match filter {
        TestFilter::All => return None,
        TestFilter::Boot => Kind::Boot,
        TestFilter::Trap => Kind::Trap,
        TestFilter::Timer => Kind::Timer,
        TestFilter::Memory => Kind::Memory,
        TestFilter::Vm => Kind::Vm,
        TestFilter::Elf => Kind::Elf,
        TestFilter::UserEntry => Kind::UserEntry,
        TestFilter::UserTrap => Kind::UserTrap,
        TestFilter::UserSyscall => Kind::UserSyscall,
        TestFilter::UserExit => Kind::UserExit,
        TestFilter::KernelStack => Kind::KernelStack,
        TestFilter::Fdt => Kind::Fdt,
        TestFilter::Heap => Kind::Heap,
        TestFilter::Virtio => Kind::Virtio,
        TestFilter::Payload => Kind::Payload,
        TestFilter::PayloadArgs => Kind::PayloadArgs,
        TestFilter::PayloadStdin => Kind::PayloadStdin,
        TestFilter::File => Kind::File,
        TestFilter::FileFd => Kind::FileFd,
        TestFilter::FileWrite => Kind::FileWrite,
        TestFilter::FileUnlink => Kind::FileUnlink,
        TestFilter::FileSeek => Kind::FileSeek,
        TestFilter::FileRename => Kind::FileRename,
        TestFilter::FileMkdir => Kind::FileMkdir,
        TestFilter::FileSpawn => Kind::FileSpawn,
        TestFilter::FileWaitpid => Kind::FileWaitpid,
        TestFilter::FileStat => Kind::FileStat,
        TestFilter::FileReaddir => Kind::FileReaddir,
        TestFilter::FileExec => Kind::FileExec,
        TestFilter::FileFdinherit => Kind::FileFdinherit,
        TestFilter::FilePipe => Kind::FilePipe,
        TestFilter::UserHeap => Kind::UserHeap,
        TestFilter::UserSleep => Kind::UserSleep,
        TestFilter::UserDup => Kind::UserDup,
        TestFilter::SpawnArgs => Kind::SpawnArgs,
        TestFilter::UserShell => Kind::UserShell,
        TestFilter::Sched => Kind::Sched,
        TestFilter::SchedIo => Kind::SchedIo,
        TestFilter::SchedIoPartial => Kind::SchedIoPartial,
        TestFilter::IrqUart => Kind::IrqUart,
        TestFilter::IrqBlk => Kind::IrqBlk,
        TestFilter::NetArp => Kind::NetArp,
        TestFilter::NetPing => Kind::NetPing,
        TestFilter::NetUdp => Kind::NetUdp,
        TestFilter::NetSock => Kind::NetSock,
        TestFilter::ProcFault => Kind::ProcFault,
        TestFilter::ProcKill => Kind::ProcKill,
        TestFilter::StackBudget => Kind::StackBudget,
        TestFilter::Shell => Kind::Shell,
        TestFilter::SmpBoot => Kind::SmpBoot,
        TestFilter::SmpTimer => Kind::SmpTimer,
        TestFilter::SmpIpi => Kind::SmpIpi,
        TestFilter::SmpIrq => Kind::SmpIrq,
        TestFilter::SmpHeap => Kind::SmpHeap,
        TestFilter::SmpSched => Kind::SmpSched,
        TestFilter::SmpWake => Kind::SmpWake,
        TestFilter::SmpStack => Kind::SmpStack,
        TestFilter::SmpKill => Kind::SmpKill,
        TestFilter::SmpFour => Kind::SmpFour,
    })
}

pub fn run(command: Command) -> Result<(), XtaskError> {
    if let Some(phases) = phase_plan_for(&command) {
        return run_phase_plan(&phases);
    }
    match command {
        Command::Setup => tools::check_setup()?,
        Command::Build => {
            cargo::build_kernel(false)?;
        }
        Command::Run => qemu::run_kernel()?,
        Command::Sh(options) => qemu::run_user_shell(options.disk.as_deref(), options.harts)?,
        Command::Bundle(options) => {
            let request = bundle::BundleRequest {
                name: options.name,
                args: options.args,
                images: options.images,
                output: options.output,
            };
            let product = bundle::create_bundle_file(&request)?;
            println!(
                "wrote {} ({} bytes, name={}, args={}, images={}, sha256={})",
                product.path.display(),
                product.total_len,
                product.name,
                product.arguments,
                product.images,
                hex_digest(&product.digest),
            );
        }
        Command::Fuzz(options) => {
            let Some(target) = options.target.as_deref().and_then(fuzz::FuzzTarget::parse) else {
                return Err(XtaskError::Fuzz(fuzz::FuzzError::UnknownTarget(
                    options.target.unwrap_or_default(),
                )));
            };
            let workspace = workspace_root();
            let report = fuzz::run(&fuzz::FuzzConfig {
                target,
                seed: options.seed.unwrap_or(fuzz::DEFAULT_SEED),
                iters: options.iters.unwrap_or(fuzz::DEFAULT_ITERS),
                max_bytes: options.max_bytes.unwrap_or(fuzz::DEFAULT_MAX_BYTES),
                input_timeout: options
                    .input_timeout
                    .map(std::time::Duration::from_secs)
                    .unwrap_or(fuzz::DEFAULT_INPUT_TIMEOUT),
                time_limit: options.time_limit.map(std::time::Duration::from_secs),
                alloc_cap: options.alloc_cap.unwrap_or(fuzz::DEFAULT_ALLOC_CAP),
                corpus_dir: options
                    .corpus_dir
                    .unwrap_or_else(|| workspace.join("xtask/corpus")),
                output_dir: options
                    .output_dir
                    .unwrap_or_else(|| workspace.join("target/fuzz")),
                replay_input: options.input,
            })?;
            println!(
                "fuzz {}: {} inputs passed (seed {})",
                report.target.name(),
                report.iters_run,
                report.seed
            );
        }
        Command::Test(_) | Command::Check => {
            unreachable!("phase commands returned above")
        }
    }
    Ok(())
}

fn hex_digest(digest: &[u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(64);
    for byte in digest {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_all_orders_host_then_every_qemu_path() {
        assert_eq!(
            test_phases(),
            vec![
                Phase::KernelUnitTests,
                Phase::GuestUnitTests,
                Phase::XtaskUnitTests,
                Phase::Qemu(qemu::TestKind::Boot),
                Phase::Qemu(qemu::TestKind::Trap),
                Phase::Qemu(qemu::TestKind::Timer),
                Phase::Qemu(qemu::TestKind::Memory),
                Phase::Qemu(qemu::TestKind::Vm),
                Phase::Qemu(qemu::TestKind::Elf),
                Phase::Qemu(qemu::TestKind::UserEntry),
                Phase::Qemu(qemu::TestKind::UserTrap),
                Phase::Qemu(qemu::TestKind::UserSyscall),
                Phase::Qemu(qemu::TestKind::UserExit),
                Phase::Qemu(qemu::TestKind::KernelStack),
                Phase::Qemu(qemu::TestKind::Fdt),
                Phase::Qemu(qemu::TestKind::Heap),
                Phase::Qemu(qemu::TestKind::Virtio),
                Phase::Qemu(qemu::TestKind::Payload),
                Phase::Qemu(qemu::TestKind::PayloadArgs),
                Phase::Qemu(qemu::TestKind::PayloadStdin),
                Phase::Qemu(qemu::TestKind::File),
                Phase::Qemu(qemu::TestKind::FileFd),
                Phase::Qemu(qemu::TestKind::FileWrite),
                Phase::Qemu(qemu::TestKind::FileUnlink),
                Phase::Qemu(qemu::TestKind::FileSeek),
                Phase::Qemu(qemu::TestKind::FileRename),
                Phase::Qemu(qemu::TestKind::FileMkdir),
                Phase::Qemu(qemu::TestKind::FileSpawn),
                Phase::Qemu(qemu::TestKind::FileWaitpid),
                Phase::Qemu(qemu::TestKind::FileStat),
                Phase::Qemu(qemu::TestKind::FileReaddir),
                Phase::Qemu(qemu::TestKind::FileExec),
                Phase::Qemu(qemu::TestKind::FileFdinherit),
                Phase::Qemu(qemu::TestKind::FilePipe),
                Phase::Qemu(qemu::TestKind::UserHeap),
                Phase::Qemu(qemu::TestKind::UserSleep),
                Phase::Qemu(qemu::TestKind::UserDup),
                Phase::Qemu(qemu::TestKind::SpawnArgs),
                Phase::Qemu(qemu::TestKind::UserShell),
                Phase::Qemu(qemu::TestKind::Sched),
                Phase::Qemu(qemu::TestKind::SchedIo),
                Phase::Qemu(qemu::TestKind::SchedIoPartial),
                Phase::Qemu(qemu::TestKind::IrqUart),
                Phase::Qemu(qemu::TestKind::IrqBlk),
                Phase::Qemu(qemu::TestKind::NetArp),
                Phase::Qemu(qemu::TestKind::NetPing),
                Phase::Qemu(qemu::TestKind::NetUdp),
                Phase::Qemu(qemu::TestKind::NetSock),
                Phase::Qemu(qemu::TestKind::ProcFault),
                Phase::Qemu(qemu::TestKind::ProcKill),
                Phase::Qemu(qemu::TestKind::StackBudget),
                Phase::Qemu(qemu::TestKind::Shell),
                Phase::Qemu(qemu::TestKind::SmpBoot),
                Phase::Qemu(qemu::TestKind::SmpTimer),
                Phase::Qemu(qemu::TestKind::SmpIpi),
                Phase::Qemu(qemu::TestKind::SmpIrq),
                Phase::Qemu(qemu::TestKind::SmpHeap),
                Phase::Qemu(qemu::TestKind::SmpSched),
                Phase::Qemu(qemu::TestKind::SmpWake),
                Phase::Qemu(qemu::TestKind::SmpStack),
                Phase::Qemu(qemu::TestKind::SmpKill),
                Phase::Qemu(qemu::TestKind::SmpFour),
            ]
        );
    }

    #[test]
    fn public_test_all_command_connects_to_the_complete_test_plan() {
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::All))),
            Some(test_phases())
        );
    }

    #[test]
    fn phase_runner_prints_a_success_summary() {
        let phases = [Phase::Format, Phase::BuildKernel];
        let mut output = Vec::new();

        run_phases(&phases, &mut output, |_| Ok::<_, ()>(String::new()))
            .expect("all successful actions must pass");

        let output = String::from_utf8(output).expect("phase output must be UTF-8");
        assert!(output.contains("summary: PASSED all 2 phases (elapsed:"));
    }

    #[test]
    fn check_plan_orders_compiler_operations_then_host_and_qemu_tests() {
        let expected = vec![
            Phase::Format,
            Phase::DocsLinks,
            Phase::DocsGuideStructure,
            Phase::DocsPublicationFiles,
            Phase::ClippyXtask,
            Phase::ClippyAbi,
            Phase::ClippyGuest,
            Phase::ClippyKernelLib,
            Phase::ClippyKernelBin,
            Phase::ClippyKernelRv32Bin,
            Phase::BuildKernel,
            Phase::BuildKernelRv32,
            Phase::AbiUnitTests,
            Phase::KernelUnitTests,
            Phase::GuestUnitTests,
            Phase::XtaskUnitTests,
            Phase::Qemu(qemu::TestKind::Boot),
            Phase::Qemu(qemu::TestKind::Trap),
            Phase::Qemu(qemu::TestKind::Timer),
            Phase::Qemu(qemu::TestKind::Memory),
            Phase::Qemu(qemu::TestKind::Vm),
            Phase::Qemu(qemu::TestKind::Elf),
            Phase::Qemu(qemu::TestKind::UserEntry),
            Phase::Qemu(qemu::TestKind::UserTrap),
            Phase::Qemu(qemu::TestKind::UserSyscall),
            Phase::Qemu(qemu::TestKind::UserExit),
            Phase::Qemu(qemu::TestKind::KernelStack),
            Phase::Qemu(qemu::TestKind::Fdt),
            Phase::Qemu(qemu::TestKind::Heap),
            Phase::Qemu(qemu::TestKind::Virtio),
            Phase::Qemu(qemu::TestKind::Payload),
            Phase::Qemu(qemu::TestKind::PayloadArgs),
            Phase::Qemu(qemu::TestKind::PayloadStdin),
            Phase::Qemu(qemu::TestKind::File),
            Phase::Qemu(qemu::TestKind::FileFd),
            Phase::Qemu(qemu::TestKind::FileWrite),
            Phase::Qemu(qemu::TestKind::FileUnlink),
            Phase::Qemu(qemu::TestKind::FileSeek),
            Phase::Qemu(qemu::TestKind::FileRename),
            Phase::Qemu(qemu::TestKind::FileMkdir),
            Phase::Qemu(qemu::TestKind::FileSpawn),
            Phase::Qemu(qemu::TestKind::FileWaitpid),
            Phase::Qemu(qemu::TestKind::FileStat),
            Phase::Qemu(qemu::TestKind::FileReaddir),
            Phase::Qemu(qemu::TestKind::FileExec),
            Phase::Qemu(qemu::TestKind::FileFdinherit),
            Phase::Qemu(qemu::TestKind::FilePipe),
            Phase::Qemu(qemu::TestKind::UserHeap),
            Phase::Qemu(qemu::TestKind::UserSleep),
            Phase::Qemu(qemu::TestKind::UserDup),
            Phase::Qemu(qemu::TestKind::SpawnArgs),
            Phase::Qemu(qemu::TestKind::UserShell),
            Phase::Qemu(qemu::TestKind::Sched),
            Phase::Qemu(qemu::TestKind::SchedIo),
            Phase::Qemu(qemu::TestKind::SchedIoPartial),
            Phase::Qemu(qemu::TestKind::IrqUart),
            Phase::Qemu(qemu::TestKind::IrqBlk),
            Phase::Qemu(qemu::TestKind::NetArp),
            Phase::Qemu(qemu::TestKind::NetPing),
            Phase::Qemu(qemu::TestKind::NetUdp),
            Phase::Qemu(qemu::TestKind::NetSock),
            Phase::Qemu(qemu::TestKind::ProcFault),
            Phase::Qemu(qemu::TestKind::ProcKill),
            Phase::Qemu(qemu::TestKind::StackBudget),
            Phase::Qemu(qemu::TestKind::Shell),
            Phase::Qemu(qemu::TestKind::SmpBoot),
            Phase::Qemu(qemu::TestKind::SmpTimer),
            Phase::Qemu(qemu::TestKind::SmpIpi),
            Phase::Qemu(qemu::TestKind::SmpIrq),
            Phase::Qemu(qemu::TestKind::SmpHeap),
            Phase::Qemu(qemu::TestKind::SmpSched),
            Phase::Qemu(qemu::TestKind::SmpWake),
            Phase::Qemu(qemu::TestKind::SmpStack),
            Phase::Qemu(qemu::TestKind::SmpKill),
            Phase::Qemu(qemu::TestKind::SmpFour),
            Phase::QemuAllOnTwoHarts,
        ];
        assert_eq!(check_phases(), expected);
        assert_eq!(check_phases().len(), expected.len());

        let plan = check_phases();
        let position = |phase| {
            plan.iter()
                .position(|candidate| *candidate == phase)
                .expect("check plan must contain every expected phase")
        };
        assert!(position(Phase::ClippyAbi) < position(Phase::ClippyKernelLib));
        assert!(position(Phase::AbiUnitTests) < position(Phase::KernelUnitTests));
    }

    #[test]
    fn check_plan_verifies_the_neorv32_release_binary() {
        let commands: Vec<_> = check_phases().into_iter().map(Phase::command).collect();

        assert!(commands.iter().any(|command| {
            command.contains("clippy")
                && command.contains("--target riscv32im-unknown-none-elf")
                && command.contains("--release")
        }));
        assert!(commands.iter().any(|command| {
            command.starts_with("cargo build")
                && command.contains("--target riscv32im-unknown-none-elf")
                && command.contains("--release")
        }));
    }

    // Catches omitting a user-runtime acceptance phase, reordering the
    // user-runtime sequence, or printing a phase total that disagrees with
    // the plan that `cargo xtask check` actually runs.
    #[test]
    fn check_plan_runs_every_user_runtime_phase_after_host_tests() {
        let plan = check_phases();
        let host_tests_end = plan
            .iter()
            .position(|phase| *phase == Phase::XtaskUnitTests)
            .expect("check plan must run xtask host tests");
        let expected = [
            Phase::Qemu(qemu::TestKind::UserEntry),
            Phase::Qemu(qemu::TestKind::UserTrap),
            Phase::Qemu(qemu::TestKind::UserSyscall),
            Phase::Qemu(qemu::TestKind::UserExit),
            Phase::Qemu(qemu::TestKind::KernelStack),
            Phase::Qemu(qemu::TestKind::Fdt),
            Phase::Qemu(qemu::TestKind::Heap),
            Phase::Qemu(qemu::TestKind::Virtio),
            Phase::Qemu(qemu::TestKind::Payload),
            Phase::Qemu(qemu::TestKind::PayloadArgs),
            Phase::Qemu(qemu::TestKind::PayloadStdin),
            Phase::Qemu(qemu::TestKind::File),
            Phase::Qemu(qemu::TestKind::FileFd),
            Phase::Qemu(qemu::TestKind::FileWrite),
            Phase::Qemu(qemu::TestKind::FileUnlink),
            Phase::Qemu(qemu::TestKind::FileSeek),
            Phase::Qemu(qemu::TestKind::FileRename),
            Phase::Qemu(qemu::TestKind::FileMkdir),
            Phase::Qemu(qemu::TestKind::FileSpawn),
            Phase::Qemu(qemu::TestKind::FileWaitpid),
            Phase::Qemu(qemu::TestKind::FileStat),
            Phase::Qemu(qemu::TestKind::FileReaddir),
            Phase::Qemu(qemu::TestKind::FileExec),
            Phase::Qemu(qemu::TestKind::FileFdinherit),
            Phase::Qemu(qemu::TestKind::FilePipe),
            Phase::Qemu(qemu::TestKind::UserHeap),
            Phase::Qemu(qemu::TestKind::UserSleep),
            Phase::Qemu(qemu::TestKind::UserDup),
            Phase::Qemu(qemu::TestKind::SpawnArgs),
            Phase::Qemu(qemu::TestKind::UserShell),
            Phase::Qemu(qemu::TestKind::Sched),
            Phase::Qemu(qemu::TestKind::SchedIo),
            Phase::Qemu(qemu::TestKind::SchedIoPartial),
            Phase::Qemu(qemu::TestKind::IrqUart),
            Phase::Qemu(qemu::TestKind::IrqBlk),
            Phase::Qemu(qemu::TestKind::NetArp),
            Phase::Qemu(qemu::TestKind::NetPing),
            Phase::Qemu(qemu::TestKind::NetUdp),
            Phase::Qemu(qemu::TestKind::NetSock),
            Phase::Qemu(qemu::TestKind::ProcFault),
            Phase::Qemu(qemu::TestKind::ProcKill),
            Phase::Qemu(qemu::TestKind::StackBudget),
        ];

        assert_eq!(
            &plan[host_tests_end + 7..host_tests_end + 7 + expected.len()],
            expected
        );
        assert_eq!(plan.len(), 76);
    }

    // `check`の2 hart段階は、`check`が1 hartで通す全QEMU testのうち`smp-*`
    // 以外を同じ順に覆う。QEMU testを足したときの取りこぼしを捕まえる。
    #[test]
    fn check_reruns_every_single_hart_qemu_test_on_two_harts_last() {
        let plan = check_phases();
        let single_hart: Vec<_> = plan
            .iter()
            .filter_map(|phase| match phase {
                Phase::Qemu(kind) if kind.fixed_harts().is_none() => Some(*kind),
                _ => None,
            })
            .collect();
        assert_eq!(two_hart_kinds(), single_hart);
        assert_eq!(two_hart_kinds().len(), 49);
        assert_eq!(plan.last(), Some(&Phase::QemuAllOnTwoHarts));
        assert_eq!(
            Phase::QemuAllOnTwoHarts.command(),
            "QEMU tests on two harts"
        );
    }

    /// `filter`を`harts`個のhartで1回実行する要求。
    fn on_harts(filter: TestFilter, harts: usize) -> TestRequest {
        TestRequest {
            harts,
            ..TestRequest::new(filter)
        }
    }

    #[test]
    fn every_test_name_selects_its_own_qemu_test_in_plan_order() {
        let selected: Vec<qemu::TestKind> = cli::TEST_NAMES
            .iter()
            .filter(|(name, _)| *name != "all")
            .map(|&(name, filter)| {
                test_kind(filter).unwrap_or_else(|| panic!("{name} must select one QEMU test"))
            })
            .collect();
        let planned: Vec<qemu::TestKind> = test_phases()
            .into_iter()
            .filter_map(|phase| match phase {
                Phase::Qemu(kind) => Some(kind),
                _ => None,
            })
            .collect();
        assert_eq!(selected, planned);
        assert_eq!(test_kind(TestFilter::All), None);
    }

    #[test]
    fn repeat_runs_the_whole_plan_again_in_order() {
        let request = |filter, harts, repeat| {
            Command::Test(TestRequest {
                filter,
                harts,
                repeat,
            })
        };
        assert_eq!(
            phase_plan_for(&request(TestFilter::SmpKill, 1, 3)),
            Some(vec![Phase::Qemu(qemu::TestKind::SmpKill); 3])
        );
        assert_eq!(
            phase_plan_for(&request(TestFilter::NetUdp, 2, 2)),
            Some(vec![Phase::QemuOnHarts(qemu::TestKind::NetUdp, 2); 2])
        );
        let single = test_phases();
        let twice = phase_plan_for(&request(TestFilter::All, 1, 2)).expect("a phase command");
        assert_eq!(twice.len(), single.len() * 2);
        assert_eq!(twice[..single.len()], single[..]);
        assert_eq!(twice[single.len()..], single[..]);
    }

    // Catches `--smp N` running a plain QEMU test on a different hart count,
    // or moving an smp test off the hart count it was written for.
    #[test]
    fn smp_n_runs_the_same_plan_with_qemu_tests_on_n_harts() {
        for harts in 2..=cli::MAX_SMP_HARTS {
            let plan = phase_plan_for(&Command::Test(on_harts(TestFilter::All, harts)))
                .expect("test --smp N must be a phase command");
            let single = test_phases();
            assert_eq!(plan.len(), single.len());
            for (many, one) in plan.iter().zip(&single) {
                match one {
                    Phase::Qemu(kind) if kind.fixed_harts().is_none() => {
                        assert_eq!(*many, Phase::QemuOnHarts(*kind, harts));
                    }
                    // host testと、元からhart数の決まった`smp-*`はそのまま実行する。
                    _ => assert_eq!(many, one),
                }
            }
        }
        assert_eq!(
            phase_plan_for(&Command::Test(on_harts(TestFilter::NetUdp, 2))),
            Some(vec![Phase::QemuOnHarts(qemu::TestKind::NetUdp, 2)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(on_harts(TestFilter::SmpIpi, 2))),
            Some(vec![Phase::Qemu(qemu::TestKind::SmpIpi)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(on_harts(TestFilter::SmpFour, 1))),
            Some(vec![Phase::Qemu(qemu::TestKind::SmpFour)])
        );
        assert_eq!(
            Phase::QemuOnHarts(qemu::TestKind::NetUdp, 2).command(),
            "QEMU net-udp test on two harts"
        );
        assert_eq!(
            Phase::QemuOnHarts(qemu::TestKind::UserShell, 3).command(),
            "QEMU user-shell test on three harts"
        );
        assert_eq!(
            Phase::QemuOnHarts(qemu::TestKind::Sched, 4).command(),
            "QEMU sched test on four harts"
        );
    }

    #[test]
    fn two_hart_runs_report_the_boot_hart_and_stop_at_the_first_failure() {
        let banner = |hart: u8| format!("Boot HART ID              : {hart}\n[MINIOS_TEST] ok\n");
        let mut ran = Vec::new();
        let transcript =
            run_on_two_harts(&[qemu::TestKind::Boot, qemu::TestKind::Payload], |kind| {
                ran.push(kind);
                Ok(banner(if kind == qemu::TestKind::Boot { 0 } else { 1 }))
            })
            .expect("both runs pass");
        assert_eq!(ran, [qemu::TestKind::Boot, qemu::TestKind::Payload]);
        let lines: Vec<_> = transcript.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].starts_with("QEMU boot test on two harts: passed (boot hart 0, elapsed: "),
            "{transcript}"
        );
        assert!(
            lines[1].starts_with("QEMU payload test on two harts: passed (boot hart 1, elapsed: "),
            "{transcript}"
        );

        let mut ran = Vec::new();
        let error = run_on_two_harts(
            &[
                qemu::TestKind::Boot,
                qemu::TestKind::NetUdp,
                qemu::TestKind::Shell,
            ],
            |kind| {
                ran.push(kind);
                if kind == qemu::TestKind::NetUdp {
                    Err(qemu::QemuError::Failed {
                        command: "qemu-system-riscv64 -smp 2".to_owned(),
                        status: Some(1),
                        output: String::new(),
                    })
                } else {
                    Ok(banner(0))
                }
            },
        )
        .expect_err("the failing run stops the phase");
        assert_eq!(ran, [qemu::TestKind::Boot, qemu::TestKind::NetUdp]);
        assert!(
            error
                .to_string()
                .starts_with("QEMU net-udp test on two harts failed: "),
            "{error}"
        );
    }

    #[test]
    fn public_vm_and_elf_filters_connect_to_named_qemu_phases() {
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::Vm))),
            Some(vec![Phase::Qemu(qemu::TestKind::Vm)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::Elf))),
            Some(vec![Phase::Qemu(qemu::TestKind::Elf)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::UserEntry))),
            Some(vec![Phase::Qemu(qemu::TestKind::UserEntry)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::UserTrap))),
            Some(vec![Phase::Qemu(qemu::TestKind::UserTrap)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::UserSyscall))),
            Some(vec![Phase::Qemu(qemu::TestKind::UserSyscall)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::UserExit))),
            Some(vec![Phase::Qemu(qemu::TestKind::UserExit)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::KernelStack))),
            Some(vec![Phase::Qemu(qemu::TestKind::KernelStack)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::Payload))),
            Some(vec![Phase::Qemu(qemu::TestKind::Payload)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::PayloadArgs))),
            Some(vec![Phase::Qemu(qemu::TestKind::PayloadArgs)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::PayloadStdin))),
            Some(vec![Phase::Qemu(qemu::TestKind::PayloadStdin)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::Sched))),
            Some(vec![Phase::Qemu(qemu::TestKind::Sched)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::SchedIo))),
            Some(vec![Phase::Qemu(qemu::TestKind::SchedIo)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::SchedIoPartial))),
            Some(vec![Phase::Qemu(qemu::TestKind::SchedIoPartial)])
        );
        assert_eq!(
            phase_plan_for(&Command::Test(TestRequest::new(TestFilter::IrqUart))),
            Some(vec![Phase::Qemu(qemu::TestKind::IrqUart)])
        );
        assert_eq!(Phase::Qemu(qemu::TestKind::Vm).command(), "QEMU VM test");
        assert_eq!(Phase::Qemu(qemu::TestKind::Elf).command(), "QEMU ELF test");
        assert_eq!(
            Phase::Qemu(qemu::TestKind::UserEntry).command(),
            "QEMU user-entry test"
        );
        assert_eq!(
            Phase::Qemu(qemu::TestKind::UserTrap).command(),
            "QEMU user-trap test"
        );
        assert_eq!(
            Phase::Qemu(qemu::TestKind::UserSyscall).command(),
            "QEMU user-syscall test"
        );
        assert_eq!(
            Phase::Qemu(qemu::TestKind::UserExit).command(),
            "QEMU user-exit test"
        );
        assert_eq!(
            Phase::Qemu(qemu::TestKind::KernelStack).command(),
            "QEMU kernel-stack test"
        );
        assert_eq!(
            Phase::Qemu(qemu::TestKind::Payload).command(),
            "QEMU payload test"
        );
        assert_eq!(
            Phase::Qemu(qemu::TestKind::PayloadArgs).command(),
            "QEMU payload-args test"
        );
    }

    #[test]
    fn phase_runner_stops_at_first_failure_and_summarizes_it() {
        let phases = [Phase::Format, Phase::ClippyXtask, Phase::BuildKernel];
        let mut invoked = Vec::new();
        let mut output = Vec::new();

        let result = run_phases(&phases, &mut output, |phase| {
            invoked.push(phase);
            if phase == Phase::ClippyXtask {
                Err("clippy failed")
            } else {
                Ok(String::new())
            }
        });

        assert_eq!(result, Err("clippy failed"));
        assert_eq!(invoked, vec![Phase::Format, Phase::ClippyXtask]);
        let output = String::from_utf8(output).expect("phase output must be UTF-8");
        assert!(output.contains("[1/3] cargo fmt --all -- --check"));
        assert!(
            output.contains("[2/3] cargo clippy -p xtask --all-targets --locked -- -D warnings")
        );
        assert!(output.contains("elapsed:"));
        assert!(output.contains("summary: FAILED at phase 2/3; 1 passed, 1 failed"));
    }

    #[test]
    fn every_dependency_resolving_check_phase_is_locked() {
        let expected = [
            (Phase::Format, vec!["fmt", "--all", "--", "--check"]),
            (
                Phase::ClippyXtask,
                vec![
                    "clippy",
                    "-p",
                    "xtask",
                    "--all-targets",
                    "--locked",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            (
                Phase::ClippyAbi,
                vec![
                    "clippy",
                    "-p",
                    "minios-abi",
                    "--all-targets",
                    "--locked",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            (
                Phase::ClippyGuest,
                vec![
                    "clippy",
                    "-p",
                    "minios-guest",
                    "--target",
                    "riscv64gc-unknown-none-elf",
                    "--release",
                    "--locked",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            (
                Phase::ClippyKernelLib,
                vec![
                    "clippy",
                    "-p",
                    "minios-kernel",
                    "--lib",
                    "--tests",
                    "--locked",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            (
                Phase::ClippyKernelBin,
                vec![
                    "clippy",
                    "-p",
                    "minios-kernel",
                    "--bin",
                    "minios-kernel",
                    "--target",
                    "riscv64gc-unknown-none-elf",
                    "--locked",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            (
                Phase::BuildKernel,
                vec![
                    "build",
                    "-p",
                    "minios-kernel",
                    "--bin",
                    "minios-kernel",
                    "--target",
                    "riscv64gc-unknown-none-elf",
                    "--locked",
                ],
            ),
            (
                Phase::ClippyKernelRv32Bin,
                vec![
                    "clippy",
                    "-p",
                    "minios-kernel",
                    "--bin",
                    "minios-kernel",
                    "--target",
                    "riscv32im-unknown-none-elf",
                    "--release",
                    "--locked",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            (
                Phase::BuildKernelRv32,
                vec![
                    "build",
                    "-p",
                    "minios-kernel",
                    "--bin",
                    "minios-kernel",
                    "--target",
                    "riscv32im-unknown-none-elf",
                    "--release",
                    "--locked",
                ],
            ),
            (
                Phase::AbiUnitTests,
                vec!["test", "-p", "minios-abi", "--locked"],
            ),
            (
                Phase::KernelUnitTests,
                vec!["test", "-p", "minios-kernel", "--lib", "--locked"],
            ),
            (
                Phase::GuestUnitTests,
                vec!["test", "-p", "minios-guest", "--lib", "--locked"],
            ),
            (
                Phase::XtaskUnitTests,
                vec!["test", "-p", "xtask", "--locked"],
            ),
        ];

        for (phase, arguments) in expected {
            assert_eq!(phase.cargo_args(), Some(arguments.as_slice()));
        }
    }
}
