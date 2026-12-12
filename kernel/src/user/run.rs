//! user実行の所有権まとめとexit経路の回収。

use core::fmt;

use crate::{
    elf::LoadedImage,
    memory::frame::{FrameError, FrameSource, FrameStats, PAGE_SIZE, PhysFrame},
    user::syscall::ControlSink,
    vm::{AddressSpace, FrameStore, PhysPageNum, VirtPage, VmError},
};
use minios_abi::control::FrameKind;

/// user trap handler専用stackのpage数。直下のguard pageは含まない。
///
/// `cargo xtask`が使うdebug buildで、payloadのprocessを回収するときに
/// `KernelStack::high_water`で測った最大使用量は次のとおり（2026-12、`payload*`、
/// `file-*`、`user-*`、`spawn-args`、`sched*`、`irq-*`、`net-*`、`proc-*`）。
/// - `write`と`exit`だけのprocess：13,528 byte、socketの送受信は13,864 byte
/// - FAT32を通る`open`、`read`、`write`、`stat`：最大18,944 byte、`unlink`は
///   19,280 byte、`mkdir`は20,512 byte、`readdir`は23,328 byte、`exec`は
///   24,328 byte、`rename`は25,168 byte
/// - `spawn`：26,864 byte（`exec`と同じELFの読み込みを、childを組み立てる
///   frameの下で行うため）
///
/// 2026-10の`spawn`は32,096 byteで、32 KiBでは余裕が672 byteしかなかったため、
/// 64 KiBで約2倍を持たせた。その後37,856 byteまで深くなったが、1 KiBを超える
/// childの`Process`を`Box`に入れたまま返すようにして26,864 byteへ減り、
/// いまの余裕は約2.4倍である。
/// 溢れはguard pageのpage faultとして`kernel stack overflow`の診断で止まる。
/// 溢れる前に余裕が減ったことは、debug buildのpayloadがprocessの回収時に
/// `KernelStack::high_water`で測り、`KERNEL_STACK_BUDGET`と比べて知らせる。
pub const KERNEL_STACK_PAGES: usize = 16;

/// debug buildのpayloadが、回収したprocessのkernel trap stackに許す最大使用量。
/// stackの3/4（48 KiB）であり、超えたらguard pageへ届く前にpayloadを止める。
/// 深いsyscallを足して超えたら、`KERNEL_STACK_PAGES`を増やすか使用量を減らす。
pub const KERNEL_STACK_BUDGET: usize = KERNEL_STACK_PAGES * PAGE_SIZE / 4 * 3;

/// guard pageを含めて連続確保するframe数。
const KERNEL_STACK_FRAMES: usize = KERNEL_STACK_PAGES + 1;

/// `KernelStack::new`がstack部分を塗るbyte。回収時にこの模様のまま残った語を
/// 底から数えると、一度も使われなかった深さが分かる。
const KERNEL_STACK_PAINT: u8 = 0xa5;

const fn sv39_satp_bits(root: PhysPageNum) -> u64 {
    (8u64 << 60) | root.as_u64()
}

/// `address`が、上端`stack_top`のkernel stackの直下にあるguard page内か。
/// S-mode page faultの`stval`をstack溢れとして報告するかの判定に使う。
pub const fn kernel_stack_guard_contains(stack_top: usize, address: usize) -> bool {
    match stack_top.checked_sub(KERNEL_STACK_FRAMES * PAGE_SIZE) {
        Some(guard) => address >= guard && address - guard < PAGE_SIZE,
        None => false,
    }
}

/// `KernelStack::new`の失敗。確保したframeは返却済みである。
#[derive(Debug, PartialEq, Eq)]
pub enum KernelStackError<E> {
    /// guard pageを含む連続frameを確保できなかった。
    OutOfFrames,
    /// stackを模様で塗れなかった。
    Memory(E),
    /// address spaceからguard pageを外せなかった。
    Guard(VmError<E>),
}

/// 物理的に連続したkernel trap stackと、その直下のguard page。
///
/// 最下位のframeがguard pageであり、stackと一緒に所有するため生存中は
/// allocatorが他へ払い出さない。guard pageはこのstackで動くaddress spaceの
/// identity mappingから外すため、溢れたstoreは隣のframeを壊さずpage faultになる。
/// kernel自身のaddress spaceと他processのspaceには残るが、そこでこのstackが
/// 使われることはない。
#[derive(Debug)]
pub struct KernelStack {
    frames: [Option<PhysFrame>; KERNEL_STACK_FRAMES],
    guard: usize,
}

impl KernelStack {
    /// 連続frameを確保してstack部分を模様で塗り、guard pageを`space`から外す。
    /// 途中で失敗した場合は確保したframeをすべて返す。
    pub fn new<M: FrameStore>(
        allocator: &mut dyn FrameSource,
        memory: &mut M,
        space: &mut AddressSpace,
    ) -> Result<Self, KernelStackError<M::Error>> {
        let mut frames = [const { None }; KERNEL_STACK_FRAMES];
        if !allocator.allocate_contiguous(&mut frames) {
            return Err(KernelStackError::OutOfFrames);
        }
        let guard = frames[0]
            .as_ref()
            .expect("contiguous allocation fills every slot")
            .start();
        let mut stack = Self { frames, guard };
        if let Err(error) = stack.prepare(allocator, memory, space) {
            stack
                .release(allocator)
                .expect("newly allocated kernel stack frames remain owned during rollback");
            return Err(error);
        }
        Ok(stack)
    }

    fn prepare<M: FrameStore>(
        &self,
        allocator: &mut dyn FrameSource,
        memory: &mut M,
        space: &mut AddressSpace,
    ) -> Result<(), KernelStackError<M::Error>> {
        for frame in self.frames[1..].iter().flatten() {
            memory
                .fill_frame(frame.start(), KERNEL_STACK_PAINT)
                .map_err(KernelStackError::Memory)?;
        }
        self.hide_guard(allocator, space, memory)
            .map_err(KernelStackError::Guard)
    }

    /// guard pageのidentity mappingを`space`から外す。`exec`の新imageにも使う。
    /// guard pageがmegapageの中にあれば、`allocator`から確保したtableへ
    /// 分割してから外す。
    pub fn hide_guard<M: FrameStore>(
        &self,
        allocator: &mut dyn FrameSource,
        space: &mut AddressSpace,
        memory: &mut M,
    ) -> Result<(), VmError<M::Error>> {
        let page = VirtPage::from_start(self.guard as u64).map_err(VmError::Address)?;
        space.unmap_identity(allocator, memory, page).map(|_| ())
    }

    pub const fn guard_page(&self) -> usize {
        self.guard
    }

    pub const fn bottom(&self) -> usize {
        self.guard + PAGE_SIZE
    }

    pub const fn top(&self) -> usize {
        self.guard + KERNEL_STACK_FRAMES * PAGE_SIZE
    }

    /// これまでの最大使用量（byte）。`new`が塗った模様を底から走査し、
    /// 最初に書き換わった語から上端までを数える。回収（`release`）の前に呼ぶ。
    /// 模様と同じ値を書いた語は未使用に見えるが、その偶然は無視できる。
    pub fn high_water<M: FrameStore>(&self, memory: &M) -> Result<usize, M::Error> {
        let paint = u64::from_ne_bytes([KERNEL_STACK_PAINT; 8]);
        for frame in self.frames[1..].iter().flatten() {
            for index in 0..PAGE_SIZE / size_of::<u64>() {
                if memory.read_u64(frame.start(), index)? != paint {
                    return Ok(self.top() - (frame.start() + index * size_of::<u64>()));
                }
            }
        }
        Ok(0)
    }

    /// guard pageを含む全frameを返す。返せなかったframeは自身へ戻すため再試行できる。
    pub fn release(&mut self, allocator: &mut dyn FrameSource) -> Result<(), FrameError> {
        for slot in self.frames.iter_mut().rev() {
            let Some(frame) = slot.take() else {
                continue;
            };
            if let Err((error, frame)) = allocator.deallocate_recoverable(frame) {
                *slot = Some(frame);
                return Err(error);
            }
        }
        Ok(())
    }
}

/// `UserRun`構築中の失敗。
#[derive(Debug, PartialEq, Eq)]
pub enum RunBuildError<E> {
    /// imageと指定allocatorのprovenanceが一致しない。
    WrongAllocator,
    /// trap stackを構成する物理frameが不足した。
    OutOfFrames,
    /// trap stackを模様で塗れなかった。
    Memory(E),
    /// address spaceからtrap stackのguard pageを外せなかった。
    Guard(VmError<E>),
    /// 構築失敗後の所有frame回収に失敗した。
    Cleanup(FrameError),
}

/// `UserRun`構築失敗と、必要ならcallerへ返すretryable image。
pub struct RunBuildFailure<E> {
    error: RunBuildError<E>,
    image: Option<LoadedImage>,
}

impl<E> RunBuildFailure<E> {
    pub const fn error(&self) -> &RunBuildError<E> {
        &self.error
    }

    pub fn into_parts(self) -> (RunBuildError<E>, Option<LoadedImage>) {
        (self.error, self.image)
    }
}

impl<E: fmt::Debug> fmt::Debug for RunBuildFailure<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RunBuildFailure")
            .field("error", &self.error)
            .field("retains_image", &self.image.is_some())
            .finish()
    }
}

/// user実行の終了または回収時の失敗。
#[derive(Debug, PartialEq, Eq)]
pub enum RunError<E> {
    /// 回収済みのrunを再びarchitecture入口へ渡そうとした。
    AlreadyExecuted,
    /// Exit control frameをsinkへ渡せなかった。
    Sink(E),
    /// user imageまたはkernel trap stackを回収できなかった。
    Reclaim(FrameError),
    /// sinkと回収が両方失敗した。
    SinkAndReclaim { sink: E, reclaim: FrameError },
}

/// architecture固有のU-mode入口へ渡す、borrowを含まない実行値。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserLaunch {
    user_satp: u64,
    kernel_satp: u64,
    kernel_stack_top: usize,
}

impl UserLaunch {
    pub const fn user_satp(self) -> u64 {
        self.user_satp
    }

    pub const fn kernel_satp(self) -> u64 {
        self.kernel_satp
    }

    pub const fn kernel_stack_top(self) -> usize {
        self.kernel_stack_top
    }
}

/// architecture固有の実行窓がkernelへ戻した結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Exit(u32),
    Fatal,
}

/// resource回収まで完了した実行結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunCompletion {
    Exit(u32),
    Fatal,
}

/// 一回のuser実行にだけ属するresourceをまとめる。
///
/// `LoadedImage`はinactiveなELFとaddress spaceを所有し、`UserRun`は実行中だけ
/// 必要なkernel trap stack、allocator、frame memoryの排他的borrowを加える。
pub struct UserRun<'run, M: FrameStore> {
    image: Option<LoadedImage>,
    allocator: &'run mut dyn FrameSource,
    memory: &'run mut M,
    kernel_stack: KernelStack,
    user_satp: u64,
    kernel_satp: u64,
    executed: bool,
}

impl<M: FrameStore> fmt::Debug for UserRun<'_, M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UserRun")
            .field("kernel_stack", &self.kernel_stack)
            .field("user_satp", &self.user_satp)
            .field("kernel_satp", &self.kernel_satp)
            .finish_non_exhaustive()
    }
}

impl<'run, M: FrameStore> UserRun<'run, M> {
    /// inactive imageへ実行時resourceを加える。
    ///
    /// 途中で失敗した場合は、この関数がtrap stackとimageを両方回収する。
    pub fn new(
        mut image: LoadedImage,
        allocator: &'run mut dyn FrameSource,
        memory: &'run mut M,
        kernel_root: PhysPageNum,
    ) -> Result<Self, RunBuildFailure<M::Error>> {
        if image.allocator_id() != allocator.allocator_id() {
            return Err(RunBuildFailure {
                error: RunBuildError::WrongAllocator,
                image: Some(image),
            });
        }
        let user_root = PhysPageNum::from_start(image.address_space().root().as_u64())
            .expect("loaded image roots are page-aligned physical page numbers");
        let kernel_stack = match KernelStack::new(allocator, memory, image.address_space_mut()) {
            Ok(stack) => stack,
            Err(error) => {
                let error = match error {
                    KernelStackError::OutOfFrames => RunBuildError::OutOfFrames,
                    KernelStackError::Memory(error) => RunBuildError::Memory(error),
                    KernelStackError::Guard(error) => RunBuildError::Guard(error),
                };
                return Err(build_failure(image, allocator, error));
            }
        };

        Ok(Self {
            image: Some(image),
            allocator,
            memory,
            kernel_stack,
            user_satp: sv39_satp_bits(user_root),
            kernel_satp: sv39_satp_bits(kernel_root),
            executed: false,
        })
    }

    pub const fn address_space(&self) -> &AddressSpace {
        self.image
            .as_ref()
            .expect("live run retains its loaded image")
            .address_space()
    }

    pub const fn memory(&self) -> &M {
        self.memory
    }

    pub const fn user_satp(&self) -> u64 {
        self.user_satp
    }

    pub const fn kernel_satp(&self) -> u64 {
        self.kernel_satp
    }

    pub const fn kernel_stack_bottom(&self) -> usize {
        self.kernel_stack.bottom()
    }

    pub const fn kernel_stack_top(&self) -> usize {
        self.kernel_stack.top()
    }

    pub fn allocator_stats(&self) -> FrameStats {
        self.allocator.stats()
    }

    /// architecture固有の実行窓を一度呼び、kernelへ戻った後に必ず回収する。
    ///
    /// `enter`は`UserLaunch`を使ってU-modeへ移り、kernel satpとcaller stackを
    /// 復元してから`RunOutcome`を返さなければならない。FatalではExit frameを
    /// 送らず、Exitではframe送信成否にかかわらず同じ回収処理を実行する。
    pub fn execute<S, F>(
        &mut self,
        sink: &mut S,
        enter: F,
    ) -> Result<RunCompletion, RunError<S::Error>>
    where
        S: ControlSink,
        F: FnOnce(UserLaunch) -> RunOutcome,
    {
        if self.executed {
            return Err(RunError::AlreadyExecuted);
        }
        self.executed = true;
        let launch = UserLaunch {
            user_satp: self.user_satp,
            kernel_satp: self.kernel_satp,
            kernel_stack_top: self.kernel_stack_top(),
        };
        match enter(launch) {
            RunOutcome::Exit(code) => self.finish_exit(code, sink).map(RunCompletion::Exit),
            RunOutcome::Fatal => {
                self.reclaim().map_err(RunError::Reclaim)?;
                Ok(RunCompletion::Fatal)
            }
        }
    }

    /// Exit frameを一回送った後、送信成否にかかわらず全resourceを回収する。
    pub fn finish_exit<S: ControlSink>(
        &mut self,
        code: u32,
        sink: &mut S,
    ) -> Result<u32, RunError<S::Error>> {
        let sink_result = sink.frame(FrameKind::Exit, &code.to_le_bytes());
        let reclaim_result = self.reclaim();
        match (sink_result, reclaim_result) {
            (Ok(()), Ok(())) => Ok(code),
            (Err(error), Ok(())) => Err(RunError::Sink(error)),
            (Ok(()), Err(error)) => Err(RunError::Reclaim(error)),
            (Err(sink), Err(reclaim)) => Err(RunError::SinkAndReclaim { sink, reclaim }),
        }
    }

    /// user address spaceがactiveでない状態で全所有frameを回収する。
    ///
    /// 失敗した所有権はstruct内へ戻すため、呼び出し側は同じrunで再試行できる。
    pub fn reclaim(&mut self) -> Result<(), FrameError> {
        self.executed = true;
        self.kernel_stack.release(self.allocator)?;

        let Some(image) = self.image.take() else {
            return Ok(());
        };
        match image.destroy(self.allocator) {
            Ok(()) => Ok(()),
            Err(error) => {
                let (frame_error, image) = error.into_parts();
                self.image = Some(image);
                Err(frame_error)
            }
        }
    }
}

fn build_failure<E>(
    image: LoadedImage,
    allocator: &mut dyn FrameSource,
    primary: RunBuildError<E>,
) -> RunBuildFailure<E> {
    match image.destroy(allocator) {
        Ok(()) => RunBuildFailure {
            error: primary,
            image: None,
        },
        Err(error) => {
            let (frame_error, image) = error.into_parts();
            RunBuildFailure {
                error: RunBuildError::Cleanup(frame_error),
                image: Some(image),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::{boxed::Box, collections::BTreeMap, format, vec, vec::Vec};

    use super::{
        KERNEL_STACK_BUDGET, KERNEL_STACK_PAGES, KernelStack, RunBuildError, RunCompletion,
        RunError, RunOutcome, UserRun, kernel_stack_guard_contains,
    };
    use crate::{
        elf::{fixture::valid_riscv64_elf, load_image, load_image_with_kernel_mappings},
        memory::frame::{FrameAllocator, FrameStats, PAGE_SIZE},
        user::syscall::ControlSink,
        vm::{
            FrameStore, KernelMapping, PageFlags, PhysAddr, PhysPageNum, VirtAddr, VirtPage,
            VmError,
        },
    };
    use minios_abi::control::FrameKind;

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

        fn frame_mut(
            &mut self,
            frame_start: usize,
        ) -> Result<&mut [u8; PAGE_SIZE], TestStoreError> {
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

        fn fail_next_zero(&mut self) {
            self.fail_next_zero = true;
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

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SinkError {
        Injected,
    }

    #[derive(Default)]
    struct FakeSink {
        frames: Vec<(FrameKind, Vec<u8>)>,
        fail: bool,
    }

    impl ControlSink for FakeSink {
        type Error = SinkError;

        fn frame(&mut self, kind: FrameKind, payload: &[u8]) -> Result<(), Self::Error> {
            if self.fail {
                return Err(SinkError::Injected);
            }
            self.frames.push((kind, Vec::from(payload)));
            Ok(())
        }
    }

    const SYNTHETIC_KERNEL_ROOT: u64 = 0x1234_5000;

    struct RunFixture {
        frames: FrameAllocator<16>,
        memory: TestFrameStore,
    }

    impl RunFixture {
        // host testは実在しない物理frameを解参照しない。所有権の帳簿とsatp値
        // だけを検査するため、kernel rootは合成値でよい。
        fn new() -> Self {
            let mut frames = unsafe { FrameAllocator::<16>::new(0x1000, 0x181_000) }.unwrap();
            let memory = TestFrameStore::default();
            // bitmapの先頭を汚し、stack確保が先頭以外から始めても連続性の
            // 検査が成立することを確かめる。
            frames.allocate();
            frames.allocate();
            Self { frames, memory }
        }

        fn baseline(&self) -> FrameStats {
            self.frames.stats()
        }

        fn loaded_image_frame_count() -> usize {
            let mut fixture = Self::new();
            let before = fixture.frames.stats().allocated;
            let bytes = valid_riscv64_elf();
            let image = load_image(&bytes, &mut fixture.frames, &mut fixture.memory)
                .unwrap_or_else(|error| panic!("fixture image must load: {error:?}"));
            let count = fixture.frames.stats().allocated - before;
            image
                .destroy(&mut fixture.frames)
                .unwrap_or_else(|error| panic!("fixture image must be reclaimable: {error:?}"));

            count
        }

        fn build_run(&mut self) -> UserRun<'_, TestFrameStore> {
            let bytes = valid_riscv64_elf();
            let image = load_image(&bytes, &mut self.frames, &mut self.memory)
                .unwrap_or_else(|error| panic!("fixture image must load: {error:?}"));
            let kernel_root =
                PhysPageNum::from_start(SYNTHETIC_KERNEL_ROOT).expect("kernel root is valid");
            UserRun::new(image, &mut self.frames, &mut self.memory, kernel_root)
                .unwrap_or_else(|error| panic!("fixture run must build: {error:?}"))
        }

        fn run_exit(&mut self, code: u32) -> Result<u32, RunError<SinkError>> {
            let mut run = self.build_run();
            run.finish_exit(code, &mut FakeSink::default())
        }
    }

    // Catches leaking the fixture's page tables, user pages, stack pages, or
    // the freshly installed kernel trap stack after a successful exit.
    #[test]
    fn successful_exit_restores_allocator_and_storage() {
        let mut fixture = RunFixture::new();
        let before = fixture.baseline();
        let code = fixture.run_exit(42).unwrap();

        assert_eq!(code, 42);
        assert_eq!(fixture.frames.stats(), before);
    }

    // Catches dropping the exit code or sending a payload other than the
    // little-endian u32 exactly once.
    #[test]
    fn exit_delivers_one_frame_with_the_code_and_returns_it() {
        let mut fixture = RunFixture::new();
        let before = fixture.baseline();
        let mut sink = FakeSink::default();
        let mut run = fixture.build_run();
        let code = run.finish_exit(42, &mut sink).unwrap();

        assert_eq!(code, 42);
        assert_eq!(
            sink.frames,
            vec![(FrameKind::Exit, Vec::from(42_u32.to_le_bytes()))]
        );
        assert_eq!(fixture.frames.stats(), before);
    }

    // Catches skipping reclamation when the control sink rejects the Exit
    // frame: the allocator and storage must still return to the baseline.
    #[test]
    fn sink_failure_is_reported_and_still_reclaims_everything() {
        let mut fixture = RunFixture::new();
        let before = fixture.baseline();
        let mut sink = FakeSink {
            fail: true,
            ..FakeSink::default()
        };
        let mut run = fixture.build_run();
        let outcome = run.execute(&mut sink, |_| RunOutcome::Exit(42));

        assert_eq!(outcome, Err(RunError::Sink(SinkError::Injected)));
        assert!(sink.frames.is_empty());
        assert_eq!(fixture.frames.stats(), before);
    }

    // Catches leaking the run when execution reports a fatal user trap and no
    // Exit frame must be sent.
    #[test]
    fn fatal_execution_restores_the_baseline_without_any_frame() {
        let mut fixture = RunFixture::new();
        let before = fixture.baseline();
        let mut sink = FakeSink::default();
        let mut run = fixture.build_run();
        let completion = run.execute(&mut sink, |_| RunOutcome::Fatal).unwrap();

        assert_eq!(completion, RunCompletion::Fatal);
        assert!(sink.frames.is_empty());
        assert_eq!(fixture.frames.stats(), before);
    }

    // Catches launching again with the stale SATP and trap-stack addresses
    // left behind after the first execution reclaimed every owned frame.
    #[test]
    fn reclaimed_run_rejects_a_second_execution() {
        let mut fixture = RunFixture::new();
        let before = fixture.baseline();
        let mut sink = FakeSink::default();
        let mut run = fixture.build_run();

        assert_eq!(
            run.execute(&mut sink, |_| RunOutcome::Fatal),
            Ok(RunCompletion::Fatal)
        );
        let mut entered_again = false;
        let second = run.execute(&mut sink, |_| {
            entered_again = true;
            RunOutcome::Fatal
        });

        assert_eq!(second, Err(RunError::AlreadyExecuted));
        assert!(!entered_again);
        assert_eq!(fixture.frames.stats(), before);
    }

    // Catches explicitly reclaiming an inactive run and then launching with
    // the addresses of the page tables and trap stack that reclaim released.
    #[test]
    fn explicitly_reclaimed_run_cannot_be_executed() {
        let mut fixture = RunFixture::new();
        let before = fixture.baseline();
        let mut sink = FakeSink::default();
        let mut run = fixture.build_run();

        run.reclaim().unwrap();
        let mut entered = false;
        let outcome = run.execute(&mut sink, |_| {
            entered = true;
            RunOutcome::Fatal
        });

        assert_eq!(outcome, Err(RunError::AlreadyExecuted));
        assert!(!entered);
        assert_eq!(fixture.frames.stats(), before);
    }

    // Catches consuming the loaded image when no frame remains for the first
    // kernel stack page. Constructor failure must reclaim the image itself.
    #[test]
    fn stack_allocation_failure_reclaims_the_loaded_image() {
        let mut fixture = RunFixture::new();
        let before_load = fixture.frames.stats().allocated;
        let bytes = valid_riscv64_elf();
        let image = load_image(&bytes, &mut fixture.frames, &mut fixture.memory).unwrap();
        let image_frames = fixture.frames.stats().allocated - before_load;
        let mut held = Vec::new();
        while let Some(frame) = fixture.frames.allocate() {
            held.push(frame);
        }
        let allocated_when_full = fixture.frames.stats().allocated;
        let kernel_root = PhysPageNum::from_start(SYNTHETIC_KERNEL_ROOT).unwrap();

        let outcome = UserRun::new(image, &mut fixture.frames, &mut fixture.memory, kernel_root);

        assert_eq!(outcome.unwrap_err().error(), &RunBuildError::OutOfFrames);
        assert_eq!(
            fixture.frames.stats().allocated,
            allocated_when_full - image_frames
        );

        assert!(!held.is_empty());
    }

    // Catches leaking both the newly allocated stack frame and the loaded
    // image when painting the stack fails after allocation.
    #[test]
    fn stack_paint_failure_reclaims_the_stack_and_loaded_image() {
        let mut fixture = RunFixture::new();
        let before = fixture.baseline();
        let bytes = valid_riscv64_elf();
        let image = load_image(&bytes, &mut fixture.frames, &mut fixture.memory).unwrap();
        fixture.memory.fail_next_zero();
        let kernel_root = PhysPageNum::from_start(SYNTHETIC_KERNEL_ROOT).unwrap();

        let outcome = UserRun::new(image, &mut fixture.frames, &mut fixture.memory, kernel_root);

        assert_eq!(
            outcome.unwrap_err().error(),
            &RunBuildError::Memory(TestStoreError::InjectedZero)
        );
        assert_eq!(fixture.frames.stats(), before);
    }

    // Catches consuming a retryable image when the caller pairs it with a
    // different allocator instance. No stack allocation may start first.
    #[test]
    fn wrong_allocator_failure_returns_the_image_for_origin_retry() {
        let mut fixture = RunFixture::new();
        let before = fixture.baseline();
        let bytes = valid_riscv64_elf();
        let image = load_image(&bytes, &mut fixture.frames, &mut fixture.memory).unwrap();
        let loaded = fixture.frames.stats();
        let mut wrong_allocator = unsafe { FrameAllocator::<16>::new(0x1000, 0x181_000) }.unwrap();
        let wrong_before = wrong_allocator.stats();
        let kernel_root = PhysPageNum::from_start(SYNTHETIC_KERNEL_ROOT).unwrap();

        let failure = UserRun::new(
            image,
            &mut wrong_allocator,
            &mut fixture.memory,
            kernel_root,
        )
        .unwrap_err();
        assert_eq!(failure.error(), &RunBuildError::WrongAllocator);
        assert_eq!(fixture.frames.stats(), loaded);
        let (error, image) = failure.into_parts();
        assert_eq!(error, RunBuildError::WrongAllocator);
        image
            .expect("wrong allocator failure retains the image")
            .destroy(&mut fixture.frames)
            .unwrap();

        assert_eq!(wrong_allocator.stats(), wrong_before);
        assert_eq!(fixture.frames.stats(), before);
    }

    // Catches a trap stack that is not page-granular, not the configured page
    // count, or not charged to the allocator as owned kernel stack frames.
    #[test]
    fn the_run_owns_a_contiguous_kernel_trap_stack() {
        let mut fixture = RunFixture::new();
        let before = fixture.frames.stats().allocated;
        let image_frames = RunFixture::loaded_image_frame_count();
        let mut run = fixture.build_run();

        assert_eq!(
            run.allocator_stats().allocated,
            before + image_frames + KERNEL_STACK_PAGES + 1
        );
        let top = run.kernel_stack_top();
        assert_eq!(top % PAGE_SIZE, 0);
        assert_eq!(
            top - run.kernel_stack_bottom(),
            KERNEL_STACK_PAGES * PAGE_SIZE
        );

        run.reclaim().unwrap();
    }

    // Catches counting the paint as used, scanning from the top instead of the
    // bottom, skipping a word overwritten with zero, or measuring the depth
    // from the bottom instead of the top.
    #[test]
    fn high_water_counts_from_the_top_to_the_deepest_overwritten_word() {
        let mut fixture = RunFixture::new();
        let before = fixture.baseline();
        let mut image = load_image(
            &valid_riscv64_elf(),
            &mut fixture.frames,
            &mut fixture.memory,
        )
        .unwrap();
        let mut stack = KernelStack::new(
            &mut fixture.frames,
            &mut fixture.memory,
            image.address_space_mut(),
        )
        .unwrap();
        let top_page = stack.top() - PAGE_SIZE;
        let middle_page = stack.bottom() + 5 * PAGE_SIZE;

        assert_eq!(stack.high_water(&fixture.memory), Ok(0));
        fixture
            .memory
            .write_u64(top_page, PAGE_SIZE / 8 - 1, 0x1234)
            .unwrap();
        assert_eq!(stack.high_water(&fixture.memory), Ok(8));
        fixture.memory.write_u64(middle_page, 3, 0).unwrap();
        fixture.memory.write_u64(top_page, 0, 0x5678).unwrap();
        assert_eq!(
            stack.high_water(&fixture.memory),
            Ok(stack.top() - (middle_page + 3 * 8))
        );
        fixture
            .memory
            .write_u64(stack.bottom(), 0, u64::MAX)
            .unwrap();
        assert_eq!(
            stack.high_water(&fixture.memory),
            Ok(KERNEL_STACK_PAGES * PAGE_SIZE)
        );

        stack.release(&mut fixture.frames).unwrap();
        image.destroy(&mut fixture.frames).unwrap();
        assert_eq!(fixture.frames.stats(), before);
    }

    // Catches leaving the guard frame identity-mapped in the space the trap
    // stack runs in, unmapping a stack page instead, or a fault classifier
    // that does not match the page directly below the stack.
    #[test]
    fn the_guard_page_below_the_trap_stack_is_unmapped_in_the_user_space() {
        const RAM: core::ops::Range<usize> = 0x8000_0000..0x8018_0000;
        let mut frames = unsafe { FrameAllocator::<16>::new(RAM.start, RAM.end) }.unwrap();
        let mut memory = TestFrameStore::default();
        let identity = RAM.step_by(PAGE_SIZE).map(|address| {
            KernelMapping::new(
                VirtPage::from_start(address as u64).unwrap(),
                PhysAddr::try_new(address as u64).unwrap(),
                PageFlags::supervisor_rw(),
            )
        });
        let image = load_image_with_kernel_mappings(
            &valid_riscv64_elf(),
            &mut frames,
            &mut memory,
            identity,
        )
        .unwrap_or_else(|error| panic!("fixture image must load: {error:?}"));
        let kernel_root = PhysPageNum::from_start(SYNTHETIC_KERNEL_ROOT).unwrap();
        let mut run = UserRun::new(image, &mut frames, &mut memory, kernel_root)
            .unwrap_or_else(|error| panic!("fixture run must build: {error:?}"));
        let top = run.kernel_stack_top();
        let bottom = run.kernel_stack_bottom();
        let guard = bottom - PAGE_SIZE;
        let at = |address: usize| VirtAddr::try_new(address as u64).unwrap();

        assert_eq!(
            run.address_space().translate(run.memory(), at(guard)),
            Err(VmError::NotMapped)
        );
        for address in [bottom, top - PAGE_SIZE, guard - PAGE_SIZE] {
            let (physical, _) = run
                .address_space()
                .translate(run.memory(), at(address))
                .unwrap();
            assert_eq!(physical.as_u64(), address as u64);
        }
        assert!(kernel_stack_guard_contains(top, guard));
        assert!(kernel_stack_guard_contains(top, bottom - 8));
        assert!(!kernel_stack_guard_contains(top, bottom));
        assert!(!kernel_stack_guard_contains(top, guard - 1));
        assert!(!kernel_stack_guard_contains(0, 0));

        run.reclaim().unwrap();
    }

    // Catches duplicating the Sv39 encoding with a different MODE or PPN.
    #[test]
    fn kernel_satp_matches_the_csr_encoding() {
        let mut fixture = RunFixture::new();
        let run = fixture.build_run();

        assert_eq!(
            run.kernel_satp(),
            crate::arch::riscv64::csr::sv39_satp_bits(
                PhysPageNum::from_start(SYNTHETIC_KERNEL_ROOT).unwrap()
            )
        );
        assert_eq!(run.user_satp() & (0xf << 60), 8 << 60);
    }

    // Catches a budget that is not three quarters of the trap stack: the
    // debug payload compares each reclaimed stack's high-water mark with
    // it, so it must sit below the whole stack to trip before the guard.
    #[test]
    fn kernel_stack_budget_is_three_quarters_of_the_stack() {
        let stack = KERNEL_STACK_PAGES * PAGE_SIZE;

        assert_eq!(KERNEL_STACK_BUDGET * 4, stack * 3);
        assert!(KERNEL_STACK_BUDGET < stack);
    }

    // Catches the U-mode entry receiving values other than the run's own:
    // the launch handed to `enter` must carry the run's user and kernel
    // satp and the top of its trap stack.
    #[test]
    fn execute_hands_the_run_s_satps_and_stack_top_to_the_entry() {
        let mut fixture = RunFixture::new();
        let mut run = fixture.build_run();
        let expected = (run.user_satp(), run.kernel_satp(), run.kernel_stack_top());
        let mut launched = None;

        let completion = run.execute(&mut FakeSink::default(), |launch| {
            launched = Some((
                launch.user_satp(),
                launch.kernel_satp(),
                launch.kernel_stack_top(),
            ));
            RunOutcome::Fatal
        });

        assert_eq!(completion, Ok(RunCompletion::Fatal));
        assert_eq!(launched, Some(expected));
    }

    // Catches Debug forms that drop what a panic message needs: a failed
    // build must name its error and whether it kept the image, and a run
    // must show both satp values without dumping the image.
    #[test]
    fn debug_forms_show_the_error_the_kept_image_and_the_satps() {
        let mut fixture = RunFixture::new();
        let bytes = valid_riscv64_elf();
        let image = load_image(&bytes, &mut fixture.frames, &mut fixture.memory).unwrap();
        let mut wrong_allocator = unsafe { FrameAllocator::<16>::new(0x1000, 0x181_000) }.unwrap();
        let kernel_root = PhysPageNum::from_start(SYNTHETIC_KERNEL_ROOT).unwrap();
        let failure = UserRun::new(
            image,
            &mut wrong_allocator,
            &mut fixture.memory,
            kernel_root,
        )
        .unwrap_err();
        assert_eq!(
            format!("{failure:?}"),
            "RunBuildFailure { error: WrongAllocator, retains_image: true }"
        );
        let (_, image) = failure.into_parts();
        image
            .expect("wrong allocator failure retains the image")
            .destroy(&mut fixture.frames)
            .unwrap();

        let mut run = fixture.build_run();
        let text = format!("{run:?}");
        assert!(
            text.starts_with("UserRun { kernel_stack: KernelStack {"),
            "{text}"
        );
        let satps = format!(
            ", user_satp: {}, kernel_satp: {}, .. }}",
            run.user_satp(),
            run.kernel_satp()
        );
        assert!(text.ends_with(&satps), "{text}");
        run.reclaim().unwrap();
    }
}
