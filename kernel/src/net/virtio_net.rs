//! virtio-mmio network device (modern interface)。rx(queue 0)と
//! tx(queue 1)の2 queueでethernet frameを送受する。rx bufferは初期化
//! 時にすべてdeviceへpostし、完了(used)を`drain_rx`が回収して再post
//! する。txは1件ずつboundedに完了を待つ。PLICを必要としない
//! （used-buffer割り込みはkernel側がPLICでenableするだけである）。
//!
//! register fileは[`crate::virtio::Mmio`] traitで抽象化し、queue領域は
//! 呼び出し側が所有する4 KiB整列の[`NetQueueRegion`]と、rx bufferの
//! 4枚の[`NetRxBufPage`]を使う。kernelはmanaged RAMを恒等mapするため、
//! 領域のアドレスがそのままdeviceへ渡す物理アドレスになる。

use core::ops::DerefMut;
use core::sync::atomic::{Ordering, fence};

use crate::virtio::{
    self, DESC_WRITE, Desc, FEATURE_VERSION_1_HI, Mmio, POLL_LIMIT, QueueRings, STATUS_ACK,
    STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK, reg,
};

const DEVICE_ID_NET: u32 = 1;
const RX_QUEUE: u32 = 0;
const TX_QUEUE: u32 = 1;

/// VIRTIO_NET_F_MAC。features low wordのbit 5。config領域のMAC addressを
/// 読むためにnegotiationで必須とする。
const FEATURE_MAC_LO: u32 = 1 << 5;

/// virtio_net_hdrの長さ。`VIRTIO_F_VERSION_1`をnegotiateしたdeviceでは、
/// `VIRTIO_NET_F_MRG_RXBUF`の有無によらず`num_buffers`付きの12 byte固定。
/// 10 byteになるのはlegacy interfaceだけである。
pub const NET_HDR_LEN: usize = 12;
/// ethernet MTU 1500 + header 14。FCS/VLAN tagはdriverが触れない。
pub const ETH_FRAME_MAX: usize = 1514;
/// rx desc 1本へdeviceが書き込む領域の長さ (virtio_net_hdr + frame)。
pub const RX_BUF_LEN: usize = NET_HDR_LEN + ETH_FRAME_MAX;
/// 1 pageに収めるrx buffer数。
pub const RX_BUFS_PER_PAGE: usize = 2;
/// rx bufferを構成するpage数。4 pageで`QUEUE_LEN`と同じ8 bufferを持つ。
pub const RX_BUF_PAGES: usize = 4;
/// 常時deviceへpostするrx buffer数。
pub const RX_BUFS: usize = RX_BUFS_PER_PAGE * RX_BUF_PAGES;

/// rx/tx両queueのringとtxの送信bufferを1 pageに収めるDMA領域。
/// `align(4096)`により全体が1 page内に納まり、desc(16B)・avail(2B)・
/// used(4B)の各整列要求を満たす。
#[repr(C, align(4096))]
pub struct NetQueueRegion {
    pub rx: QueueRings,
    pub tx: QueueRings,
    tx_hdr: [u8; NET_HDR_LEN],
    tx_frame: [u8; ETH_FRAME_MAX],
}

impl NetQueueRegion {
    /// 領域のベースアドレス。恒等mapの下で物理アドレスとして使う。
    fn base(&self) -> usize {
        self as *const Self as usize
    }
}

/// rx buffer 2個分の1 page。descがbufferの物理アドレスを個別に指す
/// ため、page同士が連続している必要はない。page末尾の余りは
/// `align(4096)`が埋める。
#[repr(C, align(4096))]
pub struct NetRxBufPage {
    bufs: [[u8; RX_BUF_LEN]; RX_BUFS_PER_PAGE],
}

impl NetRxBufPage {
    /// 領域のベースアドレス。恒等mapの下で物理アドレスとして使う。
    fn base(&self) -> usize {
        self as *const Self as usize
    }
}

// kernelは各regionをframe poolの1 pageへ置く。4 KiBを超えると隣の
// frameを壊すため、buildの時点で止める。
const _: () = assert!(core::mem::size_of::<NetQueueRegion>() == 4096);
const _: () = assert!(core::mem::size_of::<NetRxBufPage>() == 4096);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetError {
    BadMagic,
    UnsupportedVersion(u32),
    NotNetDevice(u32),
    FeatureRejected,
    /// deviceがVIRTIO_NET_F_MACを提供しない。
    NoMac,
    QueueTooSmall,
    /// 渡された領域が4 KiB整列していない。
    MisalignedRegion,
    /// used ringが`POLL_LIMIT`回のpoll内に進まなかった。
    Timeout,
    /// deviceがqueueへ期待と違うdescriptor idを返した。
    BadUsedId(u32),
    /// 送信frameが`ETH_FRAME_MAX`を超えた。
    FrameTooLarge,
}

impl From<virtio::InitError> for NetError {
    fn from(error: virtio::InitError) -> Self {
        match error {
            virtio::InitError::BadMagic => Self::BadMagic,
            virtio::InitError::UnsupportedVersion(version) => Self::UnsupportedVersion(version),
            virtio::InitError::WrongDeviceId(id) => Self::NotNetDevice(id),
            virtio::InitError::Timeout => Self::Timeout,
        }
    }
}

pub struct VirtioNet<
    M: Mmio,
    R: DerefMut<Target = NetQueueRegion>,
    B: DerefMut<Target = NetRxBufPage>,
> {
    mmio: M,
    region: R,
    rx_pages: [B; RX_BUF_PAGES],
    mac: [u8; 6],
    queue_len: u16,
    rx_avail_idx: u16,
    rx_last_used: u16,
    tx_avail_idx: u16,
    tx_last_used: u16,
    tx_in_flight: bool,
}

impl<M: Mmio, R: DerefMut<Target = NetQueueRegion>, B: DerefMut<Target = NetRxBufPage>>
    VirtioNet<M, R, B>
{
    /// virtioの初期化手順を実行し、rx queueへ全bufferを積んでから
    /// DRIVER_OKを立て、rx queueをnotifyする。失敗時は`region`と
    /// `rx_pages`をdropし、呼び出し側の所有権型 (frame wrapper等) が
    /// 供給元へ返す。
    pub fn init(mut mmio: M, region: R, rx_pages: [B; RX_BUF_PAGES]) -> Result<Self, NetError> {
        if !region.base().is_multiple_of(4096)
            || rx_pages
                .iter()
                .any(|page| !page.base().is_multiple_of(4096))
        {
            return Err(NetError::MisalignedRegion);
        }
        virtio::begin_init(&mut mmio, DEVICE_ID_NET)?;

        // feature negotiation: VERSION_1とF_MACだけを受け取り、deviceが示す
        // ほかのfeatureは断る。rx bufferは常に1 frameを収めるため、
        // F_MRG_RXBUFが無くても1 packet=1 descで受信できる。
        mmio.write32(reg::DEVICE_FEATURES_SEL, 0);
        let features_lo = mmio.read32(reg::DEVICE_FEATURES);
        mmio.write32(reg::DEVICE_FEATURES_SEL, 1);
        let features_hi = mmio.read32(reg::DEVICE_FEATURES);
        if features_hi & FEATURE_VERSION_1_HI == 0 {
            return Err(NetError::FeatureRejected);
        }
        if features_lo & FEATURE_MAC_LO == 0 {
            return Err(NetError::NoMac);
        }
        mmio.write32(reg::DRIVER_FEATURES_SEL, 0);
        mmio.write32(reg::DRIVER_FEATURES, FEATURE_MAC_LO);
        mmio.write32(reg::DRIVER_FEATURES_SEL, 1);
        mmio.write32(reg::DRIVER_FEATURES, FEATURE_VERSION_1_HI);
        mmio.write32(reg::STATUS, STATUS_ACK | STATUS_DRIVER | STATUS_FEATURES_OK);
        if mmio.read32(reg::STATUS) & STATUS_FEATURES_OK == 0 {
            return Err(NetError::FeatureRejected);
        }

        // device config先頭のMAC address (6 byte)。8-bit fieldの並びなので
        // 1 byteずつ8-bit幅で読み、途中でconfigが変わったら読み直す。
        let mac = virtio::read_config(&mmio, |mmio| {
            let mut mac = [0u8; 6];
            for (index, byte) in mac.iter_mut().enumerate() {
                *byte = mmio.read8(reg::CONFIG + index);
            }
            mac
        })
        .ok_or(NetError::Timeout)?;

        let mut device = Self {
            mmio,
            region,
            rx_pages,
            mac,
            queue_len: 0,
            rx_avail_idx: 0,
            rx_last_used: 0,
            tx_avail_idx: 0,
            tx_last_used: 0,
            tx_in_flight: false,
        };
        // rx/txの各queueを登録する。bufferはdesc 1本ずつで足りる。
        let region_ref: &NetQueueRegion = &device.region;
        let rx_len = virtio::setup_queue(
            &mut device.mmio,
            RX_QUEUE,
            region_ref.rx.desc.as_ptr(),
            &region_ref.rx.avail,
            &region_ref.rx.used,
            1,
        )
        .ok_or(NetError::QueueTooSmall)?;
        let tx_len = virtio::setup_queue(
            &mut device.mmio,
            TX_QUEUE,
            region_ref.tx.desc.as_ptr(),
            &region_ref.tx.avail,
            &region_ref.tx.used,
            1,
        )
        .ok_or(NetError::QueueTooSmall)?;
        device.queue_len = rx_len.min(tx_len);
        device.post_all_rx_buffers();
        device.mmio.write32(
            reg::STATUS,
            STATUS_ACK | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );
        // virtioはDRIVER_OKより前のnotifyを禁じる (3.1.1)。queueへの積み込み
        // はDRIVER_OKの前に済ませ、deviceへの通知だけを後に回す。
        device.mmio.write32(reg::QUEUE_NOTIFY, RX_QUEUE);
        Ok(device)
    }

    /// negotiation済みのdevice MAC address。
    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// `net-arp`検査の診断用read-back。rxのavail/used idx、txのused idx、
    /// queue長、INTERRUPT_STATUSを返す。frameが届かないとき、queueが
    /// 動かなかったのかparseが落としたのかを切り分ける。
    #[cfg(feature = "qemu-test-net-arp")]
    pub fn debug_state(&self) -> (u16, u16, u16, u16, u32) {
        (
            unsafe { core::ptr::read_volatile(&raw const self.region.rx.avail.idx) },
            unsafe { core::ptr::read_volatile(&raw const self.region.rx.used.idx) },
            unsafe { core::ptr::read_volatile(&raw const self.region.tx.used.idx) },
            self.queue_len,
            self.mmio.read32(reg::INTERRUPT_STATUS),
        )
    }

    /// desc `index`へ対応するrx bufferを割り当てる。descとbufferの対応は
    /// 不変で、drain後の再postも同じindexを使う。
    fn set_rx_desc(&mut self, index: usize) {
        let buf = &mut self.rx_pages[index / RX_BUFS_PER_PAGE].bufs[index % RX_BUFS_PER_PAGE];
        self.region.rx.desc[index] = Desc {
            addr: buf.as_mut_ptr() as u64,
            len: RX_BUF_LEN as u32,
            flags: DESC_WRITE,
            next: 0,
        };
    }

    /// 初期post。queue長までのbufferをavail ringへ並べる。notifyは
    /// DRIVER_OKの後に`init`が送る。
    fn post_all_rx_buffers(&mut self) {
        let posted = RX_BUFS.min(self.queue_len as usize);
        for index in 0..posted {
            self.set_rx_desc(index);
            self.region.rx.avail.ring[index] = index as u16;
        }
        // desc/buffer更新をavail idx公開の前にdeviceへ見せる。
        fence(Ordering::Release);
        self.rx_avail_idx = posted as u16;
        unsafe {
            core::ptr::write_volatile(&raw mut self.region.rx.avail.idx, self.rx_avail_idx);
        }
        // 続くDRIVER_OKとnotifyのMMIO書き込みが、avail更新より先に
        // deviceへ届かないようにする。
        fence(Ordering::SeqCst);
    }

    /// rxのused ringから完了分を回収し、各frame (virtio_net_hdrを除く
    /// ethernet frame) を`sink`へ渡してからdescをdeviceへ再postする。
    /// 戻り値は消費したframe数。
    pub fn drain_rx(&mut self, sink: &mut impl FnMut(&[u8])) -> Result<usize, NetError> {
        let mut drained = 0usize;
        loop {
            let used_idx = unsafe { core::ptr::read_volatile(&raw const self.region.rx.used.idx) };
            if used_idx == self.rx_last_used {
                break;
            }
            // deviceのbuffer書き込みを読む前に完了を確定する。
            fence(Ordering::Acquire);
            let elem = unsafe {
                core::ptr::read_volatile(
                    &raw const self.region.rx.used.elems
                        [(self.rx_last_used % self.queue_len) as usize],
                )
            };
            self.rx_last_used = self.rx_last_used.wrapping_add(1);
            let id = elem.id as usize;
            if id >= RX_BUFS {
                return Err(NetError::BadUsedId(elem.id));
            }
            // used lenはvirtio_net_hdrを含むため、frame部分はhdr以降。
            let frame_len = (elem.len as usize)
                .saturating_sub(NET_HDR_LEN)
                .min(ETH_FRAME_MAX);
            {
                let buf = &self.rx_pages[id / RX_BUFS_PER_PAGE].bufs[id % RX_BUFS_PER_PAGE];
                sink(&buf[NET_HDR_LEN..NET_HDR_LEN + frame_len]);
            }
            // 同じdescへbufferを返す。descの内容は不変のためavailへの
            // 再登録だけでよい。
            self.region.rx.avail.ring[(self.rx_avail_idx % self.queue_len) as usize] =
                elem.id as u16;
            self.rx_avail_idx = self.rx_avail_idx.wrapping_add(1);
            drained += 1;
        }
        if drained > 0 {
            fence(Ordering::Release);
            unsafe {
                core::ptr::write_volatile(&raw mut self.region.rx.avail.idx, self.rx_avail_idx);
            }
            fence(Ordering::SeqCst);
            self.mmio.write32(reg::QUEUE_NOTIFY, RX_QUEUE);
        }
        Ok(drained)
    }

    /// txのusedが進んでいれば`tx_in_flight`を下ろす。used idは常に
    /// desc headの0を期待する。
    fn try_drain_tx(&mut self) -> Result<bool, NetError> {
        let used_idx = unsafe { core::ptr::read_volatile(&raw const self.region.tx.used.idx) };
        if used_idx == self.tx_last_used {
            return Ok(false);
        }
        fence(Ordering::Acquire);
        let elem = unsafe {
            core::ptr::read_volatile(
                &raw const self.region.tx.used.elems[(self.tx_last_used % self.queue_len) as usize],
            )
        };
        self.tx_last_used = self.tx_last_used.wrapping_add(1);
        self.tx_in_flight = false;
        if elem.id != 0 {
            return Err(NetError::BadUsedId(elem.id));
        }
        Ok(true)
    }

    /// 前のtx完了をboundedに待つ。`POLL_LIMIT`を超えたら`Timeout`を返し、
    /// `tx_in_flight`は残す（次回submitが改めて完了を拾う）。
    fn wait_tx_complete(&mut self) -> Result<(), NetError> {
        let mut spins = 0u32;
        while self.tx_in_flight {
            match self.try_drain_tx() {
                Ok(true) => {}
                Ok(false) => {
                    spins += 1;
                    if spins > POLL_LIMIT {
                        return Err(NetError::Timeout);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// ethernet frameをvirtio_net_hdr付きでtx queueへ流し、used完了を
    /// boundedに待つ。frameが`ETH_FRAME_MAX`を超える場合は送らない。
    pub fn transmit(&mut self, frame: &[u8]) -> Result<(), NetError> {
        if frame.len() > ETH_FRAME_MAX {
            return Err(NetError::FrameTooLarge);
        }
        self.wait_tx_complete()?;
        self.region.tx_hdr.fill(0);
        self.region.tx_frame[..frame.len()].copy_from_slice(frame);
        // tx_hdrとtx_frameはregion内で隣接するため、1本のdescでhdr付き
        // packetをdeviceへ渡せる。
        let addr = core::ptr::addr_of!(self.region.tx_hdr) as u64;
        self.region.tx.desc[0] = Desc {
            addr,
            len: (NET_HDR_LEN + frame.len()) as u32,
            flags: 0,
            next: 0,
        };
        // desc/buffer更新をavail idx公開の前にdeviceへ見せる。
        fence(Ordering::Release);
        self.region.tx.avail.ring[(self.tx_avail_idx % self.queue_len) as usize] = 0;
        self.tx_avail_idx = self.tx_avail_idx.wrapping_add(1);
        unsafe {
            core::ptr::write_volatile(&raw mut self.region.tx.avail.idx, self.tx_avail_idx);
        }
        // MMIO notifyがavail更新より先にdeviceへ届かないようにする。
        fence(Ordering::SeqCst);
        self.mmio.write32(reg::QUEUE_NOTIFY, TX_QUEUE);
        self.tx_in_flight = true;
        self.wait_tx_complete()
    }
}

/// 最小network stackのlink層抽象を`VirtioNet`へ接続する。`stack`自体と
/// 同じく、allocをlinkしないRV32 buildからは外す。
#[cfg(not(target_arch = "riscv32"))]
impl<M: Mmio, R: DerefMut<Target = NetQueueRegion>, B: DerefMut<Target = NetRxBufPage>>
    crate::net::stack::Link for VirtioNet<M, R, B>
{
    fn mac(&self) -> [u8; 6] {
        VirtioNet::mac(self)
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), NetError> {
        VirtioNet::transmit(self, frame)
    }

    fn drain_rx(&mut self, sink: &mut impl FnMut(&[u8])) -> Result<usize, NetError> {
        VirtioNet::drain_rx(self, sink)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::virtio::{AvailRing, MMIO_MAGIC, MMIO_VERSION, QUEUE_LEN, UsedElem, UsedRing};
    use core::cell::Cell;
    use std::alloc::{Layout, alloc_zeroed, dealloc};
    use std::vec::Vec;

    /// QEMUが最初のNICへ割り当てる既定のMAC。
    const QEMU_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

    /// 整列済みregionをheap上に確保する所有権型。`NetQueueRegion`は
    /// `align(4096)`のため`Box`の整列保証 (16) では不足する。
    struct TestQueueRegion {
        ptr: *mut NetQueueRegion,
    }

    impl TestQueueRegion {
        fn new() -> Self {
            let layout = Layout::from_size_align(4096, 4096).expect("page layout is valid");
            // Safety: layoutは有効。使用は`Drop`までの`DerefMut`経由のみ。
            let ptr = unsafe { alloc_zeroed(layout) }.cast::<NetQueueRegion>();
            assert!(!ptr.is_null());
            Self { ptr }
        }
    }

    impl core::ops::Deref for TestQueueRegion {
        type Target = NetQueueRegion;
        fn deref(&self) -> &Self::Target {
            unsafe { &*self.ptr }
        }
    }

    impl core::ops::DerefMut for TestQueueRegion {
        fn deref_mut(&mut self) -> &mut Self::Target {
            unsafe { &mut *self.ptr }
        }
    }

    impl Drop for TestQueueRegion {
        fn drop(&mut self) {
            let layout = Layout::from_size_align(4096, 4096).expect("page layout is valid");
            unsafe { dealloc(self.ptr.cast::<u8>(), layout) };
        }
    }

    struct TestRxPage {
        ptr: *mut NetRxBufPage,
    }

    impl TestRxPage {
        fn new() -> Self {
            let layout = Layout::from_size_align(4096, 4096).expect("page layout is valid");
            let ptr = unsafe { alloc_zeroed(layout) }.cast::<NetRxBufPage>();
            assert!(!ptr.is_null());
            Self { ptr }
        }
    }

    impl core::ops::Deref for TestRxPage {
        type Target = NetRxBufPage;
        fn deref(&self) -> &Self::Target {
            unsafe { &*self.ptr }
        }
    }

    impl core::ops::DerefMut for TestRxPage {
        fn deref_mut(&mut self) -> &mut Self::Target {
            unsafe { &mut *self.ptr }
        }
    }

    impl Drop for TestRxPage {
        fn drop(&mut self) {
            let layout = Layout::from_size_align(4096, 4096).expect("page layout is valid");
            unsafe { dealloc(self.ptr.cast::<u8>(), layout) };
        }
    }

    /// virtio-netの最小device応答を真似るmock。txのQUEUE_NOTIFYでは、avail
    /// ringに積まれたdescを順に消費してusedへ完了を書く。rxは`inject_rx`で
    /// buffer書き込み+used登録する。driverが書いたfeature、status、notifyを
    /// 記録し、FEATURES_OKの後のfeature書き込みとDRIVER_OKより前のnotifyは、
    /// virtioの規則 (3.1.1) に反するためpanicする。
    struct FakeNet {
        regs: [u32; 64],
        /// config空間先頭のMAC address。driverが読むfieldはこれだけ。
        mac: Cell<[u8; 6]>,
        /// `ConfigGeneration`の値。MACを書き換えるたびに進める。
        config_generation: Cell<u32>,
        /// `Some((index, new))`なら、MACのbyte `index`が読まれる直前に
        /// MACを`new`へ変える。
        mac_change_on_read: Cell<Option<(usize, [u8; 6])>>,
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
        /// queueごとのQUEUE_NOTIFYの回数。
        notifies: [usize; 2],
        /// queueごとに`QUEUE_NUM`へ書かれたqueue長。
        queue_num: [usize; 2],
        // queue indexごとのdesc/driver/device領域アドレス。
        desc_addr: [usize; 2],
        driver_addr: [usize; 2],
        device_addr: [usize; 2],
        queue_sel: usize,
        /// tx availのうち、deviceが次に読む位置。
        tx_next_avail: u16,
        /// 設定すると、tx完了のused idをdesc headではなくこの値にする。
        bad_tx_id: Option<u32>,
        /// txで受け取ったframe（virtio_net_hdrを除く）。
        sent: Vec<Vec<u8>>,
        never_complete: bool,
    }

    impl FakeNet {
        fn new() -> Self {
            Self {
                regs: [0; 64],
                // QEMUの既定guest MACに相当する値をconfig領域へ置く。
                mac: Cell::new(QEMU_MAC),
                config_generation: Cell::new(0),
                mac_change_on_read: Cell::new(None),
                unstable_generation: false,
                magic: MMIO_MAGIC,
                version: MMIO_VERSION,
                device_id: DEVICE_ID_NET,
                // driverが必要とする最小の組。QEMUはほかにも多くを示す。
                features_lo: FEATURE_MAC_LO,
                features_hi: FEATURE_VERSION_1_HI,
                queue_num_max: QUEUE_LEN as u32,
                accept_features_ok: true,
                device_features_sel: 0,
                driver_features_sel: 0,
                driver_features: [0; 2],
                status_writes: Vec::new(),
                notifies: [0; 2],
                queue_num: [0; 2],
                desc_addr: [0; 2],
                driver_addr: [0; 2],
                device_addr: [0; 2],
                queue_sel: 0,
                tx_next_avail: 0,
                bad_tx_id: None,
                sent: Vec::new(),
                never_complete: false,
            }
        }

        /// tx queueのavailに積まれたdescを順に消費する。virtio_net_hdrと
        /// frame長を検査し、frameを`sent`へ写してusedへ完了を書く。
        fn complete_tx(&mut self) {
            if self.never_complete {
                return;
            }
            let queue_len = self.queue_num[1];
            unsafe {
                let avail = &*(self.driver_addr[1] as *const AvailRing);
                let used = &mut *(self.device_addr[1] as *mut UsedRing);
                let descs = &*(self.desc_addr[1] as *const [Desc; QUEUE_LEN]);
                while self.tx_next_avail != avail.idx {
                    let slot = self.tx_next_avail as usize % queue_len;
                    let head = avail.ring[slot];
                    // driverが書かないまま公開したslotは、desc tableの外を指す。
                    assert!(
                        (head as usize) < queue_len,
                        "avail slot {slot} holds desc {head}"
                    );
                    let desc = descs[head as usize];
                    assert_eq!(desc.flags, 0);
                    let len = desc.len as usize;
                    assert!(len >= NET_HDR_LEN);
                    let packet = core::slice::from_raw_parts(desc.addr as *const u8, len);
                    // virtio_net_hdrはすべて0を要求する。
                    assert_eq!(&packet[..NET_HDR_LEN], &[0; NET_HDR_LEN]);
                    self.sent.push(packet[NET_HDR_LEN..].to_vec());

                    let used_slot = used.idx as usize % queue_len;
                    used.elems[used_slot] = UsedElem {
                        id: self.bad_tx_id.unwrap_or(u32::from(head)),
                        len: desc.len,
                    };
                    used.idx = used.idx.wrapping_add(1);
                    self.tx_next_avail = self.tx_next_avail.wrapping_add(1);
                    self.regs[reg::INTERRUPT_STATUS / 4] = 1;
                }
            }
        }

        /// rx queueのposted buffer `id`へ`frame`を書き込み、usedへ
        /// 完了を登録する。
        fn inject_rx(&mut self, id: u32, frame: &[u8]) {
            let queue_len = self.queue_num[0];
            unsafe {
                let descs = &*(self.desc_addr[0] as *const [Desc; QUEUE_LEN]);
                assert_eq!(descs[id as usize].flags, DESC_WRITE);
                let buf = descs[id as usize].addr as *mut u8;
                buf.write_bytes(0, NET_HDR_LEN);
                core::ptr::copy_nonoverlapping(frame.as_ptr(), buf.add(NET_HDR_LEN), frame.len());

                let used = &mut *(self.device_addr[0] as *mut UsedRing);
                let slot = used.idx as usize % queue_len;
                used.elems[slot] = UsedElem {
                    id,
                    len: (NET_HDR_LEN + frame.len()) as u32,
                };
                used.idx = used.idx.wrapping_add(1);
                self.regs[reg::INTERRUPT_STATUS / 4] = 1;
            }
        }
    }

    impl Mmio for FakeNet {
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
                // MACは8-bit fieldの並びで、spec (4.2.2.2) は8-bit幅の
                // accessを求める。32-bit loadは後続のstatus fieldまで読む。
                o if o >= reg::CONFIG => panic!("32-bit read of 8-bit config fields at {o:#x}"),
                _ => 0,
            }
        }

        fn read8(&self, offset: usize) -> u8 {
            let index = offset
                .checked_sub(reg::CONFIG)
                .filter(|&index| index < 6)
                // status等の後続fieldはfeatureに依存し、driverは交渉しない。
                .unwrap_or_else(|| panic!("8-bit read outside the MAC at {offset:#x}"));
            if let Some((at, mac)) = self.mac_change_on_read.get()
                && at == index
            {
                self.mac_change_on_read.set(None);
                self.mac.set(mac);
                self.config_generation
                    .set(self.config_generation.get().wrapping_add(1));
            }
            self.mac.get()[index]
        }

        fn write32(&mut self, offset: usize, value: u32) {
            match offset {
                reg::STATUS => {
                    self.status_writes.push(value);
                    let mut stored = value;
                    if value & STATUS_FEATURES_OK != 0 && !self.accept_features_ok {
                        stored &= !STATUS_FEATURES_OK;
                    }
                    self.regs[reg::STATUS / 4] = stored;
                }
                reg::DEVICE_FEATURES_SEL => self.device_features_sel = value,
                reg::DRIVER_FEATURES_SEL => self.driver_features_sel = value,
                reg::DRIVER_FEATURES => {
                    assert_eq!(
                        self.regs[reg::STATUS / 4] & STATUS_FEATURES_OK,
                        0,
                        "features were written after FEATURES_OK"
                    );
                    self.driver_features[self.driver_features_sel as usize] = value;
                }
                reg::QUEUE_SEL => self.queue_sel = value as usize,
                reg::QUEUE_DESC_LO => {
                    self.desc_addr[self.queue_sel] =
                        (self.desc_addr[self.queue_sel] & !0xffff_ffff) | value as usize;
                }
                reg::QUEUE_DRIVER_LO => {
                    self.driver_addr[self.queue_sel] =
                        (self.driver_addr[self.queue_sel] & !0xffff_ffff) | value as usize;
                }
                reg::QUEUE_DEVICE_LO => {
                    self.device_addr[self.queue_sel] =
                        (self.device_addr[self.queue_sel] & !0xffff_ffff) | value as usize;
                }
                reg::QUEUE_DESC_HI => {
                    self.desc_addr[self.queue_sel] =
                        (self.desc_addr[self.queue_sel] & 0xffff_ffff) | (value as usize) << 32;
                }
                reg::QUEUE_DRIVER_HI => {
                    self.driver_addr[self.queue_sel] =
                        (self.driver_addr[self.queue_sel] & 0xffff_ffff) | (value as usize) << 32;
                }
                reg::QUEUE_DEVICE_HI => {
                    self.device_addr[self.queue_sel] =
                        (self.device_addr[self.queue_sel] & 0xffff_ffff) | (value as usize) << 32;
                }
                reg::QUEUE_NUM => {
                    // split virtqueueの長さは2の冪で、deviceの最大以下である。
                    assert!(
                        value.is_power_of_two() && value <= self.queue_num_max,
                        "queue length {value} for a device maximum of {}",
                        self.queue_num_max
                    );
                    self.queue_num[self.queue_sel] = value as usize;
                }
                reg::QUEUE_READY => {}
                reg::INTERRUPT_ACK => self.regs[reg::INTERRUPT_STATUS / 4] &= !value,
                reg::QUEUE_NOTIFY => {
                    assert_ne!(
                        self.regs[reg::STATUS / 4] & STATUS_DRIVER_OK,
                        0,
                        "queue {value} was notified before DRIVER_OK"
                    );
                    self.notifies[value as usize] += 1;
                    if value == TX_QUEUE {
                        self.complete_tx();
                    }
                }
                _ => {}
            }
        }
    }

    fn device_and_region() -> (FakeNet, TestQueueRegion, [TestRxPage; RX_BUF_PAGES]) {
        (
            FakeNet::new(),
            TestQueueRegion::new(),
            core::array::from_fn(|_| TestRxPage::new()),
        )
    }

    // Catches the MAC not being read from config, or the rx queue not being
    // filled before DRIVER_OK: every avail slot is written even when the
    // region holds stale entries, each descriptor points at its own
    // device-writable buffer, and the rx queue is notified once.
    #[test]
    fn init_reads_the_mac_and_posts_a_buffer_in_every_rx_slot() {
        let (device, mut region, rx_pages) = device_and_region();
        // 前の利用者が残した値に見立てて、avail ringを埋めておく。
        region.rx.avail.ring = [u16::MAX; QUEUE_LEN];
        let net = VirtioNet::init(device, region, rx_pages).unwrap();
        assert_eq!(net.mac(), QEMU_MAC);
        let avail_idx = unsafe { core::ptr::read_volatile(&raw const net.region.rx.avail.idx) };
        assert_eq!(avail_idx, QUEUE_LEN as u16);
        assert_eq!(net.mmio.notifies, [1, 0]);
        // 全slotが順にdescを指し、全descがdevice-writableで対応bufferを指す。
        for index in 0..QUEUE_LEN {
            assert_eq!(net.region.rx.avail.ring[index], index as u16);
            assert_eq!(net.region.rx.desc[index].flags, DESC_WRITE);
            assert_eq!(net.region.rx.desc[index].len, RX_BUF_LEN as u32);
            let expected =
                net.rx_pages[index / RX_BUFS_PER_PAGE].bufs[index % RX_BUFS_PER_PAGE].as_ptr();
            assert_eq!(net.region.rx.desc[index].addr, expected as u64);
        }
    }

    // Catches a skipped or merged status step, or the driver accepting
    // features it does not use: against a device that offers every feature
    // bit, init walks reset, ACKNOWLEDGE, DRIVER, FEATURES_OK and DRIVER_OK
    // in order and accepts only MAC and VERSION_1.
    #[test]
    fn init_steps_through_status_and_accepts_only_mac_and_version_1() {
        let (mut device, region, rx_pages) = device_and_region();
        device.features_lo = u32::MAX;
        device.features_hi = u32::MAX;
        let net = VirtioNet::init(device, region, rx_pages).unwrap();
        let ack_driver = STATUS_ACK | STATUS_DRIVER;
        assert_eq!(
            net.mmio.status_writes,
            [
                0,
                STATUS_ACK,
                ack_driver,
                ack_driver | STATUS_FEATURES_OK,
                ack_driver | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            ]
        );
        assert_eq!(
            net.mmio.driver_features,
            [FEATURE_MAC_LO, FEATURE_VERSION_1_HI]
        );
        assert_eq!(net.mmio.queue_num, [QUEUE_LEN; 2]);
    }

    // Catches keeping a MAC whose bytes were read across a config change:
    // the first pass mixes the old and new address, so init must read again.
    #[test]
    fn init_rereads_a_mac_that_changed_while_it_was_read() {
        const NEW_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        let (device, region, rx_pages) = device_and_region();
        device.mac_change_on_read.set(Some((3, NEW_MAC)));
        let net = VirtioNet::init(device, region, rx_pages).unwrap();
        assert_eq!(net.mac(), NEW_MAC);
    }

    // Catches retrying forever when the device keeps changing its config.
    #[test]
    fn init_times_out_when_the_mac_never_reads_consistently() {
        let (mut device, region, rx_pages) = device_and_region();
        device.unstable_generation = true;
        assert_eq!(
            VirtioNet::init(device, region, rx_pages).err().unwrap(),
            NetError::Timeout
        );
    }

    // Catches accepting a device with a corrupt register file or no MAC.
    #[test]
    fn init_rejects_bad_magic_non_net_devices_and_missing_mac() {
        let (mut device, region, rx_pages) = device_and_region();
        device.magic = 0;
        assert_eq!(
            VirtioNet::init(device, region, rx_pages).err().unwrap(),
            NetError::BadMagic
        );

        let (mut device, region, rx_pages) = device_and_region();
        device.device_id = 2; // block
        assert_eq!(
            VirtioNet::init(device, region, rx_pages).err().unwrap(),
            NetError::NotNetDevice(2)
        );

        // MAC以外のfeatureを全て示しても、MACが無ければ使えない。
        let (mut device, region, rx_pages) = device_and_region();
        device.features_lo = !FEATURE_MAC_LO;
        assert_eq!(
            VirtioNet::init(device, region, rx_pages).err().unwrap(),
            NetError::NoMac
        );
    }

    // Catches the driver going on with a device it cannot drive: one that
    // lacks VERSION_1, or that clears FEATURES_OK after reading the accepted
    // features, is refused.
    #[test]
    fn init_rejects_devices_without_version_1_or_refusing_features_ok() {
        let (mut device, region, rx_pages) = device_and_region();
        device.features_hi = !FEATURE_VERSION_1_HI;
        assert_eq!(
            VirtioNet::init(device, region, rx_pages).err().unwrap(),
            NetError::FeatureRejected
        );

        let (mut device, region, rx_pages) = device_and_region();
        device.accept_features_ok = false;
        assert_eq!(
            VirtioNet::init(device, region, rx_pages).err().unwrap(),
            NetError::FeatureRejected
        );
    }

    // Catches transmit skipping the header, the avail push, or the used wait.
    #[test]
    fn transmit_sends_header_and_frame_then_drains_used() {
        let (device, region, rx_pages) = device_and_region();
        let mut net = VirtioNet::init(device, region, rx_pages).unwrap();
        let frame = [0xabu8; 60];
        net.transmit(&frame).unwrap();
        // desc0がhdr+frameを差し、deviceがusedを進めたこと。
        assert_eq!(net.region.tx.desc[0].len, (NET_HDR_LEN + 60) as u32);
        assert_eq!(net.mmio.sent, [frame.to_vec()]);
        assert_eq!(net.mmio.notifies, [1, 1]);
        assert!(!net.tx_in_flight);
        let used_idx = unsafe { core::ptr::read_volatile(&raw const net.region.tx.used.idx) };
        assert_eq!(used_idx, 1);
    }

    // Catches oversized frames reaching the device, a full-size frame being
    // refused, or missing poll bounds.
    #[test]
    fn transmit_bounds_frame_size_and_times_out() {
        let (device, region, rx_pages) = device_and_region();
        let mut net = VirtioNet::init(device, region, rx_pages).unwrap();
        let big = [0u8; ETH_FRAME_MAX + 1];
        assert_eq!(net.transmit(&big), Err(NetError::FrameTooLarge));
        // ちょうどETH_FRAME_MAXのframeは送れる。
        let full = [0x5au8; ETH_FRAME_MAX];
        assert_eq!(net.transmit(&full), Ok(()));
        assert_eq!(net.mmio.sent, [full.to_vec()]);

        let (mut device, region, rx_pages) = device_and_region();
        device.never_complete = true;
        let mut net = VirtioNet::init(device, region, rx_pages).unwrap();
        let frame = [1u8; 32];
        assert_eq!(net.transmit(&frame), Err(NetError::Timeout));
        assert!(net.tx_in_flight);
        // 遅れた完了を次回submitが拾う。
        net.mmio.never_complete = false;
        net.mmio.complete_tx();
        assert_eq!(net.transmit(&frame), Ok(()));
        assert_eq!(net.mmio.sent, [frame.to_vec(), frame.to_vec()]);
    }

    // Catches transmit publishing an avail slot it did not write: with stale
    // entries in the tx avail ring, every frame over two laps of the ring
    // reaches the device in order.
    #[test]
    fn transmit_writes_each_avail_slot_it_publishes() {
        let (device, mut region, rx_pages) = device_and_region();
        // 前の利用者が残した値に見立てて、avail ringを埋めておく。
        region.tx.avail.ring = [u16::MAX; QUEUE_LEN];
        let mut net = VirtioNet::init(device, region, rx_pages).unwrap();
        let mut expected = Vec::new();
        for round in 0..2 * QUEUE_LEN + 1 {
            let frame = std::vec![round as u8; 60 + round];
            net.transmit(&frame).unwrap();
            expected.push(frame);
        }
        assert_eq!(net.mmio.sent, expected);
        assert_eq!(net.mmio.notifies, [1, 2 * QUEUE_LEN + 1]);
    }

    // Catches the tx completion being read from a used slot other than the
    // next one: a bad id that the device writes into the second used slot is
    // reported by the second transmit, and the driver goes on once the
    // device behaves again.
    #[test]
    fn transmit_reports_a_bad_used_id_from_the_next_used_slot() {
        let (device, region, rx_pages) = device_and_region();
        let mut net = VirtioNet::init(device, region, rx_pages).unwrap();
        let frame = [0x33u8; 60];
        assert_eq!(net.transmit(&frame), Ok(()));
        net.mmio.bad_tx_id = Some(7);
        assert_eq!(net.transmit(&frame), Err(NetError::BadUsedId(7)));
        // 壊れた完了も回収済みなので、次の送信は前の完了を待たずに進む。
        net.mmio.bad_tx_id = None;
        assert_eq!(net.transmit(&frame), Ok(()));
        assert_eq!(net.mmio.sent.len(), 3);
    }

    // Catches drain losing a frame, reposting a buffer to the wrong avail
    // slot, notifying when nothing was reposted, or passing the
    // virtio_net_hdr to the sink.
    #[test]
    fn drain_rx_delivers_frames_and_reposts_buffers() {
        let (device, region, rx_pages) = device_and_region();
        let mut net = VirtioNet::init(device, region, rx_pages).unwrap();
        let frame0 = [0x11u8; 64];
        let frame1 = [0x22u8; 128];
        net.mmio.inject_rx(3, &frame0);
        net.mmio.inject_rx(5, &frame1);

        let mut seen: Vec<Vec<u8>> = Vec::new();
        let drained = net
            .drain_rx(&mut |frame| seen.push(frame.to_vec()))
            .unwrap();
        assert_eq!(drained, 2);
        assert_eq!(seen[0], frame0.to_vec());
        assert_eq!(seen[1], frame1.to_vec());
        // 2件分が、使われた順に続くavail slotへ再postされ、notifyは1回。
        let avail_idx = unsafe { core::ptr::read_volatile(&raw const net.region.rx.avail.idx) };
        assert_eq!(avail_idx, QUEUE_LEN as u16 + 2);
        assert_eq!(&net.region.rx.avail.ring[..2], &[3, 5]);
        assert_eq!(net.mmio.notifies, [2, 0]);
        // 完了の無いときは0を返し、notifyもしない。
        assert_eq!(net.drain_rx(&mut |_| {}).unwrap(), 0);
        assert_eq!(net.mmio.notifies, [2, 0]);
    }

    // Catches the stack's Link impl not reaching the driver: mac, transmit
    // and drain_rx called through the trait act on the device.
    #[test]
    fn the_link_impl_forwards_to_the_driver() {
        use crate::net::stack::Link;

        let (device, region, rx_pages) = device_and_region();
        let mut net = VirtioNet::init(device, region, rx_pages).unwrap();
        assert_eq!(Link::mac(&net), QEMU_MAC);

        let frame = [0x44u8; 60];
        assert_eq!(Link::transmit(&mut net, &frame), Ok(()));
        assert_eq!(net.mmio.sent, [frame.to_vec()]);
        assert_eq!(
            Link::transmit(&mut net, &[0; ETH_FRAME_MAX + 1]),
            Err(NetError::FrameTooLarge)
        );

        net.mmio.inject_rx(0, &[0x55; 60]);
        net.mmio.inject_rx(1, &[0x66; 60]);
        let mut seen = Vec::new();
        assert_eq!(
            Link::drain_rx(&mut net, &mut |rx: &[u8]| seen.push(rx[0])),
            Ok(2)
        );
        assert_eq!(seen, [0x55, 0x66]);
    }

    // Catches accepting a corrupt used id instead of rejecting it.
    #[test]
    fn drain_rx_rejects_an_out_of_range_used_id() {
        let (device, region, rx_pages) = device_and_region();
        let mut net = VirtioNet::init(device, region, rx_pages).unwrap();
        unsafe {
            let used = &mut *(net.mmio.device_addr[0] as *mut UsedRing);
            used.elems[0] = UsedElem { id: 99, len: 32 };
            used.idx = 1;
        }
        assert_eq!(net.drain_rx(&mut |_| {}), Err(NetError::BadUsedId(99)));
    }
}
