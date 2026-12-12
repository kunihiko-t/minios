//! 複数processの所有権とround-robin選択。
//!
//! `UserRun` (一回限りの実行窓) とは別に、`Process`は再入可能な実行単位として
//! image・kernel trap stack・中断contextを所有する。allocatorやframe memoryへの
//! 参照は保持せず、各操作の呼び出し側が都度渡す。`ProcessTable`はheap-backedな
//! live process集合でround-robin選択を担う状態機械であり、host test可能にする。

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::pipe::{MAX_PIPES, PipeTable};
#[cfg(not(target_arch = "riscv32"))]
use crate::storage::fat32::FileDesc;
#[cfg(not(target_arch = "riscv32"))]
use crate::user::syscall::{ConsoleFd, FD_TABLE_LEN};
use crate::{
    elf::{ElfSource, LoadError, LoadedImage, load_image_with_kernel_mappings},
    memory::frame::{FrameError, FrameSource},
    user::{
        context::UserContext,
        run::{KernelStack, KernelStackError},
        stack::{InitialStackError, write_initial_argv},
    },
    vm::{AddressSpace, FrameStore, KernelMapping, PhysPageNum, VirtAddr, VmError},
};

/// 同時に生存できるprocess数。manifestの全imageを起動してもなお`spawn`の
/// 枠が残るよう、manifestが宣言できるimage数以上でなければならない。
pub const MAX_PROCS: usize = minios_abi::syscall::MAX_PROCESSES;

const _: () = assert!(MAX_PROCS >= minios_abi::manifest::IMAGE_MAX_COUNT);

/// `user.S`のtrap frame配置に合わせた、kernel stack topからcontext slotまでの
/// byte offset。context (34語=272 byte) とheader (144 byte) の合計416 byteであり、
/// `user.S`側の`sp - 416`と一致させること。
const TRAP_FRAME_BYTES: usize = 416;

/// `Process::spawn`が失敗した理由。
#[derive(Debug, PartialEq, Eq)]
pub enum SpawnError<E> {
    /// ELFの解析・mapping・user stack確保に失敗した。
    Load(LoadError<E>),
    /// guard pageを含むkernel trap stack用の連続frameを確保できなかった。
    OutOfFrames,
    /// stack frameのzero化でframe memoryが失敗した。
    Memory(E),
    /// user address spaceからtrap stackのguard pageを外せなかった。
    Guard(VmError<E>),
    /// argv blockの構築・書き込みに失敗した。
    Argv(InitialStackError<E>),
    /// 途中失敗後の回収自体が失敗した。`image`が`SpawnFailure`へ残る。
    Cleanup(FrameError),
}

/// `Process::spawn`の失敗結果。回収しきれなかったimageを保持し、呼び出し側が
/// `LoadedImage::destroy`を再試行できるようにする。
pub struct SpawnFailure<E> {
    pub error: SpawnError<E>,
    pub image: Option<LoadedImage>,
}

impl<E> fmt::Debug for SpawnFailure<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SpawnFailure")
            .field("image_retained", &self.image.is_some())
            .finish_non_exhaustive()
    }
}

/// processの実行可能状態。占有slotはすべて生きているprocessであり、
/// 終了したprocessは`take`でslotから除かれる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    /// 次のdispatchを受け付けられる。
    Runnable,
    /// `read`が入力待ちで中断した。stdinへbyteが届くと`Runnable`へ戻る。
    BlockedOnStdin,
    /// `waitpid`が対象processの終了待ちで中断した。対象が終了して
    /// `wake_on_exit`されると`Runnable`へ戻る。値は待つ対象のpid。
    BlockedOnPid(usize),
    /// pipeの`read`/`write`が条件待ちで中断した。同pipeへのdata
    /// 到着・端のclose・いずれかのprocessのexitで`Runnable`へ戻る。
    /// 値は待つ対象のpipe id。
    BlockedOnPipe(usize),
    /// file I/Oがdevice完了待ちで中断した。virtioのused-buffer割り込みで
    /// 起こされ、同じsyscallの再実行がin-flight requestの完了を回収する。
    BlockedOnIo,
    /// `sleep`が経過待ちで中断した。値は起床するtick番号で、run loopが
    /// `wake_sleepers`へ渡す現在tickがこれに達すると`Runnable`へ戻る。
    /// syscallは0を書いてecallの次へ進めてあるため、早く起こすと短い
    /// sleepになる。そのためstdin到着の`wake_all_blocked`では起こさない。
    BlockedUntil(u64),
    /// `kill`が終了を要求した。dispatchの対象にならず、run loopが
    /// `complete_process`で`EXIT_CODE_KILLED`を台帳へ記録しframeを回収する。
    /// 終端の状態であり、blockもwakeもここから別の状態へ戻さない。
    /// trap窓が`take`せずmarkだけを残すのは、対象を別のhartが実行中で
    /// あり得るためで、run loopは実行中でないprocessだけを回収する。
    Killed,
}

impl ProcessState {
    /// `procinfo`がguestへ返す`PROC_STATE_*`の値。
    pub const fn abi_code(self) -> u32 {
        use minios_abi::syscall::{
            PROC_STATE_IO, PROC_STATE_KILLED, PROC_STATE_PIPE, PROC_STATE_RUNNABLE,
            PROC_STATE_SLEEPING, PROC_STATE_STDIN, PROC_STATE_WAITING,
        };
        match self {
            Self::Runnable => PROC_STATE_RUNNABLE,
            Self::BlockedOnStdin => PROC_STATE_STDIN,
            Self::BlockedOnPid(_) => PROC_STATE_WAITING,
            Self::BlockedOnPipe(_) => PROC_STATE_PIPE,
            Self::BlockedOnIo => PROC_STATE_IO,
            Self::BlockedUntil(_) => PROC_STATE_SLEEPING,
            Self::Killed => PROC_STATE_KILLED,
        }
    }
}

/// `open`/`create`がprocessへ割り当てたfile descriptor 1個。
/// `desc`はFAT32の位置記述子、`offset`は次に読み書きするbyte位置、
/// `writable`は`create`由来のfdを示す。fdはread専用またはwrite専用で、
/// 両方は許さない。
#[cfg(not(target_arch = "riscv32"))]
#[derive(Debug, Clone, Copy)]
pub struct FileFd {
    desc: FileDesc,
    offset: u64,
    writable: bool,
}

#[cfg(not(target_arch = "riscv32"))]
impl FileFd {
    /// このfdが指すfileのFAT32位置記述子。
    pub const fn desc(&self) -> &FileDesc {
        &self.desc
    }

    /// `write_range`がsizeやfirst_clusterをwrite-backするための可変参照。
    pub fn desc_mut(&mut self) -> &mut FileDesc {
        &mut self.desc
    }

    /// 次に読み書きするbyte位置。
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// offsetを直接設定する。`lseek`が使う。
    pub fn set_offset(&mut self, offset: u64) {
        self.offset = offset;
    }

    /// 処理したbyte数だけoffsetを進める。`read`/`write`が使う。
    pub fn advance(&mut self, count: u64) {
        self.offset += count;
    }

    /// `create`由来で`write`を受理するfdかどうか。
    pub const fn writable(&self) -> bool {
        self.writable
    }
}

/// fd tableのslotの中身。file fdはFAT32位置記述子とoffsetを持ち、
/// pipe fdは`PipeTable`内のpipe idと方向だけを持つ（pipe本体は
/// `ProcessTable`が所有する）。console entryは向きだけを持つ。
#[cfg(not(target_arch = "riscv32"))]
#[derive(Debug, Clone, Copy)]
pub enum FdEntry {
    /// 新processのfd 0/1/2が最初に持つconsole entry。
    Console(ConsoleFd),
    /// `open`/`create`が割り当てたfile fd。
    File(FileFd),
    /// `pipe`が割り当てたpipe端。`write`は書き込み端を示す。
    Pipe { id: usize, write: bool },
}

#[cfg(not(target_arch = "riscv32"))]
impl FdEntry {
    /// file fdならその可変参照を返す。pipe端には`None`を返し、
    /// file専用の操作を呼び出し側へ委ねる。
    pub fn file_mut(&mut self) -> Option<&mut FileFd> {
        match self {
            Self::File(file) => Some(file),
            Self::Console(_) | Self::Pipe { .. } => None,
        }
    }

    /// pipe端ならそのpipe idを返す。close時のwake判定に使う。
    pub const fn pipe_id(&self) -> Option<usize> {
        match self {
            Self::Pipe { id, .. } => Some(*id),
            Self::Console(_) | Self::File(_) => None,
        }
    }

    /// console entryならその向きを返す。dispatchの経路選択に使う。
    pub const fn console(&self) -> Option<ConsoleFd> {
        match self {
            Self::Console(console) => Some(*console),
            Self::File(_) | Self::Pipe { .. } => None,
        }
    }
}

/// processごとのfile descriptor table。fd番号はslot indexそのもので、
/// fd 0/1/2もconsole entryを持つ普通のslotである。tableはprocess内に
/// 閉じるため他processのfdを構造的に参照できない。`spawn`はこのtableの
/// snapshotをchildへ渡すため、継承はcopyでありspawn後のoffsetやcloseは
/// 互いに影響しない。ただしpipe端はcopy先が同じpipe idを指すため
/// bufferは共有される。`dup2`も同じくslotのcopyである。
///
/// close-on-execの印はentryではなくslot（fd番号）側の属性で、`cloexec`の
/// bit `fd`が立ったslotは`spawn`のsnapshotへ写らず、`exec`の成功時に
/// 閉じられる。POSIXの`FD_CLOEXEC`と同じくfdごとの属性なので、`dup2`で
/// 複製した先のslotは印を持たない。
/// RV32はfdを持たないためZSTでコスト0にする。
#[cfg(not(target_arch = "riscv32"))]
#[derive(Debug, Clone, Copy)]
pub struct FileFdTable {
    slots: [Option<FdEntry>; FD_TABLE_LEN],
    /// close-on-execのslot集合。bit `fd`がslot `fd`に対応する。
    cloexec: u32,
}

// `cloexec`はslotごとに1 bitを使うため、fd tableは32 slotに収まる必要がある。
#[cfg(not(target_arch = "riscv32"))]
const _: () = assert!(FD_TABLE_LEN <= u32::BITS as usize);

#[cfg(target_arch = "riscv32")]
#[derive(Debug, Clone, Copy, Default)]
pub struct FileFdTable;

#[cfg(not(target_arch = "riscv32"))]
impl Default for FileFdTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(target_arch = "riscv32"))]
impl FileFdTable {
    /// 新processのfd table。fd 0/1/2がconsoleのstdin/stdout/stderrを指し、
    /// 残りは空である。manifestから起動する初期processに使う。
    pub const fn new() -> Self {
        let mut slots = [const { None }; FD_TABLE_LEN];
        slots[minios_abi::syscall::STDIN] = Some(FdEntry::Console(ConsoleFd::Stdin));
        slots[minios_abi::syscall::STDOUT] = Some(FdEntry::Console(ConsoleFd::Stdout));
        slots[minios_abi::syscall::STDERR] = Some(FdEntry::Console(ConsoleFd::Stderr));
        Self { slots, cloexec: 0 }
    }

    /// slot `fd`のclose-on-exec bit。範囲外のfdは呼び出し前に弾かれている。
    const fn cloexec_bit(fd: usize) -> u32 {
        1 << fd
    }

    fn fd_mut(&mut self, fd: usize) -> Option<&mut FdEntry> {
        self.slots.get_mut(fd)?.as_mut()
    }

    /// `fd`のslotを読む。closeする前にentryの種別をpeekするために使う。
    fn fd(&self, fd: usize) -> Option<&FdEntry> {
        self.slots.get(fd)?.as_ref()
    }

    /// `FIRST_FILE_FD`以上で最小の空きslotへ`entry`を置きfd番号を返す。
    /// fd 0/1/2が空いていても使わないため、`open`/`create`/`pipe`の
    /// 戻り値は常に`FIRST_FILE_FD`以上である。空きがなければ`EMFILE`。
    fn alloc_entry(&mut self, entry: FdEntry) -> Result<usize, isize> {
        let first = minios_abi::syscall::FIRST_FILE_FD;
        let fd = first
            + self.slots[first..]
                .iter()
                .position(Option::is_none)
                .ok_or(minios_abi::syscall::EMFILE)?;
        self.slots[fd] = Some(entry);
        self.cloexec &= !Self::cloexec_bit(fd);
        Ok(fd)
    }

    fn alloc_fd(&mut self, desc: FileDesc, writable: bool) -> Result<usize, isize> {
        self.alloc_entry(FdEntry::File(FileFd {
            desc,
            offset: 0,
            writable,
        }))
    }

    /// `id`のpipeの端を`write`方向で割り当てfd番号を返す。
    /// 空きslotがなければ`EMFILE`。
    fn alloc_pipe_fd(&mut self, id: usize, write: bool) -> Result<usize, isize> {
        self.alloc_entry(FdEntry::Pipe { id, write })
    }

    fn close_fd(&mut self, fd: usize) -> bool {
        let closed = self
            .slots
            .get_mut(fd)
            .is_some_and(|slot| slot.take().is_some());
        if closed {
            self.cloexec &= !Self::cloexec_bit(fd);
        }
        closed
    }

    /// `fd`がclose-on-execなら`true`。未割当か範囲外なら`EBADF`。
    fn cloexec(&self, fd: usize) -> Result<bool, isize> {
        self.fd(fd).ok_or(minios_abi::syscall::EBADF)?;
        Ok(self.cloexec & Self::cloexec_bit(fd) != 0)
    }

    /// `fd`のclose-on-exec印を`on`へ設定する。未割当か範囲外なら`EBADF`。
    fn set_cloexec(&mut self, fd: usize, on: bool) -> Result<(), isize> {
        self.fd(fd).ok_or(minios_abi::syscall::EBADF)?;
        if on {
            self.cloexec |= Self::cloexec_bit(fd);
        } else {
            self.cloexec &= !Self::cloexec_bit(fd);
        }
        Ok(())
    }

    /// `spawn`したchildへ渡すtable。close-on-execのslotを空にし、
    /// 残したslotの印も持たない（childの視点では普通のfdである）。
    fn inherited(&self) -> Self {
        let mut table = *self;
        table.close_on_exec();
        table
    }

    /// close-on-execのslotをすべて閉じ、閉じたentryを返す。`exec`の成功後に
    /// 呼ばれ、呼び出し側は返ったpipe端のwaiterを`close`と同じく起こす。
    fn close_on_exec(&mut self) -> [Option<FdEntry>; FD_TABLE_LEN] {
        let mut closed = [const { None }; FD_TABLE_LEN];
        for (fd, slot) in self.slots.iter_mut().enumerate() {
            if self.cloexec & Self::cloexec_bit(fd) != 0 {
                closed[fd] = slot.take();
            }
        }
        self.cloexec = 0;
        closed
    }

    /// `oldfd`のentryを`newfd`へcopyし、`newfd`に元々あったentryを返す。
    /// 呼び出し側は返ったentryがpipe端ならwaiterを起こす。`oldfd`が
    /// 未割当か、どちらかが範囲外なら`EBADF`。`oldfd == newfd`は何も
    /// 変えずに`None`を返す。
    // ponytail: file entryはoffsetごとcopyするため、POSIXと違いdup2後の
    // 2個のfdはoffsetを共有しない。共有するにはFileFdをprocess横断の
    // open file tableへ移し、slotはその参照を持つ形にする。
    fn dup2(&mut self, oldfd: usize, newfd: usize) -> Result<Option<FdEntry>, isize> {
        use minios_abi::syscall::EBADF;

        let entry = *self.fd(oldfd).ok_or(EBADF)?;
        let slot = self.slots.get_mut(newfd).ok_or(EBADF)?;
        if oldfd == newfd {
            return Ok(None);
        }
        let replaced = slot.replace(entry);
        // 複製先は新しいfdなので、POSIXと同じくclose-on-execを持たない。
        self.cloexec &= !Self::cloexec_bit(newfd);
        Ok(replaced)
    }

    /// `id`のpipeを指すこのtable内の端を`(read側, write側)`で数える。
    /// `ProcessTable`がpipeの生死を全process横断で派生するために使う。
    fn pipe_ends(&self, id: usize) -> (usize, usize) {
        let mut ends = (0, 0);
        for entry in self.slots.iter().flatten() {
            let &FdEntry::Pipe { id: end_id, write } = entry else {
                continue;
            };
            if end_id == id {
                if write {
                    ends.1 += 1;
                } else {
                    ends.0 += 1;
                }
            }
        }
        ends
    }

    /// `dir_location`が指すentryを開いているfdをすべて閉じる。
    /// `unlink`したfileのclusterは即座に解放されるため、残すと再利用
    /// されたslotやclusterを壊し得る。pipe端はdir entryを指さないため
    /// 対象外である。
    fn revoke_fd_at(&mut self, dir_cluster: u32, dir_index: u32) {
        for (fd, slot) in self.slots.iter_mut().enumerate() {
            if let Some(FdEntry::File(file)) = slot.as_mut()
                && file.desc.dir_location() == (dir_cluster, dir_index)
            {
                *slot = None;
                self.cloexec &= !Self::cloexec_bit(fd);
            }
        }
    }

    /// `dir_location`が指すentryを開いているfdを、長さ0のfileとして
    /// 扱わせる。`create`が既存fileを切り詰めるとcluster chainは解放される
    /// ため、古い`first_cluster`と`size`を残すと解放済みclusterを読み書き
    /// し得る。offsetは保つので、以後の`read`はEOFを返し、0を超えるoffset
    /// への`write`は穴あきとして拒否される。pipe端はdir entryを指さない
    /// ため対象外である。
    fn truncate_fd_at(&mut self, dir_cluster: u32, dir_index: u32) {
        for entry in self.slots.iter_mut().flatten() {
            if let FdEntry::File(file) = entry
                && file.desc.dir_location() == (dir_cluster, dir_index)
            {
                file.desc.truncate();
            }
        }
    }

    /// `(old_cluster, old_index)`を指すfdのwrite-back先を
    /// `(new_cluster, new_index)`へ書き換える。cross-directory moveで
    /// entryが別dirのslotへ移った際、開いているfile fdを追従させる。
    /// pipe端はdir entryを指さないため対象外である。
    fn relocate_fd_at(
        &mut self,
        old_cluster: u32,
        old_index: u32,
        new_cluster: u32,
        new_index: u32,
    ) {
        for entry in self.slots.iter_mut().flatten() {
            if let FdEntry::File(file) = entry
                && file.desc.dir_location() == (old_cluster, old_index)
            {
                file.desc.set_dir_location(new_cluster, new_index);
            }
        }
    }
}

#[cfg(target_arch = "riscv32")]
impl FileFdTable {
    /// 空のfd table。RV32ではfdを持たないため常にZSTを返す。
    pub const fn new() -> Self {
        Self
    }
}

/// 再入可能なuser process。image (user address spaceとその所有frame)、
/// 専用kernel trap stack、前回中断時の`UserContext`、file descriptor
/// tableを所有する。
///
/// allocator/frame memoryへの参照は保持しないため、生存中のprocess同士が
/// borrowを共有せず、tableが複数のprocessを同時に抱えられる。
/// `dispatch`中だけkernelが当該stackを使い、戻った時点でcontextをslotから
/// 回収する (`reload_context`)。fd tableはprocess dropとともに死ぬため、
/// 終了時の明示的なcloseは要らない。
/// `pid`は`ProcessTable::insert`が採番する。`usize::MAX`は未割当を示す。
pub struct Process {
    /// `spawn`と`exec`のたびにheapへ確保し、processのdropで解放する。
    /// 静的領域やleakした`String`を指させると、shellが繰り返す`spawn`で
    /// kernel heapが減り続ける。
    name: String,
    pid: usize,
    image: Option<LoadedImage>,
    /// `exec`で置き換えられた旧image。trap実行窓では旧callerのsatpが
    /// activeのままなため解放できず、run loopがkernel satpへ戻った直後に
    /// `take_retired_image`で取り出してdestroyする。
    retired_image: Option<LoadedImage>,
    kernel_stack: KernelStack,
    user_satp: u64,
    context: UserContext,
    state: ProcessState,
    /// いずれかのhartがこのprocessをdispatch中なら`true`。そのhartが
    /// kernel stackとcontextを使っているため、`pick_next`は選ばず、
    /// `take`は取り出さない。
    on_cpu: bool,
    file_fds: FileFdTable,
    /// 作業directory。FAT32 layerのpath（rootは空文字列）で持ち、
    /// `path::resolve`が相対pathの基準にする。`spawn`したchildは呼び出し側の
    /// cwdを引き継ぎ、`exec`は変えない。
    cwd: String,
}

impl fmt::Debug for Process {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Process")
            .field("name", &self.name)
            .field("kernel_stack", &self.kernel_stack)
            .field("user_satp", &self.user_satp)
            .finish_non_exhaustive()
    }
}

impl Process {
    /// ELFを独立したaddress spaceへ読み込み、kernel trap stackと初期contextを
    /// 組み立てる。途中失敗時は確保済みのresourceをすべて回収する。
    ///
    /// 所有権台帳はimage内のaddress spaceが所有するため専用arenaの受け渡しは
    /// 要らない。`kernel_mappings`はsupervisor専用の借用mappingとして
    /// 各user spaceへ複写される。
    pub fn spawn<M: FrameStore, I: IntoIterator<Item = KernelMapping>>(
        name: &str,
        elf: impl ElfSource,
        arguments: &[&str],
        file_fds: FileFdTable,
        allocator: &mut dyn FrameSource,
        memory: &mut M,
        kernel_mappings: I,
    ) -> Result<Self, SpawnFailure<M::Error>> {
        let mut image =
            match load_image_with_kernel_mappings(elf, allocator, memory, kernel_mappings) {
                Ok(image) => image,
                Err(error) => {
                    return Err(SpawnFailure {
                        error: SpawnError::Load(error),
                        image: None,
                    });
                }
            };

        let mut kernel_stack = match KernelStack::new(allocator, memory, image.address_space_mut())
        {
            Ok(stack) => stack,
            Err(error) => {
                let error = match error {
                    KernelStackError::OutOfFrames => SpawnError::OutOfFrames,
                    KernelStackError::Memory(error) => SpawnError::Memory(error),
                    KernelStackError::Guard(error) => SpawnError::Guard(error),
                };
                return Err(destroy_failure(image, allocator, error));
            }
        };

        let initial = match write_initial_argv(image.address_space(), memory, name, arguments) {
            Ok(initial) => initial,
            Err(error) => {
                // 確保直後のframeは所有したままなので返却は失敗しない。
                let _ = kernel_stack.release(allocator);
                return Err(destroy_failure(image, allocator, SpawnError::Argv(error)));
            }
        };

        let stack_pointer = VirtAddr::try_new(initial.stack_pointer as u64)
            .expect("initial user stack pointer is a canonical user address");
        let context = UserContext::with_arguments(
            image.entry(),
            stack_pointer,
            initial.argc,
            initial.argv_address,
        );
        let user_root = PhysPageNum::from_start(image.address_space().root().as_u64())
            .expect("loaded image roots are page-aligned physical page numbers");
        let user_satp = sv39_satp_bits(user_root);

        Ok(Self {
            name: String::from(name),
            cwd: String::new(),
            pid: usize::MAX,
            image: Some(image),
            retired_image: None,
            kernel_stack,
            user_satp,
            context,
            state: ProcessState::Runnable,
            on_cpu: false,
            file_fds,
        })
    }

    /// 呼び出しprocessのimageを`elf`で置き換える (`exec` syscall)。
    /// pid・kernel trap stack・fd tableは引き継ぎ、address spaceと
    /// 初期contextだけを新しくする。
    ///
    /// 新imageの構築をすべて終えてからswapするため、失敗時は旧imageに
    /// 触れずcallerはerrnoを受けて動き続ける。成功時は旧imageを
    /// `retired_image`へ退避し、新imageの初期contextを返す。
    /// 退避したimageはtrap実行窓ではまだ旧satpがactiveなため解放
    /// できず、run loopがkernel satpへ戻った直後に回収する。
    pub fn exec<M: FrameStore, I: IntoIterator<Item = KernelMapping>>(
        &mut self,
        name: &str,
        elf: impl ElfSource,
        arguments: &[&str],
        allocator: &mut dyn FrameSource,
        memory: &mut M,
        kernel_mappings: I,
    ) -> Result<UserContext, SpawnFailure<M::Error>> {
        let mut image =
            match load_image_with_kernel_mappings(elf, allocator, memory, kernel_mappings) {
                Ok(image) => image,
                Err(error) => {
                    return Err(SpawnFailure {
                        error: SpawnError::Load(error),
                        image: None,
                    });
                }
            };

        // kernel stackは既存を使い回すため、guard pageを新imageからも外す。
        // 失敗時の回収対象はimageだけである。
        if let Err(error) =
            self.kernel_stack
                .hide_guard(allocator, image.address_space_mut(), memory)
        {
            return Err(destroy_failure(image, allocator, SpawnError::Guard(error)));
        }
        let initial = match write_initial_argv(image.address_space(), memory, name, arguments) {
            Ok(initial) => initial,
            Err(error) => {
                return Err(destroy_failure(image, allocator, SpawnError::Argv(error)));
            }
        };

        let stack_pointer = VirtAddr::try_new(initial.stack_pointer as u64)
            .expect("initial user stack pointer is a canonical user address");
        let context = UserContext::with_arguments(
            image.entry(),
            stack_pointer,
            initial.argc,
            initial.argv_address,
        );
        let user_root = PhysPageNum::from_start(image.address_space().root().as_u64())
            .expect("loaded image roots are page-aligned physical page numbers");

        // ここ以降は失敗しない。旧imageはtrap実行窓では旧satp経由で
        // kernel textが動いているため、解放をrun loopへ遅延する。
        let old = self.image.replace(image);
        debug_assert!(self.retired_image.is_none());
        self.retired_image = old;
        self.user_satp = sv39_satp_bits(user_root);
        self.name = String::from(name);
        Ok(context)
    }

    /// `exec`で退避した旧imageを取り出す。run loopがkernel satpへ
    /// 戻った直後に呼んで解放する。退避がなければ`None`。
    pub fn take_retired_image(&mut self) -> Option<LoadedImage> {
        self.retired_image.take()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// 作業directory（FAT32 layerのpath、rootは空文字列）。
    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// 作業directoryを置き換える。`chdir`と`spawn`のcwd継承が呼ぶ。
    /// 存在とdirectoryであることの検査は呼び出し側が済ませる。
    pub fn set_cwd(&mut self, cwd: String) {
        self.cwd = cwd;
    }

    /// `ProcessTable::insert`が採番したpid。未insertなら`usize::MAX`。
    pub const fn pid(&self) -> usize {
        self.pid
    }

    /// stdin待ちへ移す。`dispatch`が`Blocked`を返した直後に呼ぶ。
    /// trap窓が先に`BlockedOnPid`（`waitpid`）や`BlockedOnPipe`（pipeの
    /// `read`/`write`）へ移した場合は、その状態を保持して遷移しない。
    pub fn block_on_stdin(&mut self) {
        if self.is_runnable() {
            self.state = ProcessState::BlockedOnStdin;
        }
    }

    /// file I/Oの完了待ちへ移す。storage errno写像が`WouldBlock`を
    /// `EAGAIN`へ変える直前に、trap窓から`block_current_on_io`経由で呼ぶ。
    /// `BlockedOnStdin`と同じく、同じecallの再試行が完了を回収する。
    pub fn block_on_io(&mut self) {
        self.transition(ProcessState::BlockedOnIo);
    }

    /// `waitpid`で`pid`の終了待ちへ移す。trap窓のtable経由でのみ呼ばれる。
    pub fn block_on_pid(&mut self, pid: usize) {
        self.transition(ProcessState::BlockedOnPid(pid));
    }

    /// `waitpid`で待っている対象pid。pid待ちでなければ`None`。
    pub const fn waiting_on(&self) -> Option<usize> {
        match self.state {
            ProcessState::BlockedOnPid(pid) => Some(pid),
            _ => None,
        }
    }

    /// pipeのread/writeで`id`のpipe待ちへ移す。table経由でのみ呼ばれ、
    /// callerがそのpipeの端を持つことはdispatch層が検証済みである。
    pub fn block_on_pipe(&mut self, id: usize) {
        self.transition(ProcessState::BlockedOnPipe(id));
    }

    /// pipe待ちの対象id。pipe待ちでなければ`None`。
    pub const fn waiting_on_pipe(&self) -> Option<usize> {
        match self.state {
            ProcessState::BlockedOnPipe(id) => Some(id),
            _ => None,
        }
    }

    /// `sleep`で`deadline` tickまでの経過待ちへ移す。trap窓からのみ呼ばれる。
    pub fn block_until(&mut self, deadline: u64) {
        self.transition(ProcessState::BlockedUntil(deadline));
    }

    /// `Killed`でなければ`next`へ移す。`Killed`は終端であり、別のprocessの
    /// `kill`が先に立てたmarkを、block・wakeの遷移が上書きして回収を
    /// 逃れさせないようにする。
    fn transition(&mut self, next: ProcessState) {
        if !self.is_killed() {
            self.state = next;
        }
    }

    /// `kill`の終了要求を記録する。どのblocked状態からも遷移でき、
    /// `Runnable`からの遷移はそのまま回収待ちとなる。二度目の`kill`は
    /// 状態が`Killed`のまま変わらないためidempotentである。
    /// trap窓のtable経由でのみ呼ばれる。
    pub fn mark_killed(&mut self) {
        self.state = ProcessState::Killed;
    }

    /// `kill`済みでrun loopの回収を待つなら`true`。dispatch対象外の
    /// 保証は`pick_next`が`is_runnable`だけを選ぶことに委ねる。
    pub const fn is_killed(&self) -> bool {
        matches!(self.state, ProcessState::Killed)
    }

    /// いずれかのhartがdispatch中なら`true`。
    pub const fn is_on_cpu(&self) -> bool {
        self.on_cpu
    }

    /// dispatchの直前に`true`、`ReturnToKernel`で戻った直後に`false`を書く。
    /// 立っている間は`pick_next`が選ばず、`take`が取り出さず、killされても
    /// run loopは回収を戻った後まで待つ。
    pub fn set_on_cpu(&mut self, on_cpu: bool) {
        self.on_cpu = on_cpu;
    }

    /// fd tableのsnapshot。`spawn`がchildの初期tableとして引き継ぐため
    /// trap窓から呼ばれる。copyなのでcaller側tableへの影響はない。
    /// close-on-execのslotはsnapshotへ写らない。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn file_fds_snapshot(&self) -> FileFdTable {
        self.file_fds.inherited()
    }

    /// RV32はfdを持たないため、空tableのcopyを返す。
    #[cfg(target_arch = "riscv32")]
    pub const fn file_fds_snapshot(&self) -> FileFdTable {
        self.file_fds
    }

    /// `fd`がclose-on-execなら`true`。未割当か範囲外なら`EBADF`。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn cloexec(&self, fd: usize) -> Result<bool, isize> {
        self.file_fds.cloexec(fd)
    }

    /// `fd`のclose-on-exec印を設定する。未割当か範囲外なら`EBADF`。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn set_cloexec(&mut self, fd: usize, on: bool) -> Result<(), isize> {
        self.file_fds.set_cloexec(fd, on)
    }

    /// close-on-execのfdをすべて閉じ、閉じたentryを返す。`exec`の成功後に
    /// trap窓から呼ばれ、呼び出し側が返ったpipe端のwaiterを起こす。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn close_on_exec(&mut self) -> [Option<FdEntry>; FD_TABLE_LEN] {
        self.file_fds.close_on_exec()
    }

    /// `fd`に対応するslotを借りる。未割り当てや範囲外なら`None`。
    /// trap窓からのみ呼ばれ、借用はその窓内で完結する。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn fd_mut(&mut self, fd: usize) -> Option<&mut FdEntry> {
        self.file_fds.fd_mut(fd)
    }

    /// `fd`のslotを読む。closeする前にpipe端かをpeekするために使う。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn fd(&self, fd: usize) -> Option<&FdEntry> {
        self.file_fds.fd(fd)
    }

    /// file記述子を割り当てfd番号を返す。`writable`のfdは`write`だけを
    /// 受理し、それ以外は`read`だけを受理する。空きslotがなければ`EMFILE`。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn alloc_fd(&mut self, desc: FileDesc, writable: bool) -> Result<usize, isize> {
        self.file_fds.alloc_fd(desc, writable)
    }

    /// `id`のpipe端を`write`方向で割り当てfd番号を返す。
    /// 空きslotがなければ`EMFILE`。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn alloc_pipe_fd(&mut self, id: usize, write: bool) -> Result<usize, isize> {
        self.file_fds.alloc_pipe_fd(id, write)
    }

    /// `fd`を閉じる。未割り当てなら`false`を返す。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn close_fd(&mut self, fd: usize) -> bool {
        self.file_fds.close_fd(fd)
    }

    /// `oldfd`のentryを`newfd`へ複製し、`newfd`が元々持っていたentryを
    /// 返す。規約は`FileFdTable::dup2`と同じである。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn dup2(&mut self, oldfd: usize, newfd: usize) -> Result<Option<FdEntry>, isize> {
        self.file_fds.dup2(oldfd, newfd)
    }

    /// `(dir_cluster, dir_index)`のdir entryを指すfdを閉じる。
    /// `unlink`成功後にtable経由で呼ばれる。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn revoke_fd_at(&mut self, dir_cluster: u32, dir_index: u32) {
        self.file_fds.revoke_fd_at(dir_cluster, dir_index);
    }

    /// `(dir_cluster, dir_index)`のdir entryを指すfdを長さ0へ揃える。
    /// `create`が既存fileを切り詰めた後にtable経由で呼ばれる。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn truncate_fd_at(&mut self, dir_cluster: u32, dir_index: u32) {
        self.file_fds.truncate_fd_at(dir_cluster, dir_index);
    }

    /// `(old_cluster, old_index)`を指すfdのwrite-back先を
    /// `(new_cluster, new_index)`へ書き換える。cross-directory move
    /// 成功後にtable経由で呼ばれる。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn relocate_fd_at(
        &mut self,
        old_cluster: u32,
        old_index: u32,
        new_cluster: u32,
        new_index: u32,
    ) {
        self.file_fds
            .relocate_fd_at(old_cluster, old_index, new_cluster, new_index);
    }

    /// blocked状態から`Runnable`へ戻し、再びdispatch可能にする。stdinへの
    /// byte到着、sleepのdeadline到達、`waitpid`対象の終了、pipeの状態変化で
    /// table側から呼ばれる。`Killed`のprocessは起こさない。
    pub fn wake(&mut self) {
        self.transition(ProcessState::Runnable);
    }

    pub const fn is_runnable(&self) -> bool {
        matches!(self.state, ProcessState::Runnable)
    }

    pub const fn address_space(&self) -> &AddressSpace {
        self.image
            .as_ref()
            .expect("live process retains its loaded image")
            .address_space()
    }

    /// `sbrk` syscall。現在imageのbreakを動かし旧breakを返す。breakは
    /// imageに属するため、`exec`は新imageの初期breakへ、`spawn`のchildは
    /// 自分のimageの初期breakから始まる。
    pub fn sbrk<M: FrameStore>(
        &mut self,
        increment: isize,
        allocator: &mut dyn FrameSource,
        memory: &mut M,
    ) -> Result<u64, isize> {
        self.image
            .as_mut()
            .expect("live process retains its loaded image")
            .sbrk(increment, allocator, memory)
    }

    pub const fn user_satp(&self) -> u64 {
        self.user_satp
    }

    /// kernel trap stackの上端。`__run_user`へ渡すと、trap入口はこの直下の
    /// context slotを使い、headerは`top-144`を起点に置く。
    pub const fn kernel_stack_top(&self) -> usize {
        self.kernel_stack.top()
    }

    /// 次の`__run_user`へ渡すcontextのpointer。中断後のcontextが既に
    /// `reload_context`で回収済みなら、再開位置が書き込まれている。
    pub fn context_ptr(&mut self) -> *mut UserContext {
        &mut self.context
    }

    /// 直前の`__run_user`がこのprocessのkernel stackへ保存したcontextを
    /// slotから回収する。
    ///
    /// # Safety
    /// 直前にこのprocessを`__run_user`でdispatchし、`ReturnToKernel`で
    /// 戻っていること。slotにはその時点の中断contextが書き込まれている。
    pub unsafe fn reload_context(&mut self) {
        let slot = (self.kernel_stack_top() - TRAP_FRAME_BYTES) as *const UserContext;
        // Safety: callerがdispatch直後であることを保証する。slotはこのprocess
        // 専用のkernel stack内であり、`user.S`の規約でcontextが置かれる。
        self.context = unsafe { slot.read() };
    }

    /// user address spaceがinactiveな状態で、trap stackとimageの全所有frameを
    /// 回収する。失敗したframeはstruct内へ戻すため再試行できる。
    /// `exec`退避imageが残っていれば先に解放する。
    pub fn reclaim(&mut self, allocator: &mut dyn FrameSource) -> Result<(), FrameError> {
        if let Some(image) = self.retired_image.take()
            && let Err(error) = image.destroy(allocator)
        {
            let (frame_error, image) = error.into_parts();
            self.retired_image = Some(image);
            return Err(frame_error);
        }
        self.kernel_stack.release(allocator)?;
        let Some(image) = self.image.take() else {
            return Ok(());
        };
        match image.destroy(allocator) {
            Ok(()) => Ok(()),
            Err(error) => {
                let (frame_error, image) = error.into_parts();
                self.image = Some(image);
                Err(frame_error)
            }
        }
    }
}

/// 構築途中のimageを回収して`primary`を返す。回収に失敗したらimageを
/// `SpawnFailure`へ残し、呼び出し側が再試行できるようにする。
fn destroy_failure<E>(
    image: LoadedImage,
    allocator: &mut dyn FrameSource,
    primary: SpawnError<E>,
) -> SpawnFailure<E> {
    match image.destroy(allocator) {
        Ok(()) => SpawnFailure {
            error: primary,
            image: None,
        },
        Err(error) => {
            let (frame_error, image) = error.into_parts();
            SpawnFailure {
                error: SpawnError::Cleanup(frame_error),
                image: Some(image),
            }
        }
    }
}

/// Sv39 satp値 (mode=8) を組み立てる。`arch::riscv64::csr::sv39_satp_bits`と
/// 同じ規約だが、このmoduleはhost testでも動かすため自前で計算する。
const fn sv39_satp_bits(root: PhysPageNum) -> u64 {
    (8_u64 << 60) | root.as_u64()
}

/// `ProcessTable::pipe_read`の結果。`Blocked`はcallerを
/// `BlockedOnPipe`へmark済みであることを意味し、control層は
/// `EAGAIN`へ写像してdispatchのBlocked経路へ渡す。
#[cfg(not(target_arch = "riscv32"))]
#[derive(Debug, PartialEq, Eq)]
pub enum PipeReadOutcome {
    /// `n` byte読み出した。
    Read(usize),
    /// write端が残っているためcallerをblockした。
    Blocked,
    /// write端がすべて閉じた。`read`は0を返す。
    Eof,
}

/// `ProcessTable::pipe_write`の結果。
#[cfg(not(target_arch = "riscv32"))]
#[derive(Debug, PartialEq, Eq)]
pub enum PipeWriteOutcome {
    /// `n` byte書き込んだ。
    Wrote(usize),
    /// buffer満杯のためcallerをblockした。
    Blocked,
    /// read端がすべて閉じた。control層は`EPIPE`へ写像する。
    Broken,
}

/// heap-backedのprocess table。`Vec`がlive processだけを保持し、
/// pidは`insert`のたびに`next_pid`から単調採番される。終了したpidは
/// 再利用されないため、PROC_EXIT frameや`waitpid`が参照する終了済み
/// processのpidと新processのpidは衝突しない。`last_picked`は直前にdispatchした
/// pidを保持し、removeによる詰め直しに左右されない再開点となる。
/// 各processは`Box`で個別に確保するため、`take`が`Vec`の要素を詰め直しても、
/// hartがdispatch中に持つprocessへのpointerは同じprocessを指し続ける。
pub struct ProcessTable {
    // `Box`はheap上の確保先を固定するためにある。`Vec<Process>`では`take`の
    // 詰め直しで、別のhartが実行中のprocessの位置がずれる。
    #[allow(clippy::vec_box)]
    procs: Vec<Box<Process>>,
    next_pid: usize,
    last_picked: Option<usize>,
    /// 終了したprocessの`(pid, exit code)`。`waitpid`が1回だけ消費する
    /// 未回収statusの台帳。上限`MAX_PROCS`件で、超過時は最古をdropする
    /// （dropされたpidへの`waitpid`は`ECHILD`を返す）。
    exits: Vec<(usize, u32)>,
    /// `pipe` syscallが生成したkernel所有のbuffer。slotの生死は
    /// 全processのfd tableを走査したlive端数で派生する。
    pipes: PipeTable,
}

impl Default for ProcessTable {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessTable {
    /// `MAX_PROCS`分のcapacityを先に確保する。`insert`はlive数を
    /// `MAX_PROCS`へ制限するため、以後のpushはreallocを起こさない。
    /// `get_mut`が返すpointerの安定は各processの`Box`が担い、trap窓が
    /// `Process`へのraw pointerを保持したまま`spawn`が`insert`しても、
    /// 別のhartが`take`しても、そのpointerは動かない。
    pub fn new() -> Self {
        Self {
            procs: Vec::with_capacity(MAX_PROCS),
            next_pid: 0,
            last_picked: None,
            exits: Vec::new(),
            pipes: PipeTable::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.procs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.procs.is_empty()
    }

    /// processへpidを採番してtableへ登録し、そのpidを返す。
    /// live数が`MAX_PROCS`に達しているかpid採番が
    /// overflowした場合はprocessをそのまま返す。
    ///
    /// Errがprocess全体を返すのは、callerが拒否されたprocessの所有frameを
    /// 回収するためであり、`deallocate_recoverable`が失敗時にframeを返すのと
    /// 同じ規約である。
    #[allow(clippy::result_large_err)]
    pub fn insert(&mut self, mut process: Process) -> Result<usize, Process> {
        if self.procs.len() == MAX_PROCS {
            return Err(process);
        }
        let Some(next) = self.next_pid.checked_add(1) else {
            return Err(process);
        };
        let pid = self.next_pid;
        self.next_pid = next;
        process.pid = pid;
        self.procs.push(Box::new(process));
        Ok(pid)
    }

    pub fn get(&self, pid: usize) -> Option<&Process> {
        self.procs
            .iter()
            .find(|process| process.pid == pid)
            .map(|process| &**process)
    }

    /// `index`番目のprocessの`(pid, state, name)`。tableはpidの小さい順に
    /// 並ぶ（採番は単調増加で、回収は`remove`で順を保つ）。`procinfo`が使う。
    pub fn summary_at(&self, index: usize) -> Option<(usize, ProcessState, &str)> {
        self.procs
            .get(index)
            .map(|process| (process.pid, process.state, process.name()))
    }

    pub fn get_mut(&mut self, pid: usize) -> Option<&mut Process> {
        self.procs
            .iter_mut()
            .find(|process| process.pid == pid)
            .map(|process| &mut **process)
    }

    /// tableからprocessを取り出す。呼び出し側が`reclaim`で所有frameを
    /// 回収する。`swap_remove`ではなく`remove`を使い、残るprocessの
    /// 並び (round-robin順) を変えない。
    ///
    /// # Panics
    /// hartが実行中（`is_on_cpu`）のprocessを渡すと止まる。そのhartは
    /// まだkernel stackとcontextを使っており、回収すれば解放済みの
    /// 領域へ戻ることになるため、呼び出し側の不変条件違反として扱う。
    pub fn take(&mut self, pid: usize) -> Option<Process> {
        let index = self.procs.iter().position(|process| process.pid == pid)?;
        Some(self.remove_at(index))
    }

    /// 先頭のprocessを取り出す。table全回収のdrain経路で使う。
    /// 実行中のprocessについては`take`と同じく止まる。
    pub fn take_oldest(&mut self) -> Option<Process> {
        if self.procs.is_empty() {
            return None;
        }
        Some(self.remove_at(0))
    }

    fn remove_at(&mut self, index: usize) -> Process {
        assert!(
            !self.procs[index].on_cpu,
            "process pid={} is still running on a hart",
            self.procs[index].pid
        );
        *self.procs.remove(index)
    }

    /// live processをmanifest順に走査する。spawn一覧の表示に使う。
    pub fn iter(&self) -> impl Iterator<Item = &Process> {
        self.procs.iter().map(|process| &**process)
    }

    /// 前回dispatchしたpidの次から時計回りに走査し、runnableで、どのhartも
    /// 実行していない最初のprocessのpidを返す。processが空か、すべてblocked
    /// か実行中なら`None`を返す。`last_picked`が既にtableを出ていれば
    /// 先頭から走査する。
    pub fn pick_next(&mut self) -> Option<usize> {
        let start = self
            .last_picked
            .and_then(|last| self.procs.iter().position(|process| process.pid == last))
            .map(|index| index + 1)
            .unwrap_or(0);
        for offset in 0..self.procs.len() {
            let index = (start + offset) % self.procs.len();
            if self.procs[index].is_runnable() && !self.procs[index].on_cpu {
                self.last_picked = Some(self.procs[index].pid);
                return Some(self.procs[index].pid);
            }
        }
        None
    }

    /// どのhartも手を付けていない仕事が残っていれば`true`。実行中でない
    /// runnable process、回収待ちの`Killed`、`now`（現在tick）で期限に達した
    /// sleep中processが該当する。もう一方のhartがidleで眠っていれば、
    /// dispatch loopとtrap handlerはIPIで起こしてこの仕事を拾わせる。
    pub fn has_waiting_work(&self, now: u64) -> bool {
        self.procs.iter().any(|process| {
            !process.on_cpu
                && (process.is_runnable()
                    || process.is_killed()
                    || matches!(process.state, ProcessState::BlockedUntil(deadline) if deadline <= now))
        })
    }

    /// `pick_next`が`None`を返したときに、全processがpid待ちかpipe待ちなら
    /// `true`。stdin、device I/O、timerのいずれの起床源も残っていないため、
    /// `wfi`で待っても条件は変わらない。run loopはdeadlockとしてpayloadを
    /// 異常終了する。空のtableと回収待ちの`Killed`は対象外である。
    pub fn deadlocked(&self) -> bool {
        !self.procs.is_empty()
            && self.procs.iter().all(|process| {
                matches!(
                    process.state,
                    ProcessState::BlockedOnPid(_) | ProcessState::BlockedOnPipe(_)
                )
            })
    }

    /// stdinへbyteが届いたら呼び、blocked processをrunnableへ戻す。
    /// pid待ちとpipe待ちのprocessも起こされるが、再dispatchで条件未達なら再び
    /// blockする（疑似wakeは許容する）。sleep中のprocessはecallを
    /// やり直さないため疑似wakeが短いsleepになってしまい、対象から外す。
    /// `Killed`のprocessは起こさない。起こせばrun loopの回収を逃れて
    /// zombieとして走り続けてしまうためである。
    pub fn wake_all_blocked(&mut self) {
        for process in self.procs.iter_mut() {
            if !process.is_runnable()
                && !process.is_killed()
                && !matches!(process.state, ProcessState::BlockedUntil(_))
            {
                process.wake();
            }
        }
    }

    /// deadlineが`now`（現在tick）以下のsleep中processを`Runnable`へ戻す。
    /// run loopが`pick_next`の直前に毎回呼ぶ。
    pub fn wake_sleepers(&mut self, now: u64) {
        for process in self.procs.iter_mut() {
            if matches!(process.state, ProcessState::BlockedUntil(deadline) if deadline <= now) {
                process.wake();
            }
        }
    }

    /// 終了したprocessの`(pid, code)`を台帳へ記録する。run loopのexit
    /// 経路から呼ぶ。`MAX_PROCS`件を越える場合は最古をdropする。
    pub fn record_exit(&mut self, pid: usize, code: u32) {
        if self.exits.len() == MAX_PROCS {
            self.exits.remove(0);
        }
        self.exits.push((pid, code));
    }

    /// `pid`の未回収statusを消費して返す。未記録か消費済みなら`None`。
    pub fn take_exit(&mut self, pid: usize) -> Option<u32> {
        let index = self.exits.iter().position(|(p, _)| *p == pid)?;
        Some(self.exits.remove(index).1)
    }

    /// `pid`が終了したときに呼び、`BlockedOnPid(pid)`のprocessをすべて
    /// `Runnable`へ戻す。statusの有無に関わらずwaiterは解放される。
    /// 終了したprocessのpipe端もtableから消えるため、pipe待ちのprocessも
    /// 全て起こしてEOF/EPIPEを再判定させる。無関係なwaiterは再実行で
    /// 条件未達なら再びblockする（疑似wakeは許容する）。
    pub fn wake_on_exit(&mut self, pid: usize) {
        for process in self.procs.iter_mut() {
            if process.waiting_on() == Some(pid) || process.waiting_on_pipe().is_some() {
                process.wake();
            }
        }
    }

    /// `id`のpipeを指す全processのlive端を`(read側, write側)`で数える。
    /// pipeの生死とEOF/EPIPE判定はこの走査から派生する。
    #[cfg(not(target_arch = "riscv32"))]
    fn pipe_ends(&self, id: usize) -> (usize, usize) {
        let mut ends = (0, 0);
        for process in &self.procs {
            let (readers, writers) = process.file_fds.pipe_ends(id);
            ends.0 += readers;
            ends.1 += writers;
        }
        ends
    }

    /// `BlockedOnPipe(id)`のprocessをすべて`Runnable`へ戻す。
    /// pipeへのdata到着・空き発生・端のcloseで呼ぶ。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn wake_pipe_waiters(&mut self, id: usize) {
        for process in self.procs.iter_mut() {
            if process.waiting_on_pipe() == Some(id) {
                process.wake();
            }
        }
    }

    /// 新しいpipeを割り当てidを返す。空slotかlive端0の死んだslotを
    /// 再利用する。全slotがliveなら`None`（callerは`ENOMEM`へ写像）。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn pipe_alloc(&mut self) -> Option<usize> {
        for id in 0..MAX_PIPES {
            if self.pipes.is_vacant(id) || self.pipe_ends(id) == (0, 0) {
                self.pipes.claim(id);
                return Some(id);
            }
        }
        None
    }

    /// pipe `id`から`out`へ読む。dataがあれば`Read(n)`で同pipeの
    /// waiterを起こす。空でwrite端がliveなら`caller`を`BlockedOnPipe`
    /// へmarkして`Blocked`。write端が0なら`Eof`（`read`の0返し）。
    /// `None`はfdが指すpipeがslotにない不変条件違反への防御である。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn pipe_read(
        &mut self,
        caller: usize,
        id: usize,
        out: &mut [u8],
    ) -> Option<PipeReadOutcome> {
        if self.pipes.get_mut(id)?.is_empty() {
            if self.pipe_ends(id).1 > 0 {
                self.get_mut(caller)
                    .expect("caller pid is live")
                    .block_on_pipe(id);
                return Some(PipeReadOutcome::Blocked);
            }
            return Some(PipeReadOutcome::Eof);
        }
        let n = self.pipes.get_mut(id).expect("pipe exists above").read(out);
        self.wake_pipe_waiters(id);
        Some(PipeReadOutcome::Read(n))
    }

    /// pipe `id`へ`data`を書く。read端が0なら`Broken`（`EPIPE`）、
    /// 空きがあれば`Wrote(n)`でwaiterを起こし、満杯なら`caller`を
    /// `BlockedOnPipe`へmarkして`Blocked`。`data`が空ならpipeの状態に
    /// 関わらず`Wrote(0)`を返す（`write`の0 byte規約）。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn pipe_write(
        &mut self,
        caller: usize,
        id: usize,
        data: &[u8],
    ) -> Option<PipeWriteOutcome> {
        self.pipes.get_mut(id)?;
        if data.is_empty() {
            return Some(PipeWriteOutcome::Wrote(0));
        }
        if self.pipe_ends(id).0 == 0 {
            return Some(PipeWriteOutcome::Broken);
        }
        if self.pipes.get_mut(id).expect("pipe exists above").free() == 0 {
            self.get_mut(caller)
                .expect("caller pid is live")
                .block_on_pipe(id);
            return Some(PipeWriteOutcome::Blocked);
        }
        let n = self
            .pipes
            .get_mut(id)
            .expect("pipe exists above")
            .write(data);
        self.wake_pipe_waiters(id);
        Some(PipeWriteOutcome::Wrote(n))
    }

    /// `caller`を`target`の終了待ちへ移す。`ECHILD`は自分自身・対象
    /// 不在（未記録のpid）、`EINVAL`はwait連鎖がcallerへ戻るcycle。
    /// live確認とcycle検査をblockへの遷移より先に行う。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn block_waitpid(&mut self, caller: usize, target: usize) -> Result<(), isize> {
        use minios_abi::syscall::{ECHILD, EINVAL};

        if caller == target {
            return Err(ECHILD);
        }
        if self.get(target).is_none() {
            return Err(ECHILD);
        }
        // targetのwait連鎖を辿り、callerへ戻る経路があればcycle。
        // 連鎖はblocked processの数だけ辿れば必ず終端かcycleへ着く。
        let mut cursor = target;
        for _ in 0..self.procs.len() {
            let Some(next) = self
                .procs
                .iter()
                .find(|process| process.pid == cursor)
                .and_then(|process| process.waiting_on())
            else {
                break;
            };
            if next == caller {
                return Err(EINVAL);
            }
            cursor = next;
        }
        self.get_mut(caller)
            .expect("caller pid is live")
            .block_on_pid(target);
        Ok(())
    }

    /// `kill`の対象検査とmark。`ECHILD`は対象不在、`EINVAL`は自分自身
    /// （終了は`exit`の役目）。`Killed`済みの対象への再`kill`はtableに
    /// 残る間は成功とする（冪等）。回収はrun loop側がtrap窓の外で行い、
    /// ここではmarkだけを行う。`waitpid`対象の`BlockedOnPid`やpipeの
    /// `BlockedOnPipe`は`wake_on_exit`が起こすため、ここでwaiterを
    /// 触る必要はない。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn mark_killed(&mut self, caller: usize, target: usize) -> Result<(), isize> {
        use minios_abi::syscall::{ECHILD, EINVAL};

        if caller == target {
            return Err(EINVAL);
        }
        let Some(process) = self.get_mut(target) else {
            return Err(ECHILD);
        };
        process.mark_killed();
        Ok(())
    }

    /// `Killed`状態で、どのhartも実行していないprocessのpidを順に返す。
    /// run loopが回収対象を集めるための読み取りで、`take`はしない。
    /// 実行中にkillされたprocessは、そのhartが`set_on_cpu(false)`で
    /// 手放した後の走査で返る。
    pub fn killed_pids(&self) -> impl Iterator<Item = usize> + '_ {
        self.procs
            .iter()
            .filter(|process| process.is_killed() && !process.on_cpu)
            .map(|process| process.pid)
    }

    /// `(dir_cluster, dir_index)`のdir entryを指すfdを全processから閉じる。
    /// `unlink`したfileのclusterは即座に解放されるため、開いたままのfdを
    /// 残すと再利用されたslotやclusterを壊し得る。呼び出しprocess自身の
    /// fdも失効する。trap窓からのみ呼ばれる。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn revoke_file_fds(&mut self, dir_cluster: u32, dir_index: u32) {
        for process in self.procs.iter_mut() {
            process.revoke_fd_at(dir_cluster, dir_index);
        }
    }

    /// `(dir_cluster, dir_index)`のdir entryを指すfdを全processで長さ0の
    /// fileとして扱わせる。`create`が既存fileを切り詰めるとcluster chainは
    /// 解放されるため、fdを閉じずに記述子だけを空へ揃える。fd番号は
    /// 変わらないので、保持しているfdが別のfileを指すことはない。呼び出し
    /// process自身のfdも対象になる。trap窓からのみ呼ばれる。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn truncate_file_fds(&mut self, dir_cluster: u32, dir_index: u32) {
        for process in self.procs.iter_mut() {
            process.truncate_fd_at(dir_cluster, dir_index);
        }
    }

    /// `(old_cluster, old_index)`のdir entryを指すfdを全processで
    /// `(new_cluster, new_index)`へ追従させる。cross-directory moveで
    /// entryの物理位置が変わってもopen fileは有効のままにするための
    /// POSIX不変条件。呼び出しprocess自身のfdも対象になる。
    /// trap窓からのみ呼ばれる。
    #[cfg(not(target_arch = "riscv32"))]
    pub fn relocate_file_fds(
        &mut self,
        old_cluster: u32,
        old_index: u32,
        new_cluster: u32,
        new_index: u32,
    ) {
        for process in self.procs.iter_mut() {
            process.relocate_fd_at(old_cluster, old_index, new_cluster, new_index);
        }
    }
}

#[cfg(test)]
mod tests;
