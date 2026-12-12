//! `Process`と`ProcessTable`のhost test。
//!
//! このfileは共有fixtureと、spawn・exec・reclaimによるprocess寿命のtestを持つ。
//! scheduling・wait・killは`table`、fd tableは`fd`、pipeは`pipe`へ分ける。

extern crate std;

use std::{boxed::Box, collections::BTreeMap, vec::Vec};

use super::*;
use crate::{
    elf::fixture::valid_riscv64_elf,
    memory::frame::{FrameAllocator, FrameStats, PAGE_SIZE},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestStoreError {
    MissingFrame,
    RangeOutOfBounds,
    InjectedZero,
}

#[derive(Default)]
struct TestFrameStore {
    frames: BTreeMap<usize, Box<[u8; PAGE_SIZE]>>,
    fail_next_zero: bool,
}

impl TestFrameStore {
    fn frame(&self, frame_start: usize) -> Result<&[u8; PAGE_SIZE], TestStoreError> {
        self.frames
            .get(&frame_start)
            .map(Box::as_ref)
            .ok_or(TestStoreError::MissingFrame)
    }

    fn frame_mut(&mut self, frame_start: usize) -> Result<&mut [u8; PAGE_SIZE], TestStoreError> {
        self.frames
            .get_mut(&frame_start)
            .map(Box::as_mut)
            .ok_or(TestStoreError::MissingFrame)
    }

    fn range(offset: usize, len: usize) -> Result<core::ops::Range<usize>, TestStoreError> {
        let end = offset
            .checked_add(len)
            .ok_or(TestStoreError::RangeOutOfBounds)?;
        if end > PAGE_SIZE {
            return Err(TestStoreError::RangeOutOfBounds);
        }
        Ok(offset..end)
    }
}

impl FrameStore for TestFrameStore {
    type Error = TestStoreError;

    fn zero_frame(&mut self, frame_start: usize) -> Result<(), Self::Error> {
        if self.fail_next_zero {
            self.fail_next_zero = false;
            return Err(TestStoreError::InjectedZero);
        }
        self.frames.insert(frame_start, Box::new([0; PAGE_SIZE]));
        Ok(())
    }

    fn read_u64(&self, frame_start: usize, index: usize) -> Result<u64, Self::Error> {
        if index >= PAGE_SIZE / 8 {
            return Err(TestStoreError::RangeOutOfBounds);
        }
        let offset = index * 8;
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&self.frame(frame_start)?[offset..offset + 8]);
        Ok(u64::from_le_bytes(bytes))
    }

    fn write_u64(
        &mut self,
        frame_start: usize,
        index: usize,
        value: u64,
    ) -> Result<(), Self::Error> {
        if index >= PAGE_SIZE / 8 {
            return Err(TestStoreError::RangeOutOfBounds);
        }
        let offset = index * 8;
        self.frame_mut(frame_start)?[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        Ok(())
    }

    fn copy_into(
        &mut self,
        frame_start: usize,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), Self::Error> {
        let range = Self::range(offset, bytes.len())?;
        self.frame_mut(frame_start)?[range].copy_from_slice(bytes);
        Ok(())
    }

    fn copy_out(
        &self,
        frame_start: usize,
        offset: usize,
        output: &mut [u8],
    ) -> Result<(), Self::Error> {
        let range = Self::range(offset, output.len())?;
        output.copy_from_slice(&self.frame(frame_start)?[range]);
        Ok(())
    }
}

/// 実在しない物理frameを解参照しないhost test用fixture。satp値と
/// 所有権の帳簿だけを検査する。
struct SpawnFixture {
    frames: FrameAllocator<16>,
    memory: TestFrameStore,
}

impl SpawnFixture {
    fn new() -> Self {
        let mut frames = unsafe { FrameAllocator::<16>::new(0x1000, 0x181_000) }.unwrap();
        // bitmapの先頭を汚し、連続stack確保が先頭以外でも検査できるようにする。
        frames.allocate();
        frames.allocate();
        Self {
            frames,
            memory: TestFrameStore::default(),
        }
    }

    fn baseline(&self) -> FrameStats {
        self.frames.stats()
    }

    fn spawn(&mut self, name: &'static str) -> Box<Process> {
        self.spawn_with_fds(name, FileFdTable::new())
    }

    fn spawn_with_fds(&mut self, name: &'static str, file_fds: FileFdTable) -> Box<Process> {
        let bytes = valid_riscv64_elf();
        Process::spawn(
            name,
            &bytes,
            &[],
            file_fds,
            &mut self.frames,
            &mut self.memory,
            core::iter::empty(),
        )
        .unwrap_or_else(|error| panic!("fixture process must spawn: {error:?}"))
    }
}

mod fd;
mod pipe;
mod table;

// Catches a spawn that loses ownership of the image, stack, or context:
// the process must hold an address space, a contiguous kernel stack,
// and an Sv39 user satp rooted at the image's table.
#[test]
fn spawn_owns_image_stack_and_context() {
    let mut fixture = SpawnFixture::new();
    let before = fixture.baseline();

    let process = fixture.spawn("proc-a");

    assert_eq!(process.name(), "proc-a");
    assert_eq!(process.kernel_stack_top() % PAGE_SIZE, 0);
    assert_eq!(process.user_satp() >> 60, 8);
    assert!(process.address_space().owned_frames() > 0);
    assert!(fixture.frames.stats().allocated > before.allocated);
}

// Catches a partial-allocation leak: when the kernel trap stack cannot be
// fully allocated, spawn must return every frame it took (image frames
// included) and leave the storage arena empty.
#[test]
fn spawn_failure_releases_everything() {
    // imageが占有するframe数を測り、それより2枚だけ多いarenaを用意すると、
    // guard page付きの連続stackを確保できず、imageの回収経路を踏む。
    let mut probe = SpawnFixture::new();
    let before = probe.baseline().allocated;
    let bytes = valid_riscv64_elf();
    let image = crate::elf::load_image(&bytes, &mut probe.frames, &mut probe.memory)
        .unwrap_or_else(|error| panic!("fixture image must load: {error:?}"));
    let image_frames = probe.frames.stats().allocated - before;
    image
        .destroy(&mut probe.frames)
        .unwrap_or_else(|error| panic!("fixture image must be reclaimable: {error:?}"));
    drop(probe);

    let mut frames =
        unsafe { FrameAllocator::<16>::new(0x1000, (image_frames + 2) * PAGE_SIZE).unwrap() };
    let mut memory = TestFrameStore::default();

    let bytes = valid_riscv64_elf();
    let failure = Process::spawn(
        "proc-b",
        &bytes,
        &[],
        FileFdTable::new(),
        &mut frames,
        &mut memory,
        core::iter::empty(),
    )
    .expect_err("starved allocator must fail spawn");

    assert_eq!(failure.error, SpawnError::OutOfFrames);
    assert!(failure.image.is_none());
    assert_eq!(frames.stats().allocated, 0);
}

// Catches reclaim dropping only part of a process: every owned frame must
// return to the allocator and the storage arena must be reusable.
#[test]
fn reclaim_releases_all_owned_frames() {
    let mut fixture = SpawnFixture::new();
    let before = fixture.baseline();
    let mut process = fixture.spawn("proc-c");

    process
        .reclaim(&mut fixture.frames)
        .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));

    assert_eq!(fixture.baseline(), before);
}

// Catches exec leaking or swapping before the new image is complete: a
// successful exec must keep pid and kernel stack, retire the old image
// without freeing it, and hand back a context that starts at the new
// entry on a fresh user stack whose break is back at the image end.
#[test]
fn exec_swaps_the_image_and_defers_the_old_one() {
    let mut fixture = SpawnFixture::new();
    let mut process = fixture.spawn("proc-exec");
    let old_satp = process.user_satp();
    let old_stack_top = process.kernel_stack_top();
    let allocated_before = fixture.frames.stats().allocated;
    // heap pageは旧imageと一緒にretireされ、destroyで返る。
    let heap_start = process
        .sbrk(0, &mut fixture.frames, &mut fixture.memory)
        .unwrap();
    process
        .sbrk(16, &mut fixture.frames, &mut fixture.memory)
        .unwrap();
    // exec前のbreakは確かに動いている。そうでないと下の比較が意味を持たない。
    assert_eq!(
        process.sbrk(0, &mut fixture.frames, &mut fixture.memory),
        Ok(heap_start + 16)
    );
    let bytes = valid_riscv64_elf();

    let context = process
        .exec(
            "proc-exec-2",
            &bytes,
            &[],
            &mut fixture.frames,
            &mut fixture.memory,
            core::iter::empty(),
        )
        .unwrap_or_else(|error| panic!("exec must succeed: {error:?}"));

    assert_eq!(process.name(), "proc-exec-2");
    // breakはimageに属するため、新imageは初期breakから始まる。
    assert_eq!(
        process.sbrk(0, &mut fixture.frames, &mut fixture.memory),
        Ok(heap_start)
    );
    assert_eq!(process.kernel_stack_top(), old_stack_top);
    assert_ne!(process.user_satp(), old_satp);
    assert_eq!(process.user_satp() >> 60, 8);
    assert_eq!(context.register(10), 1);
    assert_ne!(context.register(2), 0);
    // 旧imageはretiredへ退避され、まだallocatorへ返っていない。
    assert!(fixture.frames.stats().allocated > allocated_before);
    let retired = process
        .take_retired_image()
        .expect("exec must retire the old image");
    retired
        .destroy(&mut fixture.frames)
        .unwrap_or_else(|error| panic!("retired image must destroy: {error:?}"));
    assert!(process.take_retired_image().is_none());
    assert_eq!(fixture.frames.stats().allocated, allocated_before);
}

// Catches exec installing a new image that still identity-maps the guard
// page below the kept kernel stack, so an overflow during a later syscall
// would silently write into the guard frame again. The guard checked here
// must be the page directly below the stack bottom.
#[test]
fn spawn_and_exec_hide_the_kernel_stack_guard_page() {
    const RAM: core::ops::Range<usize> = 0x8000_0000..0x8018_0000;
    let identity = || {
        RAM.step_by(PAGE_SIZE).map(|address| {
            KernelMapping::new(
                crate::vm::VirtPage::from_start(address as u64).unwrap(),
                crate::vm::PhysAddr::try_new(address as u64).unwrap(),
                crate::vm::PageFlags::supervisor_rw(),
            )
        })
    };
    let mut frames = unsafe { FrameAllocator::<16>::new(RAM.start, RAM.end).unwrap() };
    let mut memory = TestFrameStore::default();
    let bytes = valid_riscv64_elf();
    let mut process = Process::spawn(
        "guard",
        &bytes,
        &[],
        FileFdTable::new(),
        &mut frames,
        &mut memory,
        identity(),
    )
    .unwrap_or_else(|error| panic!("fixture process must spawn: {error:?}"));
    let guard = process.kernel_stack.guard_page();
    assert_eq!(guard + PAGE_SIZE, process.kernel_stack.bottom());
    let guard_address = VirtAddr::try_new(guard as u64).unwrap();
    let bottom = VirtAddr::try_new(process.kernel_stack.bottom() as u64).unwrap();

    assert_eq!(
        process.address_space().translate(&memory, guard_address),
        Err(VmError::NotMapped)
    );
    process
        .exec("guard-2", &bytes, &[], &mut frames, &mut memory, identity())
        .unwrap_or_else(|error| panic!("exec must succeed: {error:?}"));
    assert_eq!(
        process.address_space().translate(&memory, guard_address),
        Err(VmError::NotMapped)
    );
    assert!(process.address_space().translate(&memory, bottom).is_ok());

    process.reclaim(&mut frames).unwrap();
    assert_eq!(frames.stats().allocated, 0);
}

// Catches exec touching the live image on a failed load: the process
// must keep its old image, satp, and name so the caller can continue.
#[test]
fn exec_failure_leaves_the_old_image_untouched() {
    let mut fixture = SpawnFixture::new();
    let mut process = fixture.spawn("proc-exec-bad");
    let old_satp = process.user_satp();
    let allocated_before = fixture.frames.stats().allocated;

    let failure = match process.exec(
        "never",
        b"not an elf",
        &[],
        &mut fixture.frames,
        &mut fixture.memory,
        core::iter::empty(),
    ) {
        Err(failure) => failure,
        Ok(_) => panic!("a non-ELF payload must fail exec"),
    };

    assert!(matches!(failure.error, SpawnError::Load(_)));
    assert_eq!(process.name(), "proc-exec-bad");
    assert_eq!(process.user_satp(), old_satp);
    assert!(process.take_retired_image().is_none());
    assert_eq!(fixture.frames.stats().allocated, allocated_before);
}

// Catches reclaim forgetting the retired image: frames from a replaced
// image must also return to the allocator when the process dies before
// the run loop drained the retired slot.
#[test]
fn reclaim_releases_the_retired_image_too() {
    let mut fixture = SpawnFixture::new();
    let before = fixture.baseline();
    let mut process = fixture.spawn("proc-exec-c");
    let bytes = valid_riscv64_elf();
    process
        .exec(
            "proc-exec-c2",
            &bytes,
            &[],
            &mut fixture.frames,
            &mut fixture.memory,
            core::iter::empty(),
        )
        .unwrap_or_else(|error| panic!("exec must succeed: {error:?}"));

    process
        .reclaim(&mut fixture.frames)
        .unwrap_or_else(|error| panic!("reclaim must succeed: {error:?}"));

    assert_eq!(fixture.baseline(), before);
}

// Catches a block that leaves the process runnable or reports the wrong
// wait: every block must take a runnable process out of the rotation into
// its own state, name only the pid or pipe it waits on, and wake must make
// it runnable again.
#[test]
fn each_block_records_its_own_wait_until_woken() {
    /// blockする操作、移った先の状態、`waiting_on`と`waiting_on_pipe`の値。
    type BlockCase = (fn(&mut Process), ProcessState, Option<usize>, Option<usize>);

    let mut fixture = SpawnFixture::new();
    let mut process = fixture.spawn("blocker");
    let cases: [BlockCase; 5] = [
        (
            Process::block_on_stdin,
            ProcessState::BlockedOnStdin,
            None,
            None,
        ),
        (Process::block_on_io, ProcessState::BlockedOnIo, None, None),
        (
            |process| process.block_on_pid(2),
            ProcessState::BlockedOnPid(2),
            Some(2),
            None,
        ),
        (
            |process| process.block_on_pipe(3),
            ProcessState::BlockedOnPipe(3),
            None,
            Some(3),
        ),
        (
            |process| process.block_until(9),
            ProcessState::BlockedUntil(9),
            None,
            None,
        ),
    ];

    assert_eq!(
        (process.waiting_on(), process.waiting_on_pipe()),
        (None, None)
    );
    for (block, state, pid, pipe) in cases {
        block(&mut process);
        assert_eq!(process.state, state);
        assert!(!process.is_runnable());
        assert_eq!(
            (process.waiting_on(), process.waiting_on_pipe()),
            (pid, pipe)
        );
        process.wake();
        assert!(process.is_runnable());
    }
}

// Catches cwd or on-CPU accessors that ignore their setters: a spawned
// process starts at the root (the empty FAT32 path) on no hart, and each
// accessor must report what its setter last stored, since spawn copies
// the cwd into the child and the kill path reads the on-CPU flag.
#[test]
fn cwd_and_on_cpu_report_what_their_setters_stored() {
    let mut fixture = SpawnFixture::new();
    let mut process = fixture.spawn("accessors");

    assert_eq!(process.cwd(), "");
    process.set_cwd(String::from("bin/tools"));
    assert_eq!(process.cwd(), "bin/tools");

    assert!(!process.is_on_cpu());
    process.set_on_cpu(true);
    assert!(process.is_on_cpu());
    process.set_on_cpu(false);
    assert!(!process.is_on_cpu());
}

// Catches the run loop entering with addresses that are not the
// process's own: the stack top must be the trap stack's, the context
// pointer must point at the process's saved context, and the high-water
// mark must count the words written below the top.
#[test]
fn trap_stack_and_context_accessors_point_into_the_process() {
    let mut fixture = SpawnFixture::new();
    let mut process = fixture.spawn("entry");

    assert_eq!(process.kernel_stack_top(), process.kernel_stack.top());
    let context = process.context_ptr();
    assert!(core::ptr::eq(context, &process.context));

    // 新しいstackは模様のままで、上端の語を書くと8 byte使ったことになる。
    assert_eq!(process.kernel_stack_high_water(&fixture.memory), Ok(0));
    fixture
        .memory
        .write_u64(
            process.kernel_stack_top() - PAGE_SIZE,
            PAGE_SIZE / 8 - 1,
            0x1234,
        )
        .unwrap();
    assert_eq!(process.kernel_stack_high_water(&fixture.memory), Ok(8));
}

// Catches Debug forms that drop what a panic message needs: a failed
// spawn must say whether it kept the image, and a process must show its
// name and satp without dumping its image.
#[test]
fn debug_forms_name_the_process_and_the_kept_image() {
    let mut fixture = SpawnFixture::new();
    let failure = Process::spawn(
        "not-elf",
        b"not an elf",
        &[],
        FileFdTable::new(),
        &mut fixture.frames,
        &mut fixture.memory,
        core::iter::empty(),
    )
    .expect_err("a non-ELF payload must fail spawn");
    assert_eq!(
        std::format!("{failure:?}"),
        "SpawnFailure { image_retained: false, .. }"
    );

    let process = fixture.spawn("shown");
    let text = std::format!("{process:?}");
    assert!(
        text.starts_with("Process { name: \"shown\", kernel_stack: KernelStack {"),
        "{text}"
    );
    let satp = std::format!(", user_satp: {}, .. }}", process.user_satp());
    assert!(text.ends_with(&satp), "{text}");
}
