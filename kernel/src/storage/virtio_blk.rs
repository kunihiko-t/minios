//! virtio-mmio block device (modern interface)。sector単位の読み書き
//! （書き込みはRV32 build以外）・単一queue・完了はused ringのpollで待つ。
//! PLIC経由のused-buffer割り込みはkernel側がenableしており、process実行窓
//! では完了が短期poll内に来なければ`WouldBlock`を返してcallerを退避させ、
//! 割り込みで起きたretryが同じrequestの完了を回収する。PLICを必要としない。
//!
//! register fileは[`Mmio`] traitで抽象化し、queue/request領域は呼び出し側が
//! 所有する4 KiB整列の[`VirtioRegion`]とする。kernelはmanaged RAMを恒等map
//! するため、領域のアドレスがそのままdeviceへ渡す物理アドレスになる。

use core::mem::offset_of;
use core::ops::DerefMut;
use core::sync::atomic::{AtomicBool, Ordering, fence};

use crate::storage::SectorReader;
pub use crate::virtio::Mmio;
use crate::virtio::{
    AvailRing, DESC_NEXT, DESC_WRITE, Desc, FEATURE_VERSION_1_HI, POLL_LIMIT, QUEUE_LEN,
    STATUS_ACK, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK, UsedRing, reg,
};
#[cfg(test)]
use crate::virtio::{MMIO_MAGIC, MMIO_VERSION, UsedElem};

const DEVICE_ID_BLOCK: u32 = 2;

const BLK_REQUEST_IN: u32 = 0;
#[cfg(not(target_arch = "riscv32"))]
const BLK_REQUEST_OUT: u32 = 1;
const BLK_STATUS_OK: u8 = 0;

/// `io_block_allowed`時の短期poll上限。これだけ待ってもusedが進まない
/// requestは`WouldBlock`を返し、呼び出し側がprocessを`BlockedOnIo`へ
/// 退避させてdeviceのused-buffer割り込みで再試行する。
const QUICK_POLL_LIMIT: u32 = 4_096;

/// guest実行窓 (`__run_user`内) でfile I/Oの完了待ちを`WouldBlock`として
/// 返してよいか。kernel shellやprobe等、schedulerに退避先のprocessが無い
/// 文脈では従来どおり`POLL_LIMIT`までpollして完結または`Timeout`になる。
static IO_BLOCK_ALLOWED: AtomicBool = AtomicBool::new(false);

/// process実行窓への出入りで呼び、I/O完了待ちの`WouldBlock`可否を切り替える。
/// kernel側はdispatch loopが`__run_user`直前にtrue、戻ったらfalseへ戻す。
pub fn set_io_block_allowed(allowed: bool) {
    IO_BLOCK_ALLOWED.store(allowed, Ordering::Relaxed);
}

/// `io_block_allowed`の現在値。mutating opがop中だけflagを下げて戻す
/// `without_io_block`が保存/復帰に使う。
pub fn io_block_allowed() -> bool {
    IO_BLOCK_ALLOWED.load(Ordering::Relaxed)
}

#[repr(C)]
struct RequestHeader {
    request_type: u32,
    reserved: u32,
    sector: u64,
}

/// queue (desc/avail/used) とrequest header/data bufferを1 pageに収める
/// DMA領域。`align(4096)`により全体が1 page内に納まり、desc(16B)・
/// avail(2B)・used(4B)の各整列要求を満たす。
#[repr(C, align(4096))]
pub struct VirtioRegion {
    desc: [Desc; QUEUE_LEN],
    avail: AvailRing,
    used: UsedRing,
    request: RequestHeader,
    status: u8,
    data: [u8; 512],
}

impl VirtioRegion {
    /// 領域のベースアドレス。恒等mapの下で物理アドレスとして使う。
    fn base(&self) -> usize {
        self as *const Self as usize
    }
}

// kernelは領域をframe poolの1 pageへ置く。4 KiBを超えると隣のframeを
// 壊すため、buildの時点で止める。1 pageにちょうど重なることは型の
// `align(4096)`が保証し、Rustの参照は必ず型の整列を満たすため、`init`は
// 実行時に整列を検査しない。
const _: () = assert!(core::mem::size_of::<VirtioRegion>() == 4096);
const _: () = assert!(core::mem::align_of::<VirtioRegion>() == 4096);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtioError {
    BadMagic,
    UnsupportedVersion(u32),
    NotBlockDevice(u32),
    FeatureRejected,
    QueueTooSmall,
    /// requestしたsectorがdeviceの容量を超えた。
    BadLba,
    /// deviceが上限回数のpoll内に応じなかった。resetの完了、used ringの
    /// 前進、config読み取りの`ConfigGeneration`の一致のいずれかである。
    Timeout,
    /// requestをqueueへ投入済みだが短期の完了待機でusedが進まなかった。
    /// process実行窓だけが返し、callerは同じsyscallを再試行する。
    WouldBlock,
    /// deviceがqueueへ期待と違うdescriptor idを返した。
    BadUsedId(u32),
    /// request status byteが0以外 (1=IOERR, 2=UNSUPPORTED)。
    DeviceStatus(u8),
}

impl From<crate::virtio::InitError> for VirtioError {
    fn from(error: crate::virtio::InitError) -> Self {
        match error {
            crate::virtio::InitError::BadMagic => Self::BadMagic,
            crate::virtio::InitError::UnsupportedVersion(version) => {
                Self::UnsupportedVersion(version)
            }
            crate::virtio::InitError::WrongDeviceId(id) => Self::NotBlockDevice(id),
            crate::virtio::InitError::Timeout => Self::Timeout,
        }
    }
}

/// queueへ投入してまだused ringへ戻っていないrequest。
#[derive(Clone, Copy)]
struct PendingRequest {
    lba: u32,
    write: bool,
}

/// used ringから回収した完了。`region.data`は次のsubmitで上書きされる
/// まで保持されるため、readの完了dataはここを指して再利用できる。
#[derive(Clone, Copy)]
struct DoneRequest {
    lba: u32,
    write: bool,
    status: u8,
    used_id: u32,
}

pub struct VirtioBlk<M: Mmio, R: DerefMut<Target = VirtioRegion>> {
    mmio: M,
    region: R,
    queue_len: u16,
    capacity: u64,
    next_avail: u16,
    last_used: u16,
    in_flight: Option<PendingRequest>,
    done: Option<DoneRequest>,
}

impl<M: Mmio, R: DerefMut<Target = VirtioRegion>> VirtioBlk<M, R> {
    /// virtioの初期化手順を実行する。失敗時は`region`をdropし、
    /// 呼び出し側の所有権型 (frame wrapper等) が供給元へ返す。
    pub fn init(mut mmio: M, region: R) -> Result<Self, VirtioError> {
        crate::virtio::begin_init(&mut mmio, DEVICE_ID_BLOCK)?;

        // feature negotiation: VERSION_1だけを要求する。
        mmio.write32(reg::DEVICE_FEATURES_SEL, 0);
        let _features_lo = mmio.read32(reg::DEVICE_FEATURES);
        mmio.write32(reg::DEVICE_FEATURES_SEL, 1);
        let features_hi = mmio.read32(reg::DEVICE_FEATURES);
        if features_hi & FEATURE_VERSION_1_HI == 0 {
            return Err(VirtioError::FeatureRejected);
        }
        mmio.write32(reg::DRIVER_FEATURES_SEL, 0);
        mmio.write32(reg::DRIVER_FEATURES, 0);
        mmio.write32(reg::DRIVER_FEATURES_SEL, 1);
        mmio.write32(reg::DRIVER_FEATURES, FEATURE_VERSION_1_HI);
        mmio.write32(reg::STATUS, STATUS_ACK | STATUS_DRIVER | STATUS_FEATURES_OK);
        if mmio.read32(reg::STATUS) & STATUS_FEATURES_OK == 0 {
            return Err(VirtioError::FeatureRejected);
        }

        // queue 0を登録する。requestには3 descあれば足りる。
        let region_ref: &VirtioRegion = &region;
        let queue_len = crate::virtio::setup_queue(
            &mut mmio,
            0,
            region_ref.desc.as_ptr(),
            &region_ref.avail,
            &region_ref.used,
            3,
        )
        .ok_or(VirtioError::QueueTooSmall)?;

        // block config: capacity (sectors) が先頭8 byte。64-bit fieldは
        // 32-bit幅で2回に分けて読むため、間のresizeを`read_config`で弾く。
        let capacity = crate::virtio::read_config(&mmio, |mmio| {
            mmio.read32(reg::CONFIG) as u64 | (mmio.read32(reg::CONFIG + 4) as u64) << 32
        })
        .ok_or(VirtioError::Timeout)?;

        mmio.write32(
            reg::STATUS,
            STATUS_ACK | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );

        Ok(Self {
            mmio,
            region,
            queue_len,
            capacity,
            next_avail: 0,
            last_used: 0,
            in_flight: None,
            done: None,
        })
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.capacity
    }

    /// used ringの完了があれば`done`へ回収して`in_flight`を下ろす。
    /// `in_flight`が無いか完了が未着のときは何もしない。
    /// `true`は「submit可能な状態」を意味する。
    fn try_drain_completion(&mut self) -> bool {
        if self.in_flight.is_none() {
            return true;
        }
        let used_idx = unsafe { core::ptr::read_volatile(&raw const self.region.used.idx) };
        if used_idx == self.last_used {
            return false;
        }
        // deviceのdata/status書き込みを読む前に完了を確定する。
        fence(Ordering::Acquire);
        let Some(pending) = self.in_flight else {
            return true;
        };
        let elem = unsafe {
            core::ptr::read_volatile(
                &raw const self.region.used.elems[(self.last_used % self.queue_len) as usize],
            )
        };
        self.last_used = self.last_used.wrapping_add(1);
        // device側のinterrupt statusはここでackしない。lineを下げるのは
        // PLIC claim側 (`ack_irq_source`) の仕事であり、ここで下げると
        // used ringのpollが割り込み配送に必ず勝ってpendingを観測できない。
        // PLIC無しのmachineではstatus bitが立ち続けるが、完了判定はused
        // ringだけを見るためpolling経路へ影響しない。
        self.done = Some(DoneRequest {
            lba: pending.lba,
            write: pending.write,
            status: unsafe { core::ptr::read_volatile(&raw const self.region.status) },
            used_id: elem.id,
        });
        self.in_flight = None;
        true
    }

    /// `done`の内容を検査して結果へ写像する。used idはdesc headの0、
    /// statusは`BLK_STATUS_OK`を要求する。
    fn check_done(&self, done: DoneRequest) -> Result<(), VirtioError> {
        if done.used_id != 0 {
            return Err(VirtioError::BadUsedId(done.used_id));
        }
        if done.status != BLK_STATUS_OK {
            return Err(VirtioError::DeviceStatus(done.status));
        }
        Ok(())
    }

    /// `in_flight`の完了を最大`limit`回pollして回収する。回収できたか、
    /// 元々in-flightが無ければ`true`。
    fn poll_completion(&mut self, limit: u32) -> bool {
        (0..limit).any(|_| self.try_drain_completion())
    }

    /// 前のrequestがdeviceに残っていれば、その完了を回収してから次へ進む。
    /// desc chainとdata bufferはrequest間で共有のため、完了を回収するまで
    /// 次のrequestを流せず、data bufferも書き換えられない。
    /// process実行窓では待たずに`WouldBlock`を返し、used-buffer割り込みで
    /// 起きた再試行に任せる。それ以外の文脈（FSを変更するopやkernel
    /// shell）には退避先が無いため、別processの読み込みが残っていても
    /// 自分のrequestと同じく`POLL_LIMIT`まで待ち、来なければ`Timeout`を返す。
    /// 回収した別processの完了は`done`に残り、次のsubmitが破棄する。
    /// 寝ているprocessは、割り込みで起きた再試行で同じrequestを流し直す。
    fn wait_for_previous(&mut self) -> Result<(), VirtioError> {
        if IO_BLOCK_ALLOWED.load(Ordering::Relaxed) {
            if self.try_drain_completion() {
                Ok(())
            } else {
                Err(VirtioError::WouldBlock)
            }
        } else if self.poll_completion(POLL_LIMIT) {
            Ok(())
        } else {
            Err(VirtioError::Timeout)
        }
    }

    /// request header + data + statusの3-desc chainをqueueへ流し、
    /// used ringの完了をboundedに待つ。`request_type`はIN(読み)または
    /// OUT(書き)で、OUTの場合はdata descをdevice-readableにするため
    /// `DESC_WRITE`を外す。直前に回収した完了が同じsectorの読み込みなら
    /// descを再投入せずそのまま結果を返す。完了が短期poll内に来ない場合は、
    /// process実行窓では`WouldBlock`（再試行で回収）、それ以外では
    /// `POLL_LIMIT`まで待って`Timeout`を返す。
    fn submit_sector_request(&mut self, lba: u32, request_type: u32) -> Result<(), VirtioError> {
        // 前のin-flightが未完了のまま残っている間はdesc chainを再利用
        // できない。
        self.wait_for_previous()?;
        // RV32ではOUT request自体がcfg除外されるため`BLK_REQUEST_OUT`は
        // 未定義であり、IN以外=writeで判定する。
        let write = request_type != BLK_REQUEST_IN;
        // 再試行が回収してよいのは読み込みの完了だけである。書き込みは
        // 同じdataを流し直しても害が無いため常に流し直す。残っている
        // 書き込みの完了は`Timeout`で諦めた前の書き込みのものかもしれず、
        // 今回のdataがdeviceへ渡った証拠にならない。
        if let Some(done) = self.done.take()
            && !write
            && !done.write
            && done.lba == lba
        {
            return self.check_done(done);
        }
        // 別requestの完了は破棄する。sector読み書きは冪等なので、
        // 本来のcallerが再試行時に同じ要求を投げ直せば済む。
        let base = self.region.base();
        let data_flags = if request_type == BLK_REQUEST_IN {
            DESC_NEXT | DESC_WRITE
        } else {
            DESC_NEXT
        };
        unsafe {
            core::ptr::write_volatile(
                &raw mut self.region.request,
                RequestHeader {
                    request_type,
                    reserved: 0,
                    sector: u64::from(lba),
                },
            );
            core::ptr::write_volatile(
                &raw mut self.region.desc[0],
                Desc {
                    addr: (base + offset_of!(VirtioRegion, request)) as u64,
                    len: 16,
                    flags: DESC_NEXT,
                    next: 1,
                },
            );
            core::ptr::write_volatile(
                &raw mut self.region.desc[1],
                Desc {
                    addr: (base + offset_of!(VirtioRegion, data)) as u64,
                    len: 512,
                    flags: data_flags,
                    next: 2,
                },
            );
            core::ptr::write_volatile(
                &raw mut self.region.desc[2],
                Desc {
                    addr: (base + offset_of!(VirtioRegion, status)) as u64,
                    len: 1,
                    flags: DESC_WRITE,
                    next: 0,
                },
            );
            core::ptr::write_volatile(&raw mut self.region.status, 0xff);
            core::ptr::write_volatile(
                &raw mut self.region.avail.ring[(self.next_avail % self.queue_len) as usize],
                0,
            );
        }
        // desc/buffer更新をavail idx公開の前にdeviceへ見せる。
        fence(Ordering::Release);
        unsafe {
            core::ptr::write_volatile(
                &raw mut self.region.avail.idx,
                self.next_avail.wrapping_add(1),
            );
        }
        self.next_avail = self.next_avail.wrapping_add(1);
        // MMIO notifyがavail更新より先にdeviceへ届かないようにする。
        fence(Ordering::SeqCst);
        self.mmio.write32(reg::QUEUE_NOTIFY, 0);
        self.in_flight = Some(PendingRequest { lba, write });

        // process実行窓では短期pollで諦めて`WouldBlock`を返し、deviceの
        // used-buffer割り込みで起きた再試行が`in_flight`の完了を回収する。
        // それ以外では従来どおりboundedに待つ。
        let blocking = IO_BLOCK_ALLOWED.load(Ordering::Relaxed);
        let limit = if blocking {
            QUICK_POLL_LIMIT
        } else {
            POLL_LIMIT
        };
        if !self.poll_completion(limit) {
            // `in_flight`は残したまま返し、再試行のdrainが完了を拾う。
            return Err(if blocking {
                VirtioError::WouldBlock
            } else {
                VirtioError::Timeout
            });
        }
        let Some(done) = self.done.take() else {
            return Err(VirtioError::Timeout);
        };
        self.check_done(done)?;
        Ok(())
    }
}

impl<M: Mmio, R: DerefMut<Target = VirtioRegion>> SectorReader for VirtioBlk<M, R> {
    type Error = VirtioError;

    fn read_sector(&mut self, lba: u32, destination: &mut [u8; 512]) -> Result<(), VirtioError> {
        if u64::from(lba) >= self.capacity {
            return Err(VirtioError::BadLba);
        }
        self.submit_sector_request(lba, BLK_REQUEST_IN)?;
        destination.copy_from_slice(&self.region.data);
        Ok(())
    }
}

#[cfg(not(target_arch = "riscv32"))]
impl<M: Mmio, R: DerefMut<Target = VirtioRegion>> crate::storage::SectorWriter for VirtioBlk<M, R> {
    fn write_sector(&mut self, lba: u32, source: &[u8; 512]) -> Result<(), VirtioError> {
        if u64::from(lba) >= self.capacity {
            return Err(VirtioError::BadLba);
        }
        // data bufferはrequest間で共有のため、前のin-flight requestが残る間に
        // copyするとdeviceが新dataを旧requestへ書き込み得る。submitの入口
        // と同じ待機をcopyの前にも行う。
        self.wait_for_previous()?;
        self.region.data.copy_from_slice(source);
        self.submit_sector_request(lba, BLK_REQUEST_OUT)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::cell::Cell;
    use std::alloc::{Layout, alloc_zeroed, dealloc};
    use std::vec::Vec;

    use super::{Mmio, VirtioBlk, VirtioError, VirtioRegion, reg};
    use crate::storage::SectorReader;

    /// `TestRegion`が遅れて完了させた読み込みのdata。
    const LATE_READ_FILL: u8 = 0xa5;

    /// host test用の4 KiB整列領域。deviceがDMA先として解釈するため、
    /// `VirtioRegion`の型整列 (4 KiB) をLayoutでも保証する。
    struct TestRegion {
        ptr: *mut VirtioRegion,
        /// `Some(n)`なら、regionをさらにn回参照した次の参照の直前に、
        /// deviceに残っているrequestを完了させる。driverはused ringを
        /// pollするたびにregionを参照するため、「待っている途中で別process
        /// のrequestが終わる」順序をthread無しで決まった形に再現できる。
        complete_after: Cell<Option<u32>>,
    }

    impl TestRegion {
        fn new() -> Self {
            let layout =
                Layout::from_size_align(core::mem::size_of::<VirtioRegion>(), 4096).unwrap();
            let ptr = unsafe { alloc_zeroed(layout) } as *mut VirtioRegion;
            assert!(!ptr.is_null());
            Self {
                ptr,
                complete_after: Cell::new(None),
            }
        }

        /// regionを参照するたびに呼び、`complete_after`を数える。完了させる
        /// requestが読み込みなら、実deviceと同じくdata bufferへ
        /// `LATE_READ_FILL`を書いてからstatusとused ringを進める。
        fn tick(&self) {
            match self.complete_after.get() {
                None => {}
                Some(0) => {
                    self.complete_after.set(None);
                    unsafe {
                        if (*self.ptr).request.request_type == super::BLK_REQUEST_IN {
                            (*self.ptr).data = [LATE_READ_FILL; 512];
                        }
                        (*self.ptr).status = super::BLK_STATUS_OK;
                        let used = &raw mut (*self.ptr).used;
                        let idx = (*used).idx;
                        (*used).elems[(idx % super::QUEUE_LEN as u16) as usize] =
                            super::UsedElem { id: 0, len: 1 };
                        (*used).idx = idx.wrapping_add(1);
                    }
                }
                Some(n) => self.complete_after.set(Some(n - 1)),
            }
        }
    }

    impl core::ops::Deref for TestRegion {
        type Target = VirtioRegion;
        fn deref(&self) -> &VirtioRegion {
            self.tick();
            unsafe { &*self.ptr }
        }
    }

    impl core::ops::DerefMut for TestRegion {
        fn deref_mut(&mut self) -> &mut VirtioRegion {
            self.tick();
            unsafe { &mut *self.ptr }
        }
    }

    impl Drop for TestRegion {
        fn drop(&mut self) {
            let layout =
                Layout::from_size_align(core::mem::size_of::<VirtioRegion>(), 4096).unwrap();
            unsafe { dealloc(self.ptr as *mut u8, layout) };
        }
    }

    /// register fileとqueue消化を真似るfake device。QUEUE_NOTIFYへのwriteで
    /// guestのdesc chainを解釈し、data/statusを書き戻してused ringを進める。
    struct FakeDevice {
        regs: [u32; 64],
        /// config空間先頭のcapacity (sector数)。driverが読むfieldはこれだけ。
        capacity: Cell<u64>,
        /// `ConfigGeneration`の値。capacityを書き換えるたびに進める。
        config_generation: Cell<u32>,
        /// `Some(new)`なら、次にcapacityの上位wordが読まれる直前に
        /// capacityを`new`へ変える (QEMUの`block_resize`に相当)。
        resize_on_hi_read: Cell<Option<u64>>,
        /// `ConfigGeneration`を読むたびに値を変え、configが落ち着かない
        /// deviceを真似る。
        unstable_generation: bool,
        magic: u32,
        version: u32,
        device_id: u32,
        features_lo: u32,
        features_hi: u32,
        queue_num_max: u32,
        accept_features_ok: bool,
        device_features_sel: u32,
        driver_features_sel: u32,
        /// driverが受け取ったfeature。indexは`DRIVER_FEATURES_SEL`の値。
        driver_features: [u32; 2],
        /// STATUSへ書かれた値の履歴。
        status_writes: Vec<u32>,
        /// `QUEUE_NUM`へ書かれたqueue長。avail/used ringのslotはこれで巡る。
        queue_num: usize,
        /// QUEUE_NOTIFYの回数。deviceへ流れたrequestの数に等しい。
        notifies: usize,
        desc_addr: usize,
        driver_addr: usize,
        device_addr: usize,
        sector_data: Vec<u8>,
        result_status: u8,
        /// 設定すると、完了のused idをchain先頭のdesc番号ではなくこの値にする。
        bad_used_id: Option<u32>,
        never_complete: bool,
    }

    impl FakeDevice {
        fn new(capacity: u64) -> Self {
            Self {
                regs: [0; 64],
                capacity: Cell::new(capacity),
                config_generation: Cell::new(0),
                resize_on_hi_read: Cell::new(None),
                unstable_generation: false,
                magic: super::MMIO_MAGIC,
                version: super::MMIO_VERSION,
                device_id: super::DEVICE_ID_BLOCK,
                features_lo: 0,
                features_hi: super::FEATURE_VERSION_1_HI,
                queue_num_max: super::QUEUE_LEN as u32,
                accept_features_ok: true,
                device_features_sel: 0,
                driver_features_sel: 0,
                driver_features: [0; 2],
                status_writes: Vec::new(),
                queue_num: 0,
                notifies: 0,
                desc_addr: 0,
                driver_addr: 0,
                device_addr: 0,
                sector_data: std::vec![0u8; 512],
                result_status: 0,
                bad_used_id: None,
                never_complete: false,
            }
        }

        /// QUEUE_NOTIFYを受けたdevice。driverは1本のdesc chainを使い回す
        /// ため、未完了のrequestが残る間に次をnotifyするのは、deviceが
        /// 処理中のchainを書き換える誤りである。DRIVER_OKより前のnotifyも
        /// virtioの規則 (3.1.1) に反する。
        fn notify(&mut self) {
            assert_ne!(
                self.regs[reg::STATUS / 4] & super::STATUS_DRIVER_OK,
                0,
                "notified before DRIVER_OK"
            );
            self.notifies += 1;
            unsafe {
                let avail = &*(self.driver_addr as *const super::AvailRing);
                let used = &*(self.device_addr as *const super::UsedRing);
                assert_eq!(
                    avail.idx.wrapping_sub(used.idx),
                    1,
                    "notified while an earlier request was still in flight"
                );
            }
            self.complete_request();
        }

        /// 残っているrequestを1件処理する。requestは1件ずつしか流れない
        /// ため、その位置はavail ringのうちused idxが指すslotである。
        /// chain先頭のdesc番号をslotから読み、`next`をたどって3 descを解く。
        fn complete_request(&mut self) {
            if self.never_complete {
                return;
            }
            unsafe {
                let avail = &*(self.driver_addr as *const super::AvailRing);
                let used = &mut *(self.device_addr as *mut super::UsedRing);
                let descs = &*(self.desc_addr as *const [super::Desc; super::QUEUE_LEN]);
                assert_eq!(
                    avail.idx.wrapping_sub(used.idx),
                    1,
                    "no request to complete"
                );
                let slot = used.idx as usize % self.queue_num;
                let head = usize::from(avail.ring[slot]);
                // driverが書かないまま公開したslotは、desc tableの外を指す。
                assert!(head < self.queue_num, "avail slot {slot} holds desc {head}");
                let request = descs[head];
                let data = descs[usize::from(request.next)];
                let status = descs[usize::from(data.next)];
                let header = &*(request.addr as *const super::RequestHeader);

                assert_eq!(request.flags, super::DESC_NEXT);
                assert_eq!(request.len, 16);
                assert_eq!(status.flags, super::DESC_WRITE);
                assert_eq!(status.len, 1);
                match header.request_type {
                    super::BLK_REQUEST_IN => {
                        assert_eq!(data.flags, super::DESC_NEXT | super::DESC_WRITE);
                        assert_eq!(data.len, 512);
                        core::ptr::copy_nonoverlapping(
                            self.sector_data.as_ptr(),
                            data.addr as *mut u8,
                            512,
                        );
                    }
                    #[cfg(not(target_arch = "riscv32"))]
                    super::BLK_REQUEST_OUT => {
                        assert_eq!(data.flags, super::DESC_NEXT);
                        assert_eq!(data.len, 512);
                        core::ptr::copy_nonoverlapping(
                            data.addr as *const u8,
                            self.sector_data.as_mut_ptr(),
                            512,
                        );
                    }
                    other => panic!("unexpected request type {other}"),
                }
                *(status.addr as *mut u8) = self.result_status;

                used.elems[slot] = super::UsedElem {
                    id: self.bad_used_id.unwrap_or(head as u32),
                    len: 512 + 17,
                };
                used.idx = used.idx.wrapping_add(1);
                self.regs[reg::INTERRUPT_STATUS / 4] = 1;
            }
        }
    }

    impl Mmio for FakeDevice {
        fn read32(&self, offset: usize) -> u32 {
            match offset {
                reg::MAGIC => self.magic,
                reg::VERSION => self.version,
                reg::DEVICE_ID => self.device_id,
                reg::DEVICE_FEATURES => {
                    if self.device_features_sel == 0 {
                        self.features_lo
                    } else {
                        self.features_hi
                    }
                }
                reg::QUEUE_NUM_MAX => self.queue_num_max,
                reg::STATUS => self.regs[reg::STATUS / 4],
                reg::INTERRUPT_STATUS => self.regs[reg::INTERRUPT_STATUS / 4],
                reg::CONFIG_GENERATION => {
                    let generation = self.config_generation.get();
                    if self.unstable_generation {
                        self.config_generation.set(generation.wrapping_add(1));
                    }
                    generation
                }
                reg::CONFIG => self.capacity.get() as u32,
                o if o == reg::CONFIG + 4 => {
                    if let Some(capacity) = self.resize_on_hi_read.take() {
                        self.capacity.set(capacity);
                        self.config_generation
                            .set(self.config_generation.get().wrapping_add(1));
                    }
                    (self.capacity.get() >> 32) as u32
                }
                // capacity以外のfieldはfeatureに依存し、driverは交渉しない。
                o if o > reg::CONFIG => panic!("read of unnegotiated config field {o:#x}"),
                _ => 0,
            }
        }

        fn read8(&self, offset: usize) -> u8 {
            panic!("8-bit read at {offset:#x}: virtio-blk reads only the 64-bit capacity");
        }

        fn write32(&mut self, offset: usize, value: u32) {
            match offset {
                reg::STATUS => {
                    self.status_writes.push(value);
                    // driverはstatus bitを落としてはならない (2.1.1)。0の
                    // writeだけがresetである。
                    let current = self.regs[reg::STATUS / 4];
                    assert!(
                        value == 0 || value & current == current,
                        "status {value:#x} clears bits of {current:#x}"
                    );
                    // FEATURES_OKを立てようとして受理不能なfeatureを要求した
                    // 場合はdeviceがFEATURES_OKを落とす。
                    let mut stored = value;
                    if value & super::STATUS_FEATURES_OK != 0 && !self.accept_features_ok {
                        stored &= !super::STATUS_FEATURES_OK;
                    }
                    self.regs[reg::STATUS / 4] = stored;
                }
                reg::DEVICE_FEATURES_SEL => self.device_features_sel = value,
                reg::DRIVER_FEATURES_SEL => self.driver_features_sel = value,
                reg::DRIVER_FEATURES => {
                    assert_eq!(
                        self.regs[reg::STATUS / 4] & super::STATUS_FEATURES_OK,
                        0,
                        "features were written after FEATURES_OK"
                    );
                    self.driver_features[self.driver_features_sel as usize] = value;
                }
                reg::QUEUE_DESC_LO => {
                    self.desc_addr = (self.desc_addr & !0xffff_ffff) | value as usize;
                }
                reg::QUEUE_DRIVER_LO => {
                    self.driver_addr = (self.driver_addr & !0xffff_ffff) | value as usize;
                }
                reg::QUEUE_DEVICE_LO => {
                    self.device_addr = (self.device_addr & !0xffff_ffff) | value as usize;
                }
                reg::QUEUE_DESC_HI => {
                    self.desc_addr = (self.desc_addr & 0xffff_ffff) | (value as usize) << 32;
                }
                reg::QUEUE_DRIVER_HI => {
                    self.driver_addr = (self.driver_addr & 0xffff_ffff) | (value as usize) << 32;
                }
                reg::QUEUE_DEVICE_HI => {
                    self.device_addr = (self.device_addr & 0xffff_ffff) | (value as usize) << 32;
                }
                reg::QUEUE_NUM => {
                    // split virtqueueの長さは2の冪で、deviceの最大以下である。
                    assert!(
                        value.is_power_of_two() && value <= self.queue_num_max,
                        "queue length {value} for a device maximum of {}",
                        self.queue_num_max
                    );
                    self.queue_num = value as usize;
                }
                reg::QUEUE_READY => {}
                reg::QUEUE_SEL => {}
                reg::INTERRUPT_ACK => self.regs[reg::INTERRUPT_STATUS / 4] &= !value,
                reg::QUEUE_NOTIFY => self.notify(),
                _ => {}
            }
        }
    }

    fn device_and_region() -> (FakeDevice, TestRegion) {
        (FakeDevice::new(4096), TestRegion::new())
    }

    // Catches skipping a handshake step, leaving FEATURES_OK unset, or never
    // polling the used ring to completion.
    #[test]
    fn init_negotiates_and_read_sector_returns_device_data() {
        let (mut device, region) = device_and_region();
        for (i, byte) in device.sector_data.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        let mut blk = VirtioBlk::init(device, region).unwrap();
        assert_eq!(blk.capacity_sectors(), 4096);

        let mut buf = [0u8; 512];
        blk.read_sector(0, &mut buf).unwrap();
        assert_eq!(buf[0], 0);
        assert_eq!(buf[250], 250);
        assert_eq!(buf[511], (511 % 251) as u8);
    }

    // Catches wrapping logic that forgets ring slots advance independently of
    // the descriptor head used per request.
    #[test]
    fn consecutive_reads_advance_avail_and_used_indices() {
        let (device, region) = device_and_region();
        let mut blk = VirtioBlk::init(device, region).unwrap();

        for _ in 0..3 {
            let mut buf = [0u8; 512];
            blk.read_sector(7, &mut buf).unwrap();
        }
        let avail_idx = unsafe { core::ptr::read_volatile(&raw const blk.region.avail.idx) };
        let used_idx = unsafe { core::ptr::read_volatile(&raw const blk.region.used.idx) };
        assert_eq!(avail_idx, 3);
        assert_eq!(used_idx, 3);
    }

    // Catches accepting a device with a corrupt register file.
    #[test]
    fn init_rejects_bad_magic_version_and_non_block_devices() {
        let (mut device, region) = device_and_region();
        device.magic = 0;
        assert_eq!(
            VirtioBlk::init(device, region).err().unwrap(),
            VirtioError::BadMagic
        );

        let (mut device, region) = device_and_region();
        device.version = 1;
        assert_eq!(
            VirtioBlk::init(device, region).err().unwrap(),
            VirtioError::UnsupportedVersion(1)
        );

        let (mut device, region) = device_and_region();
        device.device_id = 4; // RNG
        assert_eq!(
            VirtioBlk::init(device, region).err().unwrap(),
            VirtioError::NotBlockDevice(4)
        );
    }

    // Catches negotiating legacy-only devices or ignoring a FEATURES_OK
    // rejection.
    #[test]
    fn init_rejects_missing_version_1_and_failed_features_ok() {
        let (mut device, region) = device_and_region();
        device.features_hi = 0;
        assert_eq!(
            VirtioBlk::init(device, region).err().unwrap(),
            VirtioError::FeatureRejected
        );

        let (mut device, region) = device_and_region();
        device.accept_features_ok = false;
        assert_eq!(
            VirtioBlk::init(device, region).err().unwrap(),
            VirtioError::FeatureRejected
        );
    }

    // Catches requesting a descriptor chain the queue cannot hold.
    #[test]
    fn init_rejects_a_queue_too_small_for_a_request() {
        let (mut device, region) = device_and_region();
        device.queue_num_max = 2;
        assert_eq!(
            VirtioBlk::init(device, region).err().unwrap(),
            VirtioError::QueueTooSmall
        );
    }

    // Catches dropping either word of the 64-bit capacity or reading the high
    // word from the wrong offset.
    #[test]
    fn init_reads_both_words_of_a_64_bit_capacity() {
        let blk = VirtioBlk::init(FakeDevice::new(0x2_0000_0010), TestRegion::new()).unwrap();
        assert_eq!(blk.capacity_sectors(), 0x2_0000_0010);
    }

    // Catches reading the capacity's two words without checking
    // ConfigGeneration: a resize between them yields a size the disk never had.
    #[test]
    fn init_rereads_a_capacity_resized_between_its_two_words() {
        let device = FakeDevice::new(0xffff_ffff);
        device.resize_on_hi_read.set(Some(0x1_0000_0000));
        let blk = VirtioBlk::init(device, TestRegion::new()).unwrap();
        assert_eq!(blk.capacity_sectors(), 0x1_0000_0000);
    }

    // Catches a skipped or merged status step, or the driver accepting
    // features it does not use: against a device offering every feature bit,
    // init walks reset, ACKNOWLEDGE, DRIVER, FEATURES_OK and DRIVER_OK in
    // order and accepts only VERSION_1.
    #[test]
    fn init_steps_through_status_and_accepts_only_version_1() {
        let (mut device, region) = device_and_region();
        device.features_lo = u32::MAX;
        device.features_hi = u32::MAX;
        let blk = VirtioBlk::init(device, region).unwrap();
        let ack_driver = super::STATUS_ACK | super::STATUS_DRIVER;
        assert_eq!(
            blk.mmio.status_writes,
            [
                0,
                super::STATUS_ACK,
                ack_driver,
                ack_driver | super::STATUS_FEATURES_OK,
                ack_driver | super::STATUS_FEATURES_OK | super::STATUS_DRIVER_OK,
            ]
        );
        assert_eq!(blk.mmio.driver_features, [0, super::FEATURE_VERSION_1_HI]);
        assert_eq!(blk.mmio.queue_num, super::QUEUE_LEN);
    }

    // Catches ring slots computed from QUEUE_LEN or the device maximum
    // instead of the registered queue length: a device offering 6 entries
    // gets a 4-entry queue, and six reads wrap its avail and used slots.
    #[test]
    fn requests_wrap_a_queue_shorter_than_queue_len() {
        let (mut device, mut region) = device_and_region();
        device.queue_num_max = 6;
        // 前の利用者が残した値に見立てて、avail ringを埋めておく。
        region.avail.ring = [u16::MAX; super::QUEUE_LEN];
        let mut blk = VirtioBlk::init(device, region).unwrap();
        assert_eq!(blk.mmio.queue_num, 4);

        let mut buf = [0u8; 512];
        for _ in 0..6 {
            blk.read_sector(1, &mut buf).unwrap();
        }
        assert_eq!(blk.mmio.notifies, 6);
        let used_idx = unsafe { core::ptr::read_volatile(&raw const blk.region.used.idx) };
        assert_eq!(used_idx, 6);
    }

    // Catches checking a completion from the wrong used-ring slot: after a
    // completion with a bad id in slot 0, the next request completes in
    // slot 1 and only that completion decides its result.
    #[test]
    fn a_bad_completion_does_not_fail_the_next_request() {
        let (mut device, region) = device_and_region();
        device.bad_used_id = Some(5);
        let mut blk = VirtioBlk::init(device, region).unwrap();
        let mut buf = [0u8; 512];
        assert_eq!(blk.read_sector(0, &mut buf), Err(VirtioError::BadUsedId(5)));

        blk.mmio.bad_used_id = None;
        assert_eq!(blk.read_sector(0, &mut buf), Ok(()));
        assert_eq!(blk.mmio.notifies, 2);
    }

    // Catches retrying forever when the device keeps changing its config.
    #[test]
    fn init_times_out_when_the_config_generation_never_settles() {
        let (mut device, region) = device_and_region();
        device.unstable_generation = true;
        assert_eq!(
            VirtioBlk::init(device, region).err().unwrap(),
            VirtioError::Timeout
        );
    }

    // Catches reading past the reported capacity or skipping the status byte.
    #[test]
    fn read_sector_bounds_lba_and_propagates_device_status() {
        let (device, region) = device_and_region();
        let mut blk = VirtioBlk::init(device, region).unwrap();
        let mut buf = [0u8; 512];
        assert_eq!(blk.read_sector(4096, &mut buf), Err(VirtioError::BadLba));

        let (mut device, region) = device_and_region();
        device.result_status = 1; // VIRTIO_BLK_S_IOERR
        let mut blk = VirtioBlk::init(device, region).unwrap();
        assert_eq!(
            blk.read_sector(0, &mut buf),
            Err(VirtioError::DeviceStatus(1))
        );
    }

    // Catches a write that marks the data descriptor device-writable, sends
    // the wrong sector data, or ignores the device's status byte.
    #[cfg(not(target_arch = "riscv32"))]
    #[test]
    fn write_sector_sends_device_readable_data_and_propagates_device_status() {
        use crate::storage::SectorWriter;

        let (device, region) = device_and_region();
        let mut blk = VirtioBlk::init(device, region).unwrap();
        let mut source = [0u8; 512];
        for (index, byte) in source.iter_mut().enumerate() {
            *byte = (index % 241) as u8;
        }
        assert_eq!(blk.write_sector(4096, &source), Err(VirtioError::BadLba));
        blk.write_sector(3, &source).unwrap();
        assert_eq!(blk.mmio.sector_data, source);
        assert!(blk.in_flight.is_none());

        let (mut device, region) = device_and_region();
        device.result_status = 2; // VIRTIO_BLK_S_UNSUPP
        let mut blk = VirtioBlk::init(device, region).unwrap();
        assert_eq!(
            blk.write_sector(0, &source),
            Err(VirtioError::DeviceStatus(2))
        );
    }

    /// `IO_BLOCK_ALLOWED`を触るtest同士を直列化する。完了しないrequestを
    /// 持つtestは`WouldBlock`/`Timeout`のどちらが返るかflagに依存するため、
    /// 並行実行の窓を閉じる。
    static IO_BLOCK_FLAG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// `IO_BLOCK_FLAG_LOCK`を取り、flagを既定のfalseへ戻す。flagを立てた
    /// まま失敗したtestがあっても、後続のtestは巻き込まれずに走る。
    fn lock_io_block_flag() -> std::sync::MutexGuard<'static, ()> {
        let guard = IO_BLOCK_FLAG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        super::set_io_block_allowed(false);
        guard
    }

    // Catches a missing poll bound or a missing used-id validation.
    #[test]
    fn read_sector_times_out_and_validates_used_id() {
        let _flag_lock = lock_io_block_flag();
        let (mut device, region) = device_and_region();
        device.never_complete = true;
        let mut blk = VirtioBlk::init(device, region).unwrap();
        let mut buf = [0u8; 512];
        assert_eq!(blk.read_sector(0, &mut buf), Err(VirtioError::Timeout));

        let (mut device, region) = device_and_region();
        device.bad_used_id = Some(5);
        let mut blk = VirtioBlk::init(device, region).unwrap();
        assert_eq!(blk.read_sector(0, &mut buf), Err(VirtioError::BadUsedId(5)));
    }

    // Catches a WouldBlock submission dropping its in-flight request, or a
    // retry forgetting to drain the same completion before resubmitting.
    #[test]
    fn blocked_read_collects_the_in_flight_completion_on_retry() {
        let _flag_lock = lock_io_block_flag();
        let (mut device, region) = device_and_region();
        for (i, byte) in device.sector_data.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        device.never_complete = true;
        let mut blk = VirtioBlk::init(device, region).unwrap();
        super::set_io_block_allowed(true);
        let mut buf = [0u8; 512];
        assert_eq!(blk.read_sector(0, &mut buf), Err(VirtioError::WouldBlock));
        assert!(blk.in_flight.is_some());

        // deviceが遅れて完了した振る舞いをさせ、retryが完了を回収する。
        blk.mmio.never_complete = false;
        blk.mmio.complete_request();
        assert_eq!(blk.read_sector(0, &mut buf), Ok(()));
        assert_eq!(buf[250], 250);
        assert!(blk.in_flight.is_none());
        // retryは回収した完了を使い、同じrequestを流し直さない。
        assert_eq!(blk.mmio.notifies, 1);
        super::set_io_block_allowed(false);
    }

    // Catches a write taking a parked read's completion of the same sector
    // as its own, which returns success without sending the data.
    #[test]
    fn write_after_a_parked_read_of_the_same_sector_sends_its_data() {
        use crate::storage::SectorWriter;

        let _flag_lock = lock_io_block_flag();
        let (mut device, region) = device_and_region();
        device.never_complete = true;
        let mut blk = VirtioBlk::init(device, region).unwrap();
        super::set_io_block_allowed(true);
        let mut buf = [0u8; 512];
        assert_eq!(blk.read_sector(3, &mut buf), Err(VirtioError::WouldBlock));
        super::set_io_block_allowed(false);

        blk.mmio.never_complete = false;
        blk.mmio.complete_request();
        let source = [0x5au8; 512];
        assert_eq!(blk.write_sector(3, &source), Ok(()));
        assert_eq!(blk.mmio.sector_data, source);
        assert_eq!(blk.mmio.notifies, 2);
    }

    // Catches io_block_allowed reporting a fixed value instead of the flag
    // that without_io_block saves and restores.
    #[test]
    fn io_block_allowed_reports_the_flag_last_set() {
        let _flag_lock = lock_io_block_flag();
        super::set_io_block_allowed(true);
        assert!(super::io_block_allowed());
        super::set_io_block_allowed(false);
        assert!(!super::io_block_allowed());
    }

    // Catches a mismatched completion being reused as if it were the new
    // request's, or being dropped without resubmitting the new request.
    #[test]
    fn retry_with_a_different_sector_discards_the_stale_completion() {
        let _flag_lock = lock_io_block_flag();
        let (mut device, region) = device_and_region();
        device.never_complete = true;
        let mut blk = VirtioBlk::init(device, region).unwrap();
        super::set_io_block_allowed(true);
        let mut buf = [0u8; 512];
        assert_eq!(blk.read_sector(0, &mut buf), Err(VirtioError::WouldBlock));

        // lba 0の完了が遅れて届いた後、別sectorのretryが来た場合は完了を
        // 破棄して新しいrequestを流す。完了済みdeviceは同期応答する。
        blk.mmio.never_complete = false;
        blk.mmio.complete_request();
        assert_eq!(blk.read_sector(5, &mut buf), Ok(()));
        assert!(blk.in_flight.is_none());
        super::set_io_block_allowed(false);
    }

    // Catches a caller that cannot park (an FS-changing op) failing with
    // Timeout as soon as it finds another process's read still in flight,
    // instead of waiting for that read to finish.
    #[test]
    fn non_blocking_write_waits_for_another_processs_in_flight_read() {
        use crate::storage::SectorWriter;

        let _flag_lock = lock_io_block_flag();
        let (mut device, region) = device_and_region();
        device.never_complete = true;
        let mut blk = VirtioBlk::init(device, region).unwrap();
        // 別processの読み込みがdeviceに残り、そのprocessは寝ている。
        super::set_io_block_allowed(true);
        let mut buf = [0u8; 512];
        assert_eq!(blk.read_sector(0, &mut buf), Err(VirtioError::WouldBlock));
        super::set_io_block_allowed(false);

        // FSを変更するopの書き込みは、その読み込みが終わるのを待ってから
        // 自分のrequestを流す。
        blk.mmio.never_complete = false;
        blk.region.complete_after.set(Some(1_000));
        let source: [u8; 512] = core::array::from_fn(|index| (index % 239) as u8);
        assert_eq!(blk.write_sector(7, &source), Ok(()));
        assert_eq!(blk.region.complete_after.get(), None);
        assert_eq!(blk.mmio.sector_data, source);
        assert!(blk.in_flight.is_none());
    }

    // Catches a caller that can park spinning on another process's request,
    // or a caller that cannot park submitting over a request still in flight.
    #[test]
    fn read_parks_or_waits_while_another_processs_read_is_in_flight() {
        let _flag_lock = lock_io_block_flag();
        let (mut device, region) = device_and_region();
        for (i, byte) in device.sector_data.iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        device.never_complete = true;
        let mut blk = VirtioBlk::init(device, region).unwrap();
        super::set_io_block_allowed(true);
        let mut buf = [0u8; 512];
        assert_eq!(blk.read_sector(0, &mut buf), Err(VirtioError::WouldBlock));

        // process実行窓の読み込みは待たずに寝る。前のrequestは残る。
        blk.region.complete_after.set(Some(1_000));
        assert_eq!(blk.read_sector(5, &mut buf), Err(VirtioError::WouldBlock));
        assert!(blk.region.complete_after.get().is_some());
        assert!(blk.in_flight.is_some());
        super::set_io_block_allowed(false);

        // 退避先の無い文脈の読み込みは、前のrequestの完了を待ってから流す。
        blk.mmio.never_complete = false;
        assert_eq!(blk.read_sector(5, &mut buf), Ok(()));
        assert_eq!(blk.region.complete_after.get(), None);
        assert_eq!(buf[250], 250);
        assert!(blk.in_flight.is_none());
    }

    // Catches a write taking the late completion of an earlier, timed-out
    // write to the same sector as its own, which drops the new data.
    #[test]
    fn write_after_a_timed_out_write_to_the_same_sector_sends_the_new_data() {
        use crate::storage::SectorWriter;

        let _flag_lock = lock_io_block_flag();
        let (mut device, region) = device_and_region();
        device.never_complete = true;
        let mut blk = VirtioBlk::init(device, region).unwrap();
        let old = [0x11u8; 512];
        assert_eq!(blk.write_sector(4, &old), Err(VirtioError::Timeout));

        // 諦めた書き込みが遅れて終わった後、同じsectorへ別のdataを書く。
        blk.mmio.never_complete = false;
        blk.mmio.complete_request();
        assert_eq!(blk.mmio.sector_data, old);
        let new = [0x22u8; 512];
        assert_eq!(blk.write_sector(4, &new), Ok(()));
        assert_eq!(blk.mmio.sector_data, new);
        assert!(blk.in_flight.is_none());
    }
}
