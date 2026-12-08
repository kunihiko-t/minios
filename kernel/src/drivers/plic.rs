//! QEMU `virt`のPLIC (Platform-Level Interrupt Controller) へのMMIO driver。
//!
//! 割り込みsourceをboot hartのS-mode contextへ配送する最小限の経路だけを扱う。
//! claim/completeで受け付けたsourceはdeviceごとの処置へ振り分け、割り込みで
//! 到着したbyteの消費自体は従来どおりconsumer (stdin staging) のpoll経路へ
//! 任せる。PLICが無いか、boot hartのS-mode contextをFDTが記述しないmachine
//! (`MachineSpec::plic_s_context`が`None`) ではこのdriverは初期化されず、
//! 全経路がpollingのまま動く。

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// QEMU `virt`のUART0が接続されるPLIC source番号。
pub const UART_IRQ: u32 = 10;

/// QEMU `virt`のvirtio-mmio device (最大8 slot) が接続されるsource範囲。
/// slot iの割り込みはsource i+1へ接続される。
pub const VIRTIO_IRQ_FIRST: u32 = 1;
pub const VIRTIO_IRQ_LAST: u32 = 8;

/// sourceごとの優先度register。`priority[source]`は`base + 4*source`にある。
const PRIORITY_BASE: usize = 0x0000;
/// sourceごとのpending bitmap。source `n`は`base + 0x1000 + 4*(n/32)`のbit `n%32`。
#[cfg(feature = "qemu-test-smp-irq")]
const PENDING_BASE: usize = 0x1000;
/// contextごとのenableビットマップ領域。context strideは0x80 byte。
const ENABLE_BASE: usize = 0x2000;
const ENABLE_CONTEXT_STRIDE: usize = 0x80;
/// contextごとのthreshold/claim block。context strideは0x1000 byteで、
/// block先頭がthreshold、+4がclaim/complete registerである。
const THRESHOLD_BASE: usize = 0x20_0000;
const CONTEXT_BLOCK_STRIDE: usize = 0x1000;
const CLAIM_OFFSET: usize = 0x4;

// Safety: `init`が一度だけ書き、その後は不変。0のときdriverは無効であり、
// claim/completeへのアクセスは行われない。
static PLIC_BASE: AtomicUsize = AtomicUsize::new(0);
/// boot hartのS-mode context番号。`init`が`PLIC_BASE`より先に一度だけ書く。
static BOOT_CONTEXT: AtomicUsize = AtomicUsize::new(0);
static UART_IRQ_CLAIMS: AtomicUsize = AtomicUsize::new(0);
/// virtio source (1..=8) ごとのclaim回数。indexがsource番号そのもの。
static VIRTIO_IRQ_CLAIMS: [AtomicUsize; (VIRTIO_IRQ_LAST + 1) as usize] =
    [const { AtomicUsize::new(0) }; (VIRTIO_IRQ_LAST + 1) as usize];

/// virtioのused-buffer割り込みがclaimされたことをrun loopへ伝えるedge flag。
/// `BlockedOnIo`の起床はこのflagを消費したdispatch loopが行う。
static BLK_IO_NOTIFIED: AtomicBool = AtomicBool::new(false);

/// `init`済みPLICの`offset`にある32 bit registerを指す。
fn register(offset: usize) -> *mut u32 {
    (PLIC_BASE.load(Ordering::Relaxed) + offset) as *mut u32
}

/// PLICのcontext（hartと特権modeの組）ひとつ。enable bitmap、threshold、
/// claim/complete registerはcontextごとに分かれ、hartは自分のcontextに
/// 開いたsourceだけを`sip.SEIP`として受け取る。QEMU `virt`ではhart `n`の
/// S-modeがcontext `2n+1`になるが、番号は推測せずFDTの`interrupts-extended`
/// から引く（`MachineSpec::plic_s_context`）。`-smp 2`ではOpenSBIがhart 1で
/// kernelを起動することがあり、そのときboot hartのcontextは3である。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Context(usize);

impl Context {
    pub const fn new(index: usize) -> Self {
        Self(index)
    }

    #[cfg(feature = "qemu-test-smp-irq")]
    pub fn index(self) -> usize {
        self.0
    }

    /// thresholdを0へ下げ、優先度1以上の全sourceを通す。OpenSBIは各hartの
    /// 起動時にそのS-mode contextを全source無効・threshold 7で初期化する
    /// ため、受け取る側が自分で開く。
    pub fn open(self) {
        // Safety: threshold registerはcontext blockの先頭にあり、`init`済みの
        // PLIC MMIOへのvolatile writeである。
        unsafe {
            core::ptr::write_volatile(register(THRESHOLD_BASE + self.0 * CONTEXT_BLOCK_STRIDE), 0);
        }
    }

    /// sourceの優先度を1にし、このcontextのenable bitを立てる。
    pub fn enable(self, source: u32) {
        let enable =
            register(ENABLE_BASE + self.0 * ENABLE_CONTEXT_STRIDE + (source / 32) as usize * 4);
        // Safety: 優先度とenable bitmapは規定のoffsetにある。bit単位の
        // read-modify-writeは他sourceのenable状態を保つ。
        unsafe {
            core::ptr::write_volatile(register(PRIORITY_BASE + source as usize * 4), 1);
            let current = core::ptr::read_volatile(enable);
            core::ptr::write_volatile(enable, current | (1 << (source % 32)));
        }
    }

    /// このcontextで最優先のpending sourceをclaimする。0は「pendingなし」。
    pub fn claim(self) -> u32 {
        // Safety: claim registerはcontext blockの先頭+4にあり、読むと最優先の
        // pending sourceを返してpendingを下げる。
        unsafe {
            core::ptr::read_volatile(register(
                THRESHOLD_BASE + self.0 * CONTEXT_BLOCK_STRIDE + CLAIM_OFFSET,
            ))
        }
    }

    /// claimしたsourceの配送を完了し、次の割り込みを受け付ける。
    pub fn complete(self, source: u32) {
        // Safety: claim registerへsource番号を書き戻すと配送が完了する。
        unsafe {
            core::ptr::write_volatile(
                register(THRESHOLD_BASE + self.0 * CONTEXT_BLOCK_STRIDE + CLAIM_OFFSET),
                source,
            );
        }
    }
}

fn boot_context() -> Context {
    Context::new(BOOT_CONTEXT.load(Ordering::Relaxed))
}

/// PLICのベースとboot hartのS-mode contextを登録し、そのcontextを開く。
/// `kernel_main`が割り込み経路を立てるとき一度だけ呼ぶ。`base`の窓は
/// `context`のclaim blockまでmap済みでなければならない。
pub fn init(base: usize, context: usize) {
    BOOT_CONTEXT.store(context, Ordering::Relaxed);
    PLIC_BASE.store(base, Ordering::Relaxed);
    boot_context().open();
}

/// sourceをboot hartのS-mode contextへ配送するよう優先度とenable bitを
/// 立てる。PLIC未初期化のmachineでは何もしない。
pub fn enable(source: u32) {
    if PLIC_BASE.load(Ordering::Relaxed) == 0 {
        return;
    }
    boot_context().enable(source);
}

/// `source`がPLICでpendingかを読む。`smp-irq`検査の診断用で、配送先の
/// contextとは無関係にgatewayが割り込みを受けたかを示す。
#[cfg(feature = "qemu-test-smp-irq")]
pub fn is_pending(source: u32) -> bool {
    // Safety: pending bitmapはPLIC窓の先頭page内にあり、volatile readである。
    let word =
        unsafe { core::ptr::read_volatile(register(PENDING_BASE + (source / 32) as usize * 4)) };
    word & (1 << (source % 32)) != 0
}

/// pendingなexternal割り込みをclaimし、sourceごとの処置を行ってcompleteする。
/// trap handler (SIE=1経路) と、S-mode割り込みを遮断したまま`wfi`/pollする
/// 待機窓 (SEIP pending経路) の両方が呼ぶ。PLIC未初期化のmachineでは何もしない。
pub fn handle_external_pending() {
    if PLIC_BASE.load(Ordering::Relaxed) == 0 {
        return;
    }
    let context = boot_context();
    loop {
        let source = context.claim();
        if source == 0 {
            return;
        }
        if source == UART_IRQ {
            UART_IRQ_CLAIMS.fetch_add(1, Ordering::Relaxed);
            // 16550のRX-ready割り込みはFIFOにbyteが残る限りlevelで再発火
            // し続ける。byteの消費はconsumerのpollへ任せるため、drainが
            // 終わるまでdevice側の割り込みをmaskして暴走を止める。
            crate::drivers::uart::Uart::for_target().mask_rx_interrupt();
        } else if (VIRTIO_IRQ_FIRST..=VIRTIO_IRQ_LAST).contains(&source) {
            VIRTIO_IRQ_CLAIMS[source as usize].fetch_add(1, Ordering::Relaxed);
            // `BlockedOnIo`で寝ているprocessをrun loopへ起こすedgeを立てる。
            BLK_IO_NOTIFIED.store(true, Ordering::Relaxed);
            // virtioのused-buffer割り込みはlevelであり、device側をackして
            // lineを下げる。ringの消費自体はcallerのdrainに任せる。
            crate::drivers::virtio_mmio::ack_irq_source(source);
        }
        context.complete(source);
    }
}

/// これまでにclaimしたUART RX割り込みの回数。`irq-uart`検査が、
/// stdin待ちprocessの起床がpollingではなく割り込み経由だったことを観測する。
#[cfg(feature = "qemu-test-irq-uart")]
pub fn uart_irq_claims() -> usize {
    UART_IRQ_CLAIMS.load(Ordering::Relaxed)
}

/// virtio deviceのused-buffer割り込み通知をedgeとして消費する。
/// `BlockedOnIo`で寝ているprocessをrun loopが起こすための通知であり、
/// 値そのものではなく一度だけ`true`を返す。PLIC未初期化では常に`false`。
pub fn take_blk_io_notified() -> bool {
    BLK_IO_NOTIFIED.swap(false, Ordering::Relaxed)
}

/// `BLK_IO_NOTIFIED`を消費せず読む。blocked待機loopのbreak条件に使い、
/// flagの消費自体は起床判定を行うdispatch loopへ委ねる。
pub fn blk_io_notified() -> bool {
    BLK_IO_NOTIFIED.load(Ordering::Relaxed)
}

/// これまでにclaimしたvirtio割り込みの回数。`irq-blk`検査が、
/// disk I/Oの完了がpollingではなく割り込み経由だったことを観測する。
#[cfg(feature = "qemu-test-irq-blk")]
pub fn virtio_irq_claims() -> usize {
    VIRTIO_IRQ_CLAIMS
        .iter()
        .map(|claims| claims.load(Ordering::Relaxed))
        .sum()
}

/// `source`番のvirtio割り込みをこれまでにclaimした回数。`net-arp`/`net-ping`
/// 検査がnet deviceのused-buffer割り込みが実際にPLIC経由で届いたことを観測する。
#[cfg(any(feature = "qemu-test-net-arp", feature = "qemu-test-net-ping"))]
pub fn virtio_irq_claims_for(source: u32) -> usize {
    if !(VIRTIO_IRQ_FIRST..=VIRTIO_IRQ_LAST).contains(&source) {
        return 0;
    }
    VIRTIO_IRQ_CLAIMS[source as usize].load(Ordering::Relaxed)
}

/// `irq-uart`診断用のread-back。base、boot hartのS-mode context番号と
/// そのenable word 0・threshold、UART sourceのpriorityを返す。PLIC未初期化
/// では全て0を返す。
#[cfg(feature = "qemu-test-irq-uart")]
pub fn debug_state() -> (usize, usize, u32, u32, u32) {
    let base = PLIC_BASE.load(Ordering::Relaxed);
    if base == 0 {
        return (0, 0, 0, 0, 0);
    }
    let context = BOOT_CONTEXT.load(Ordering::Relaxed);
    // Safety: `init`済みのPLIC MMIOへのvolatile readである。
    unsafe {
        let enable =
            core::ptr::read_volatile(register(ENABLE_BASE + context * ENABLE_CONTEXT_STRIDE));
        let threshold =
            core::ptr::read_volatile(register(THRESHOLD_BASE + context * CONTEXT_BLOCK_STRIDE));
        let priority = core::ptr::read_volatile(register(PRIORITY_BASE + UART_IRQ as usize * 4));
        (base, context, enable, threshold, priority)
    }
}
