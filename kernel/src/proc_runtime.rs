use super::*;

#[cfg(target_arch = "riscv64")]
/// guestの`read_file`が使うstorage session。shell sessionとは別にprobeし、
/// 確立に使ったqueue frameをこのstaticが存続させる。
static mut FILE_STORAGE: Option<shell::Rv64Storage> = None;

/// run終了時に`read_file`のstorage sessionを閉じ、queue frameをpoolへ返す。
///
/// # Safety
///
/// 全user processが終了し、trap handlerからの借用が残っていない後にだけ呼ぶこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn close_file_storage() {
    unsafe { *&raw mut FILE_STORAGE = None };
}

/// `read_file` syscall向けのstorage sessionを借りる。初回だけFDT probeと
/// FAT32 mountを行い、以降は同じsessionを返す。
///
/// # Safety
///
/// stdin stagingと同じくtrap handlerの実行窓からのみ呼び、借用をtrapの外へ
/// 持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn borrow_file_storage()
-> Result<&'static mut shell::Rv64Storage, shell::Rv64StorageError> {
    let storage = unsafe { &mut *&raw mut FILE_STORAGE };
    if storage.is_none() {
        *storage = Some(shell::probe_and_mount(&mut GlobalFrames)?);
    }
    Ok(storage.as_mut().expect("mounted above"))
}

/// `borrow_net_stack`がprobeするnet deviceの型。queue/buffer領域は
/// frame poolのpageを`FrameRegion`が所有し、device dropで返される。
#[cfg(target_arch = "riscv64")]
type RuntimeNetDevice = minios_kernel::net::virtio_net::VirtioNet<
    drivers::virtio_mmio::MmioRegs,
    FrameRegion<minios_kernel::net::virtio_net::NetQueueRegion>,
    FrameRegion<minios_kernel::net::virtio_net::NetRxBufPage>,
>;

/// guestのnetwork syscallが使うnetwork stack。socket tableはstack内で
/// 共有され、socket indexはprocessをまたいで一意に採番される。queue領域と
/// rx pageを確保したdeviceをこのstaticが存続させる。
#[cfg(target_arch = "riscv64")]
static mut NET_STACK: Option<minios_kernel::net::stack::Stack<RuntimeNetDevice>> = None;

/// FDTが報告するvirtio-mmio slotからnet deviceをprobeする。見つかった
/// deviceのPLIC sourceをenableしてstackを返し、net以外のslotやframe
/// 不足のslotは読み飛ばす。`Err(ENODEV)`はnet device無し。
#[cfg(target_arch = "riscv64")]
fn probe_net_stack() -> Result<minios_kernel::net::stack::Stack<RuntimeNetDevice>, isize> {
    use minios_kernel::net::ipv4::Ipv4Config;
    use minios_kernel::net::stack::Stack;
    use minios_kernel::net::virtio_net::{NetQueueRegion, NetRxBufPage, VirtioNet};

    let spec = crate::machine::spec();
    for (slot, &base) in spec.virtio_mmio[..spec.virtio_mmio_count]
        .iter()
        .enumerate()
    {
        // Safety: `base`はFDTが報告したMMIO領域で、`with_device_pages`が
        // S-mode R+Wとしてmap済み。
        let mmio = unsafe { drivers::virtio_mmio::MmioRegs::new(base) };
        let mut frames = GlobalFrames;
        let Some(queue_frame) = frames.allocate() else {
            continue;
        };
        let region = FrameRegion::<NetQueueRegion>::new(queue_frame);
        let mut rx_slots = [None, None, None, None];
        let mut short = false;
        for rx in &mut rx_slots {
            match frames.allocate() {
                Some(frame) => *rx = Some(FrameRegion::<NetRxBufPage>::new(frame)),
                None => {
                    short = true;
                    break;
                }
            }
        }
        // 確保済みのslotとregionはここでdropされてframe poolへ戻る。
        if short {
            continue;
        }
        let rx_pages = rx_slots.map(|page| page.expect("rx slots populated above"));
        if let Ok(device) = VirtioNet::init(mmio, region, rx_pages) {
            let irq = spec.virtio_mmio_irq[slot];
            if irq != 0 {
                drivers::plic::enable(irq);
            }
            // slirp環境のguestは常に`10.0.2.15/24`で、gatewayは`10.0.2.2`である。
            return Ok(Stack::new(device, Ipv4Config::QEMU_USER_NET));
        }
    }
    Err(minios_abi::syscall::ENODEV)
}

/// `socket`/`sendto`/`recvfrom` syscall向けのnetwork stackを借りる。
/// stackはpayloadのdispatch開始前に`init_net_stack`がprobeする。そこで
/// deviceが無かった場合だけ、ここでFDT probeをlazyに再試行する。
///
/// # Safety
///
/// stdin stagingと同じくtrap handlerの実行窓からのみ呼び、借用をtrapの
/// 外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn borrow_net_stack()
-> Result<&'static mut minios_kernel::net::stack::Stack<RuntimeNetDevice>, isize> {
    let stack = unsafe { &mut *&raw mut NET_STACK };
    if stack.is_none() {
        *stack = Some(probe_net_stack()?);
    }
    Ok(stack.as_mut().expect("probed above"))
}

/// dispatch開始前にnetwork stackをprobeする。deviceが無ければ失敗を捨て、
/// 後の`socket`呼び出しがlazy probeを再試行するのに任せる。probeの
/// コスト (device init・frame割当・rx bufferのpost) を最初の`socket`
/// syscallへ乗せないための経路で、乗るとそのprocessのquantumを
/// wall-clockで使い切り、slot確保の途中でpreemptされ得る。
///
/// # Safety
///
/// `borrow_net_stack`と同じく、他の借用が残っていない時点でだけ呼ぶこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn init_net_stack() {
    let stack = unsafe { &mut *&raw mut NET_STACK };
    if stack.is_none() {
        *stack = probe_net_stack().ok();
    }
}

/// `pid`を所有者とするsocketを全て閉じる。process回収時にsocket tableの
/// 占有を解放するための経路で、stackが未probeならprobeせずno-opとする。
///
/// # Safety
///
/// `borrow_net_stack`と同じく、handlerの借用が残っていない時点でだけ呼ぶこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn close_net_sockets_for(pid: usize) {
    let stack = unsafe { &mut *&raw mut NET_STACK };
    if let Some(stack) = stack.as_mut() {
        stack.close_sockets_for(pid);
    }
}

/// run終了時にnetwork stackを閉じ、queue/rx frameをpoolへ返す。
///
/// # Safety
///
/// 全user processが終了し、trap handlerからの借用が残っていない後にだけ呼ぶこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn close_net_stack() {
    unsafe { *&raw mut NET_STACK = None };
}

/// 実行中のprocess table。`unlink`のfd失効は全processのfd tableを走査
/// する必要があるため、handlerはこのpointer経由でだけtableへ触れる。
/// run loopがdispatch開始前に設定し、終了後にnullへ戻す。
#[cfg(target_arch = "riscv64")]
static mut PROC_TABLE_PTR: *mut ProcessTable = core::ptr::null_mut();

/// `spawn`が新processへ複写するkernel mappingの計画。run loopが
/// dispatch開始前に設定し、終了後にnullへ戻す。`KernelMapPlan`は
/// kernel_mainのstack上でloopより長生きする。
#[cfg(target_arch = "riscv64")]
static mut KERNEL_MAP_PLAN_PTR: *const minios_kernel::vm::kernel::KernelMapPlan = core::ptr::null();

/// run loopが`__run_user`の直前と復帰後に呼び、このhartでtrap中の
/// processを指す。fd tableは`Process`が所有するため、handlerはこのpointer
/// 経由でだけ現在processのfdへ触れる。`null`は「trap中のprocessなし」を
/// 意味する。値は`hart::HartLocal`にあり、他のhartの実行中processとは
/// 混ざらない。
///
/// # Safety
///
/// `hart::HartLocal`のuser実行状態と同じ契約: 実行窓のhandlerだけが読む
/// 値であり、kernelへ戻るたびにnullへ戻すこと。
#[cfg(target_arch = "riscv64")]
pub(crate) unsafe fn set_current_process(process: *mut Process) {
    hart::current().set_current_process(process);
}

/// run loopがdispatch loopの開始前と終了後に呼び、fd失効の走査対象を指す。
///
/// # Safety
///
/// `set_current_process`と同じ契約: 実行窓のhandlerだけが読む値であり、
/// loop終了時にnullへ戻すこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn set_process_table(table: *mut ProcessTable) {
    unsafe { *&raw mut PROC_TABLE_PTR = table };
}

/// 現在processへ`desc`を指す新しいopen file descriptionとfdを割り当て、
/// fd番号を返す。`writable`のfdは`write`だけを受理し、それ以外のfdは
/// `read`だけを受理する。tableかprocessが未設定なら`ENOSYS`、空きslotが
/// なければ`EMFILE`を返す。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn alloc_file_fd(
    desc: minios_kernel::storage::fat32::FileDesc,
    writable: bool,
) -> Result<usize, isize> {
    use minios_abi::syscall::ENOSYS;

    let Some(pid) = (unsafe { current_pid() }) else {
        return Err(ENOSYS);
    };
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    let Some(table) = (unsafe { table.as_mut() }) else {
        return Err(ENOSYS);
    };
    table.alloc_file_fd(pid, desc, writable)
}

/// `id`のopen file descriptionを`f`へ貸す。戻った後、tableが先頭clusterと
/// sizeを同じfileの他の記述へ写す。記述かtableが無ければ`None`。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
/// `f`の中から再びprocess tableへ触れないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn with_open_file<T>(
    id: usize,
    f: impl FnOnce(&mut minios_kernel::process::FileFd) -> T,
) -> Option<T> {
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    unsafe { table.as_mut() }?.with_open_file(id, f)
}

/// 現在processの`fd`に対応するentryを借りる。未割り当てやprocess未設定なら`None`。
/// file fdとpipe端の両方を返すため、file専用の操作は`FdEntry::file_id`で
/// 記述のidを取り出し、`with_open_file`へ渡すこと。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn fd_entry_mut(
    fd: usize,
) -> Option<&'static mut minios_kernel::process::FdEntry> {
    let process = hart::current().current_process();
    unsafe { process.as_mut() }?.fd_mut(fd)
}

/// 現在processの`fd`を閉じる。未割り当てなら`false`を返す。
/// pipe端を閉じた場合は同pipeのwaiterを起こし、peer側のEOF/EPIPEを
/// 再判定させる。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn close_file_fd(fd: usize) -> bool {
    let process = hart::current().current_process();
    let Some(process) = (unsafe { process.as_mut() }) else {
        return false;
    };
    let pipe_id = process
        .fd(fd)
        .and_then(minios_kernel::process::FdEntry::pipe_id);
    if !process.close_fd(fd) {
        return false;
    }
    if let Some(id) = pipe_id {
        let table = unsafe { *&raw const PROC_TABLE_PTR };
        if let Some(table) = unsafe { table.as_mut() } {
            table.wake_pipe_waiters(id);
        }
    }
    true
}

/// 現在processの`oldfd`を`newfd`へ複製し`newfd`を返す (`dup2` syscall)。
/// `newfd`が閉じたpipe端だった場合は`close`と同じく同pipeのwaiterを
/// 起こし、peer側のEOF/EPIPEを再判定させる。process未設定なら`ENOSYS`。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn dup2_fd(oldfd: usize, newfd: usize) -> Result<usize, isize> {
    let process = hart::current().current_process();
    let Some(process) = (unsafe { process.as_mut() }) else {
        return Err(minios_abi::syscall::ENOSYS);
    };
    let replaced = process.dup2(oldfd, newfd)?;
    if let Some(id) = replaced
        .as_ref()
        .and_then(minios_kernel::process::FdEntry::pipe_id)
    {
        let table = unsafe { *&raw const PROC_TABLE_PTR };
        if let Some(table) = unsafe { table.as_mut() } {
            table.wake_pipe_waiters(id);
        }
    }
    Ok(newfd)
}

/// `path`を現在processの作業directory基準でFAT32 layerのpathへ解決する。
/// process未設定（単一実行のprobe）ではrootを基準にする。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn resolve_path(path: &str) -> Result<alloc::string::String, isize> {
    let process = hart::current().current_process();
    let cwd = unsafe { process.as_ref() }.map_or("", |process| process.cwd());
    minios_kernel::path::resolve(cwd, path)
}

/// 現在processの作業directory（FAT32 layerのpath）を返す。process未設定なら
/// root（空文字列）。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn current_cwd() -> alloc::string::String {
    let process = hart::current().current_process();
    unsafe { process.as_ref() }
        .map_or_else(alloc::string::String::new, |process| process.cwd().into())
}

/// 現在processの作業directoryを置き換える。process未設定なら`ENOSYS`。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn set_current_cwd(cwd: alloc::string::String) -> Result<(), isize> {
    let process = hart::current().current_process();
    match unsafe { process.as_mut() } {
        Some(process) => {
            process.set_cwd(cwd);
            Ok(())
        }
        None => Err(minios_abi::syscall::ENOSYS),
    }
}

/// 現在processの`fd`のclose-on-exec印を返す (`fcntl(F_GETFD)`)。
/// process未設定なら`ENOSYS`。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn fd_cloexec(fd: usize) -> Result<bool, isize> {
    let process = hart::current().current_process();
    match unsafe { process.as_ref() } {
        Some(process) => process.cloexec(fd),
        None => Err(minios_abi::syscall::ENOSYS),
    }
}

/// 現在processの`fd`のclose-on-exec印を設定する (`fcntl(F_SETFD)`)。
/// process未設定なら`ENOSYS`。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn set_fd_cloexec(fd: usize, on: bool) -> Result<(), isize> {
    let process = hart::current().current_process();
    match unsafe { process.as_mut() } {
        Some(process) => process.set_cloexec(fd, on),
        None => Err(minios_abi::syscall::ENOSYS),
    }
}

/// `pipe` syscallのfd割り当て。pipeをtableからallocし、現在processへ
/// read/write両端を割り当てる。write端の割り当てに失敗した場合は
/// read端をrollbackして`EMFILE`を返す。tableやprocessが未設定なら
/// `ENOSYS`、pipe slot枯渇は`ENOMEM`。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn create_pipe() -> Result<(usize, usize), isize> {
    use minios_abi::syscall::{ENOMEM, ENOSYS};

    let table = unsafe { *&raw const PROC_TABLE_PTR };
    let Some(table) = (unsafe { table.as_mut() }) else {
        return Err(ENOSYS);
    };
    let process = hart::current().current_process();
    let Some(process) = (unsafe { process.as_mut() }) else {
        return Err(ENOSYS);
    };
    let Some(id) = table.pipe_alloc() else {
        return Err(ENOMEM);
    };
    let read_fd = process.alloc_pipe_fd(id, false)?;
    match process.alloc_pipe_fd(id, true) {
        Ok(write_fd) => Ok((read_fd, write_fd)),
        Err(error) => {
            // 片端だけを残すと「write端0の空pipe」へreadが永遠に
            // blockし得るため、read端を巻き戻す。死んだslotは次の
            // `pipe_alloc`が再利用する。
            process.close_fd(read_fd);
            Err(error)
        }
    }
}

/// `read`がpipe read端へ委譲するtable側処理。`Ok(n)`は読んだbyte数、
/// `Ok(0)`は全write端のcloseによるEOF、`Err(EAGAIN)`はcallerを
/// `BlockedOnPipe`へmark済みのblock要求（dispatchがecallへ巻き戻す）。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn pipe_read(id: usize, output: &mut [u8]) -> Result<usize, isize> {
    use minios_abi::syscall::{EAGAIN, EBADF, ENOSYS};
    use minios_kernel::process::PipeReadOutcome;

    let Some(caller) = (unsafe { current_pid() }) else {
        return Err(ENOSYS);
    };
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    let Some(table) = (unsafe { table.as_mut() }) else {
        return Err(ENOSYS);
    };
    match table.pipe_read(caller, id, output) {
        Some(PipeReadOutcome::Read(count)) => Ok(count),
        Some(PipeReadOutcome::Blocked) => Err(EAGAIN),
        Some(PipeReadOutcome::Eof) => Ok(0),
        None => Err(EBADF),
    }
}

/// `write`がpipe write端へ委譲するtable側処理。`Ok(n)`は書いたbyte数、
/// `Err(EAGAIN)`はcallerを`BlockedOnPipe`へmark済みのblock要求、
/// `Err(EPIPE)`はread端の全滅。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn pipe_write(id: usize, data: &[u8]) -> Result<usize, isize> {
    use minios_abi::syscall::{EAGAIN, EBADF, ENOSYS, EPIPE};
    use minios_kernel::process::PipeWriteOutcome;

    let Some(caller) = (unsafe { current_pid() }) else {
        return Err(ENOSYS);
    };
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    let Some(table) = (unsafe { table.as_mut() }) else {
        return Err(ENOSYS);
    };
    match table.pipe_write(caller, id, data) {
        Some(PipeWriteOutcome::Wrote(count)) => Ok(count),
        Some(PipeWriteOutcome::Blocked) => Err(EAGAIN),
        Some(PipeWriteOutcome::Broken) => Err(EPIPE),
        None => Err(EBADF),
    }
}

/// `(dir_cluster, dir_index)`のdir entryを指すfdを全processのtableから
/// 閉じる。`unlink`したfileのclusterは即座に解放されるため、開いたままの
/// fdを残すと再利用されたslotやclusterを壊し得る。呼び出しprocess自身の
/// fdも失効する。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn revoke_file_fds(dir_cluster: u32, dir_index: u32) {
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    if let Some(table) = unsafe { table.as_mut() } {
        table.revoke_file_fds(dir_cluster, dir_index);
    }
}

/// `(dir_cluster, dir_index)`のdir entryを指すopen file descriptionを長さ0の
/// fileとして扱わせる。`create`が既存fileを切り詰めるとcluster chainは
/// 解放されるため、古い記述子のまま解放済みclusterを読み書きさせない。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼び、借用をtrapの外へ持ち出さないこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn truncate_file_fds(dir_cluster: u32, dir_index: u32) {
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    if let Some(table) = unsafe { table.as_mut() } {
        table.truncate_file_fds(dir_cluster, dir_index);
    }
}

/// `(old_cluster, old_index)`のdir entryを指すfdを全processで
/// `(new_cluster, new_index)`へ追従させる。cross-directory moveで
/// entryの物理位置が変わってもopen file fdを有効に保つ。
/// `PROC_TABLE_PTR`はtrap handlerの実行窓内でのみderef可能。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn relocate_file_fds(
    old_cluster: u32,
    old_index: u32,
    new_cluster: u32,
    new_index: u32,
) {
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    if let Some(table) = unsafe { table.as_mut() } {
        table.relocate_file_fds(old_cluster, old_index, new_cluster, new_index);
    }
}

/// idleで眠るhartがあれば、tableにどのhartも手を付けていない仕事があるとき
/// その一つをIPIで起こす。tableの無いprobeの実行窓では何もしない。
///
/// # Safety
///
/// BKLを持つtrap handlerの実行窓からのみ呼ぶこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn wake_idle_hart_for_waiting_work() {
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    if let Some(table) = unsafe { table.as_ref() } {
        crate::smp::wake_idle_hart(|| table.has_waiting_work(crate::time::ticks()));
    }
}

/// run loopがdispatch loopの開始前と終了後に呼び、`spawn`が複写する
/// kernel mapping計画を指す。
///
/// # Safety
///
/// `set_process_table`と同じ契約: 実行窓のhandlerだけが読む値であり、
/// loop終了時にnullへ戻すこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn set_kernel_map_plan(plan: *const minios_kernel::vm::kernel::KernelMapPlan) {
    unsafe { *&raw mut KERNEL_MAP_PLAN_PTR = plan };
}

/// 現在processのpidを返す。trap中のprocessがなければ`None`。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼ぶこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn current_pid() -> Option<usize> {
    let process = hart::current().current_process();
    unsafe { process.as_ref() }.map(Process::pid)
}

/// file I/Oの完了待ちでcallerを`BlockedOnIo`へ移す。storage errno写像が
/// `VirtioError::WouldBlock`を`EAGAIN`へ変える直前に呼び、dispatchの
/// `Blocked`経路で同じecallが後でやり直されることを保証する。
/// process contextがなければ何もしない（kernel shell経路では発生しない）。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼ぶこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn block_current_on_io() {
    let process = hart::current().current_process();
    if let Some(process) = unsafe { process.as_mut() } {
        process.block_on_io();
    }
}

/// ELFを新processとして読み込む。kernel mappingは`KERNEL_MAP_PLAN_PTR`、
/// user memoryはこのhartの`user_memory`、frameは`GlobalFrames`を使う。
/// `user_memory`を指す`&`参照はこの呼び出し中に再使用
/// されないため、実行窓の排他契約で`&mut`へ変換できる。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼ぶこと。返したprocessの所有権はcallerへ
/// 移り、tableへのinsertかreclaimをcallerが行う。processは`Box`のまま
/// 受け渡し、trap stack上へ本体を写さない。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn spawn_process(
    name: &str,
    elf: impl minios_kernel::elf::ElfSource,
    arguments: &[&str],
) -> Result<
    alloc::boxed::Box<Process>,
    minios_kernel::process::SpawnFailure<minios_kernel::vm::storage::IdentityFrameStoreError>,
> {
    use minios_kernel::process::SpawnError;

    let plan = unsafe { *&raw const KERNEL_MAP_PLAN_PTR };
    let Some(plan) = (unsafe { plan.as_ref() }) else {
        return Err(minios_kernel::process::SpawnFailure {
            error: SpawnError::OutOfFrames,
            image: None,
        });
    };
    let memory = unsafe { &mut *(hart::current().user_memory() as *mut IdentityFrameStore) };
    let mut frames = GlobalFrames;
    // callerのfd tableをsnapshotで引き継ぐ。`current_process`はsyscall経路では
    // 必ず設定済みだが、未設定でも空tableでspawnできる形にする。
    let caller = hart::current().current_process();
    let file_fds = unsafe { caller.as_ref() }
        .map_or_else(minios_kernel::process::FileFdTable::new, |process| {
            process.file_fds_snapshot()
        });
    let cwd = unsafe { caller.as_ref() }
        .map_or_else(alloc::string::String::new, |process| process.cwd().into());
    let mut process = Process::spawn(
        name,
        elf,
        arguments,
        file_fds,
        &mut frames,
        memory,
        plan.blocks(),
    )?;
    // childは呼び出し側の作業directoryを引き継ぐ。
    process.set_cwd(cwd);
    Ok(process)
}

/// `spawn`で作ったprocessをtableへ登録し、採番したpidを返す。
/// table満杯時はprocessをそのまま返すため、callerが所有frameを回収する。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼ぶこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn insert_spawned(
    process: alloc::boxed::Box<Process>,
) -> Result<usize, alloc::boxed::Box<Process>> {
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    match unsafe { table.as_mut() } {
        Some(table) => table.insert(process),
        None => Err(process),
    }
}

/// `waitpid`のtable側処理。`target`の終了codeが台帳にあれば消費して
/// `Ok(Some(code))`、liveならcallerを`BlockedOnPid(target)`へ移して
/// `Ok(None)`（callerは同じecallを再実行してcodeを回収する）、
/// self/不在/既reapは`ECHILD`、wait連鎖のcycleは`EINVAL`。
/// process contextがなければ`ENOSYS`。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼ぶこと。callerの`BlockedOnPid` markは
/// table経由で現在processへ書くため、run loopがBlockedを受けて呼ぶ
/// `block_on_stdin`（runnable時のみ遷移）で上書きされない。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn wait_pid(target: usize) -> Result<Option<u32>, isize> {
    let Some(caller) = (unsafe { current_pid() }) else {
        return Err(minios_abi::syscall::ENOSYS);
    };
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    let Some(table) = (unsafe { table.as_mut() }) else {
        return Err(minios_abi::syscall::ENOSYS);
    };
    if let Some(code) = table.take_exit(target) {
        return Ok(Some(code));
    }
    table.block_waitpid(caller, target).map(|()| None)
}

/// `procinfo`のtable側処理。`index`番目（pidの小さい順）のprocessを
/// `ProcInfo`へ写し、末尾を越えれば`Ok(None)`を返す。process名は
/// `PROC_NAME_LEN` byteへUTF-8の文字境界で切り詰める。process tableが
/// 無い（単一processの経路）なら`ENOSYS`。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼ぶこと。tableは読むだけで変更しない。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn proc_info(
    index: usize,
) -> Result<Option<minios_abi::syscall::ProcInfo>, isize> {
    use minios_abi::syscall::{PROC_NAME_LEN, ProcInfo};

    let table = unsafe { *&raw const PROC_TABLE_PTR };
    let Some(table) = (unsafe { table.as_ref() }) else {
        return Err(minios_abi::syscall::ENOSYS);
    };
    Ok(table.summary_at(index).map(|(pid, state, name)| {
        let mut len = name.len().min(PROC_NAME_LEN);
        while !name.is_char_boundary(len) {
            len -= 1;
        }
        let mut buffer = [0u8; PROC_NAME_LEN];
        buffer[..len].copy_from_slice(&name.as_bytes()[..len]);
        ProcInfo {
            pid: pid as u32,
            state: state.abi_code(),
            name_len: len as u32,
            name: buffer,
        }
    }))
}

/// `kill`のtable側処理。`target`を`Killed`へmarkして`Ok(())`を返し、
/// 実際の回収と`waitpid`への終了code通知はrun loopが行う。対象を別のhartが
/// 実行中なら、そのhartへIPIを送る。`ECHILD`は対象不在、`EINVAL`は自分自身、
/// process contextがなければ`ENOSYS`。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼ぶこと。`current_process`やdispatch中の
/// 他processへのpointerが`Vec::remove`でずれないよう、ここではmark
/// だけを行い`take`しない。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn kill_pid(target: usize) -> Result<(), isize> {
    let Some(caller) = (unsafe { current_pid() }) else {
        return Err(minios_abi::syscall::ENOSYS);
    };
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    let Some(table) = (unsafe { table.as_mut() }) else {
        return Err(minios_abi::syscall::ENOSYS);
    };
    table.mark_killed(caller, target)?;
    // 呼び出し側はこのhartで実行中なので、実行中の対象は別のhartにいる。
    // IPIでそのhartをkernelへ戻らせ、次のtickを待たずに止める。
    if let Some(process) = table.get(target).filter(|process| process.is_on_cpu()) {
        crate::smp::kick_hart_running(process);
    }
    Ok(())
}

/// 現在processのimageを`elf`で置き替える (`exec`)。kernel stackとfd
/// tableは引き継ぎ（close-on-execのfdだけは閉じる）、成功時は旧imageを
/// processの`retired_image`へ退避して
/// 新imageの初期contextを返す。旧imageの解放はkernel satpへ戻った後の
/// run loopが行う。失敗時はprocessに触れずcallerは旧imageで動き続ける。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼ぶこと。`spawn_process`と同じく
/// `KERNEL_MAP_PLAN_PTR`とこのhartの`user_memory`を使う。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn exec_current_process(
    name: &str,
    elf: impl minios_kernel::elf::ElfSource,
) -> Result<
    UserContext,
    minios_kernel::process::SpawnFailure<minios_kernel::vm::storage::IdentityFrameStoreError>,
> {
    use minios_kernel::process::SpawnError;

    let process = hart::current().current_process();
    let Some(process) = (unsafe { process.as_mut() }) else {
        return Err(minios_kernel::process::SpawnFailure {
            error: SpawnError::OutOfFrames,
            image: None,
        });
    };
    let plan = unsafe { *&raw const KERNEL_MAP_PLAN_PTR };
    let Some(plan) = (unsafe { plan.as_ref() }) else {
        return Err(minios_kernel::process::SpawnFailure {
            error: SpawnError::OutOfFrames,
            image: None,
        });
    };
    let memory = unsafe { &mut *(hart::current().user_memory() as *mut IdentityFrameStore) };
    let mut frames = GlobalFrames;
    let context = process.exec(name, elf, &[], &mut frames, memory, plan.blocks())?;
    // 新imageへ切り替わった後でだけclose-on-execのfdを閉じる。失敗した
    // `exec`はcallerが旧imageで動き続けるため、fdにも触れない。閉じた
    // pipe端は`close`と同じくpeerのEOF/EPIPEを再判定させる。
    let closed = process.close_on_exec();
    let table = unsafe { *&raw const PROC_TABLE_PTR };
    if let Some(table) = unsafe { table.as_mut() } {
        for id in closed
            .iter()
            .flatten()
            .filter_map(minios_kernel::process::FdEntry::pipe_id)
        {
            table.wake_pipe_waiters(id);
        }
    }
    Ok(context)
}

/// 現在processのbreakを動かす (`sbrk` syscall)。frameは`GlobalFrames`、
/// page tableへの書き込みはこのhartの`user_memory`を使う。
/// 新しいPTEはactiveなuser satpへ入るため、戻る前にTLBを無効化する。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼ぶこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn sbrk_current_process(increment: isize) -> Result<u64, isize> {
    let process = hart::current().current_process();
    let Some(process) = (unsafe { process.as_mut() }) else {
        return Err(minios_abi::syscall::ENOSYS);
    };
    let memory = unsafe { &mut *(hart::current().user_memory() as *mut IdentityFrameStore) };
    let mut frames = GlobalFrames;
    let result = process.sbrk(increment, &mut frames, memory);
    // Safety: S-modeのtrap窓で、変更したpage tableの古い翻訳を捨てるだけである。
    unsafe { core::arch::asm!("sfence.vma zero, zero") };
    result
}

/// 現在processを`millis`後の起床tickまでsleep状態へmarkする (`sleep`
/// syscall)。dispatchは続けて`Yield`を返し、run loopは`wake_sleepers`が
/// 起こすまでこのprocessを選ばない。process contextがなければ`ENOSYS`。
///
/// # Safety
///
/// trap handlerの実行窓からのみ呼ぶこと。
#[cfg(target_arch = "riscv64")]
#[allow(clippy::deref_addrof)]
pub(crate) unsafe fn sleep_current_process(millis: usize) -> Result<(), isize> {
    let process = hart::current().current_process();
    let Some(process) = (unsafe { process.as_mut() }) else {
        return Err(minios_abi::syscall::ENOSYS);
    };
    process.block_until(time::sleep_deadline(time::ticks(), millis));
    Ok(())
}
