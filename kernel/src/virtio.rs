//! virtio-mmio (modern interface、Version 2と3) の共通部分。register file offset、
//! MMIOアクセス境界[`Mmio`]、virtqueueのdesc/avail/used ring、statusと
//! desc flagの定数をblock・netの両driverで共有する。
//!
//! queue/request領域は呼び出し側が所有する4 KiB整列領域とし、kernelの
//! 恒等mapにより領域アドレスがそのままdeviceへ渡す物理アドレスになる。

use core::sync::atomic::{Ordering, fence};

/// MMIO register fileのoffset (virtio-mmio modern interface)。
pub mod reg {
    pub const MAGIC: usize = 0x00;
    pub const VERSION: usize = 0x04;
    pub const DEVICE_ID: usize = 0x08;
    pub const DEVICE_FEATURES: usize = 0x10;
    pub const DEVICE_FEATURES_SEL: usize = 0x14;
    pub const DRIVER_FEATURES: usize = 0x20;
    pub const DRIVER_FEATURES_SEL: usize = 0x24;
    pub const QUEUE_SEL: usize = 0x30;
    pub const QUEUE_NUM_MAX: usize = 0x34;
    pub const QUEUE_NUM: usize = 0x38;
    pub const QUEUE_READY: usize = 0x44;
    pub const QUEUE_NOTIFY: usize = 0x50;
    pub const INTERRUPT_STATUS: usize = 0x60;
    pub const INTERRUPT_ACK: usize = 0x64;
    pub const STATUS: usize = 0x70;
    pub const QUEUE_DESC_LO: usize = 0x80;
    pub const QUEUE_DESC_HI: usize = 0x84;
    pub const QUEUE_DRIVER_LO: usize = 0x90;
    pub const QUEUE_DRIVER_HI: usize = 0x94;
    pub const QUEUE_DEVICE_LO: usize = 0xa0;
    pub const QUEUE_DEVICE_HI: usize = 0xa4;
    /// device config領域の版。deviceがconfigを書き換えるたびに値が変わる。
    pub const CONFIG_GENERATION: usize = 0xfc;
    /// device config領域の起点。以降のlayoutはdevice種別ごとに異なる。
    pub const CONFIG: usize = 0x100;
}

pub const MMIO_MAGIC: u32 = 0x7472_6976;
/// modern interfaceの`Version`。legacy interfaceは1を返す。
pub const MMIO_VERSION: u32 = 2;
/// `Version` 3のdeviceは、`Status`への0のwriteが返った後もresetを続けて
/// よく、`Status`が0へ戻ったときにresetを終える (spec 4.2.2)。`begin_init`
/// はどちらの版でも`Status`の0を待つため、2と同じ手順で扱える。
pub const MMIO_VERSION_3: u32 = 3;

pub const STATUS_ACK: u32 = 1;
pub const STATUS_DRIVER: u32 = 2;
pub const STATUS_DRIVER_OK: u32 = 4;
pub const STATUS_FEATURES_OK: u32 = 8;

/// `InterruptStatus`のbit。bit 0がused buffer notification、bit 1が
/// configuration change notificationで、ほかのbitは未定義である。
pub const INTERRUPT_USED_BUFFER: u32 = 1;
pub const INTERRUPT_CONFIG_CHANGE: u32 = 2;

/// VIRTIO_F_VERSION_1。features high wordのbit 0 (=bit 32)。
pub const FEATURE_VERSION_1_HI: u32 = 1;

/// virtqueueの長さ。desc(16B)×8で128 byteと小さく、1 page内にqueueの
/// 3領域とrequest/data bufferを収められる上限である。
pub const QUEUE_LEN: usize = 8;
pub const DESC_NEXT: u16 = 1;
pub const DESC_WRITE: u16 = 2;

/// device応答を待つpollの上限。QEMU上では即応答するので、これは
/// device故障時の暴走防止である。
pub const POLL_LIMIT: u32 = 5_000_000;

/// `read_config`が読み直す上限。`ConfigGeneration`はdeviceがconfigを
/// 書き換えたときだけ変わるため、続けて食い違うのはdevice故障である。
pub const CONFIG_READ_ATTEMPTS: u32 = 64;

/// device MMIO register fileへのアクセスを抽象化する。実機側はvolatile
/// load/store (control registerは32-bit、config空間はfieldの幅)、host
/// testはregister配列+queue消化を真似る。
pub trait Mmio {
    fn read32(&self, offset: usize) -> u32;
    fn write32(&mut self, offset: usize, value: u32);

    /// config spaceのbyte読み取り。MAC address等の8-bit fieldは、virtio
    /// spec (4.2.2.2) どおり8-bit幅のaccessで読む。32-bit loadで代用すると
    /// 隣のfieldまで読み、fieldがconfig空間の末尾にあれば範囲外になる。
    fn read8(&self, offset: usize) -> u8;

    /// deviceが立てた割り込みをackする。割り込みを使う経路 (PLIC claim)
    /// だけが呼び、polling経路では不要である。`InterruptStatus`の未定義の
    /// bitは無視し、ackにも立てない (spec 4.2.2.2)。
    fn interrupt_ack(&mut self) {
        let status = self.read32(reg::INTERRUPT_STATUS);
        self.write32(
            reg::INTERRUPT_ACK,
            status & (INTERRUPT_USED_BUFFER | INTERRUPT_CONFIG_CHANGE),
        );
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Desc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

#[repr(C)]
pub struct AvailRing {
    pub flags: u16,
    pub idx: u16,
    pub ring: [u16; QUEUE_LEN],
    pub used_event: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct UsedElem {
    pub id: u32,
    pub len: u32,
}

#[repr(C)]
pub struct UsedRing {
    pub flags: u16,
    pub idx: u16,
    pub elems: [UsedElem; QUEUE_LEN],
    pub avail_event: u16,
}

/// 1 queueのdesc/avail/usedの3領域。各deviceのregion構造がフィールド
/// として持ち、`setup_queue`がこの構造の物理アドレスを登録する。
#[repr(C)]
pub struct QueueRings {
    pub desc: [Desc; QUEUE_LEN],
    pub avail: AvailRing,
    pub used: UsedRing,
}

/// queue `index`へ`desc`/`avail`/`used`の3領域を登録しreadyにする。
/// 各領域はdevice固有region内の配置を指す物理アドレスで、連続している
/// 必要はない。split virtqueueの長さは2の冪でなければならないため
/// (spec 2.7)、`QUEUE_LEN`とdevice最大の小さい方を超えない最大の2の冪を
/// 選ぶ。それが`min_len`未満か、deviceがqueueを持たない (最大値0) なら
/// `None`を返し、呼び出し側がdevice固有のerrorへ写像する。戻り値は実際に
/// 登録したqueue長。
pub fn setup_queue<M: Mmio>(
    mmio: &mut M,
    index: u32,
    desc: *const Desc,
    avail: *const AvailRing,
    used: *const UsedRing,
    min_len: usize,
) -> Option<u16> {
    mmio.write32(reg::QUEUE_SEL, index);
    let max = mmio.read32(reg::QUEUE_NUM_MAX) as usize;
    let queue_len = match max.min(QUEUE_LEN) {
        0 => return None,
        len => 1 << len.ilog2(),
    };
    if queue_len < min_len {
        return None;
    }
    mmio.write32(reg::QUEUE_NUM, queue_len as u32);
    let mut write_addr = |lo: usize, hi: usize, addr: u64| {
        mmio.write32(lo, addr as u32);
        mmio.write32(hi, (addr >> 32) as u32);
    };
    write_addr(reg::QUEUE_DESC_LO, reg::QUEUE_DESC_HI, desc as u64);
    write_addr(reg::QUEUE_DRIVER_LO, reg::QUEUE_DRIVER_HI, avail as u64);
    write_addr(reg::QUEUE_DEVICE_LO, reg::QUEUE_DEVICE_HI, used as u64);
    // 領域の初期化内容をdeviceのqueue読み取りより先に可視化する。
    fence(Ordering::SeqCst);
    mmio.write32(reg::QUEUE_READY, 1);
    Some(queue_len as u16)
}

/// `begin_init`の失敗理由。`WrongDeviceId`は期待と違うdevice idを
/// 値として持ち、呼び出し側がdevice固有のerror variantへ写像する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitError {
    BadMagic,
    UnsupportedVersion(u32),
    WrongDeviceId(u32),
    Timeout,
}

/// magic値・version・device idの検証とreset→ACK→DRIVERの遷移。
/// feature negotiationの直前まで共通手順を進める。
pub fn begin_init<M: Mmio>(mmio: &mut M, expected_device_id: u32) -> Result<(), InitError> {
    if mmio.read32(reg::MAGIC) != MMIO_MAGIC {
        return Err(InitError::BadMagic);
    }
    let version = mmio.read32(reg::VERSION);
    if version != MMIO_VERSION && version != MMIO_VERSION_3 {
        return Err(InitError::UnsupportedVersion(version));
    }
    let device_id = mmio.read32(reg::DEVICE_ID);
    if device_id != expected_device_id {
        return Err(InitError::WrongDeviceId(device_id));
    }

    // reset → ACK → DRIVER。resetは`Status`が0へ戻るまで待つ。Version 2の
    // deviceは0のwriteの間に終えるが、3のdeviceは後から終えてよい。
    mmio.write32(reg::STATUS, 0);
    if !(0..POLL_LIMIT).any(|_| mmio.read32(reg::STATUS) == 0) {
        return Err(InitError::Timeout);
    }
    mmio.write32(reg::STATUS, STATUS_ACK);
    mmio.write32(reg::STATUS, STATUS_ACK | STATUS_DRIVER);
    Ok(())
}

/// device config領域を`read`で読み、前後の`ConfigGeneration`が一致した
/// ときだけ結果を返す。64-bit fieldや複数fieldの読み取りは原子的では
/// ないため、spec (2.5.1) の手順どおり、間にdeviceがconfigを書き換えたら
/// 読み直す。`CONFIG_READ_ATTEMPTS`回続けて食い違えば`None`を返す。
pub fn read_config<M: Mmio, T>(mmio: &M, mut read: impl FnMut(&M) -> T) -> Option<T> {
    for _ in 0..CONFIG_READ_ATTEMPTS {
        let before = mmio.read32(reg::CONFIG_GENERATION);
        let value = read(mmio);
        if mmio.read32(reg::CONFIG_GENERATION) == before {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::cell::{Cell, RefCell};
    use std::vec::Vec;

    use super::{
        AvailRing, CONFIG_READ_ATTEMPTS, Desc, InitError, MMIO_MAGIC, MMIO_VERSION, MMIO_VERSION_3,
        Mmio, POLL_LIMIT, STATUS_ACK, STATUS_DRIVER, UsedRing, begin_init, read_config, reg,
        setup_queue,
    };

    /// 試験で使うdevice id。値に意味は無い。
    const DEVICE_ID: u32 = 2;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Access {
        Word(usize),
        Byte(usize),
        Write(usize, u32),
    }

    /// accessを順に記録するregister file。`generation`はn回目 (0起点) の
    /// `ConfigGeneration`読み取りが返す値を決める。`Status`への0のwriteの
    /// 後は、`reset_polls`回だけ非0を返してから0を返す。`Status`の読み取りは
    /// 回数だけを数え、記録しない。
    struct Registers {
        words: [u32; 64],
        generation: fn(u32) -> u32,
        generation_reads: Cell<u32>,
        reset_polls: u32,
        reset_polls_left: Cell<u32>,
        status_reads: Cell<u32>,
        config: [u8; 8],
        log: RefCell<Vec<Access>>,
    }

    impl Registers {
        fn new(generation: fn(u32) -> u32) -> Self {
            Self {
                words: [0; 64],
                generation,
                generation_reads: Cell::new(0),
                reset_polls: 0,
                reset_polls_left: Cell::new(0),
                status_reads: Cell::new(0),
                config: [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
                log: RefCell::new(Vec::new()),
            }
        }

        /// magic値と`version`、`device_id`を返すdevice。
        fn device(version: u32, device_id: u32) -> Self {
            let mut registers = Self::new(|_| 0);
            registers.words[reg::MAGIC / 4] = MMIO_MAGIC;
            registers.words[reg::VERSION / 4] = version;
            registers.words[reg::DEVICE_ID / 4] = device_id;
            registers
        }

        fn writes(&self) -> Vec<(usize, u32)> {
            self.log
                .borrow()
                .iter()
                .filter_map(|access| match *access {
                    Access::Write(offset, value) => Some((offset, value)),
                    _ => None,
                })
                .collect()
        }
    }

    impl Mmio for Registers {
        fn read32(&self, offset: usize) -> u32 {
            match offset {
                reg::STATUS => {
                    self.status_reads.set(self.status_reads.get() + 1);
                    let left = self.reset_polls_left.get();
                    if left > 0 {
                        self.reset_polls_left.set(left - 1);
                        return STATUS_ACK;
                    }
                    self.words[reg::STATUS / 4]
                }
                reg::CONFIG_GENERATION => {
                    self.log.borrow_mut().push(Access::Word(offset));
                    let n = self.generation_reads.get();
                    self.generation_reads.set(n + 1);
                    (self.generation)(n)
                }
                _ => {
                    self.log.borrow_mut().push(Access::Word(offset));
                    self.words[offset / 4]
                }
            }
        }

        fn write32(&mut self, offset: usize, value: u32) {
            self.log.borrow_mut().push(Access::Write(offset, value));
            self.words[offset / 4] = value;
            if offset == reg::STATUS && value == 0 {
                self.reset_polls_left.set(self.reset_polls);
            }
        }

        fn read8(&self, offset: usize) -> u8 {
            self.log.borrow_mut().push(Access::Byte(offset));
            self.config[offset - reg::CONFIG]
        }
    }

    // Catches rejecting a Version 3 device, or accepting a legacy (1) or
    // unknown version and then touching more registers.
    #[test]
    fn begin_init_accepts_versions_2_and_3_only() {
        for version in [MMIO_VERSION, MMIO_VERSION_3] {
            let mut registers = Registers::device(version, DEVICE_ID);
            assert_eq!(begin_init(&mut registers, DEVICE_ID), Ok(()), "{version}");
        }
        for version in [1, 4] {
            let mut registers = Registers::device(version, DEVICE_ID);
            assert_eq!(
                begin_init(&mut registers, DEVICE_ID),
                Err(InitError::UnsupportedVersion(version))
            );
            assert_eq!(
                *registers.log.borrow(),
                [Access::Word(reg::MAGIC), Access::Word(reg::VERSION)]
            );
        }
    }

    // Catches initializing a slot without the virtio magic, an empty slot
    // (DeviceID 0) or a device of another type: the driver stops reading at
    // the failed check and writes nothing (spec 4.2.3.1.1).
    #[test]
    fn begin_init_leaves_a_foreign_or_empty_slot_untouched() {
        let mut registers = Registers::device(MMIO_VERSION, DEVICE_ID);
        registers.words[reg::MAGIC / 4] = 0;
        assert_eq!(
            begin_init(&mut registers, DEVICE_ID),
            Err(InitError::BadMagic)
        );
        assert_eq!(*registers.log.borrow(), [Access::Word(reg::MAGIC)]);

        for device_id in [0, 1] {
            let mut registers = Registers::device(MMIO_VERSION, device_id);
            assert_eq!(
                begin_init(&mut registers, DEVICE_ID),
                Err(InitError::WrongDeviceId(device_id))
            );
            assert_eq!(
                *registers.log.borrow(),
                [
                    Access::Word(reg::MAGIC),
                    Access::Word(reg::VERSION),
                    Access::Word(reg::DEVICE_ID),
                ]
            );
        }
    }

    // Catches treating the reset as done before Status reads back 0, which a
    // Version 3 device may take a while to do, or skipping a status step.
    #[test]
    fn begin_init_waits_for_status_to_read_zero_after_the_reset() {
        let mut registers = Registers::device(MMIO_VERSION_3, DEVICE_ID);
        registers.reset_polls = 3;
        assert_eq!(begin_init(&mut registers, DEVICE_ID), Ok(()));
        assert_eq!(registers.status_reads.get(), 4);
        assert_eq!(
            registers.writes(),
            [
                (reg::STATUS, 0),
                (reg::STATUS, STATUS_ACK),
                (reg::STATUS, STATUS_ACK | STATUS_DRIVER),
            ]
        );
    }

    // Catches waiting forever, or polling other than exactly POLL_LIMIT
    // times, on a device whose reset never finishes.
    #[test]
    fn begin_init_times_out_when_the_reset_never_finishes() {
        let mut registers = Registers::device(MMIO_VERSION, DEVICE_ID);
        registers.reset_polls = u32::MAX;
        assert_eq!(
            begin_init(&mut registers, DEVICE_ID),
            Err(InitError::Timeout)
        );
        assert_eq!(registers.status_reads.get(), POLL_LIMIT);
        assert_eq!(registers.writes(), [(reg::STATUS, 0)]);
    }

    // Catches acking nothing, or echoing undefined InterruptStatus bits back
    // into InterruptACK.
    #[test]
    fn interrupt_ack_acks_only_the_defined_bits() {
        let mut registers = Registers::device(MMIO_VERSION, DEVICE_ID);
        registers.words[reg::INTERRUPT_STATUS / 4] = 0b1111;
        registers.interrupt_ack();
        assert_eq!(registers.writes(), [(reg::INTERRUPT_ACK, 0b11)]);
    }

    fn rings() -> (*const Desc, *const AvailRing, *const UsedRing) {
        (
            0x1_2345_6000usize as *const Desc,
            0x2_0000_0100usize as *const AvailRing,
            0x3_0000_0200usize as *const UsedRing,
        )
    }

    // Catches a queue length that is not a power of two (split rings need
    // one), one above QUEUE_LEN or the device maximum, one too short for the
    // caller's descriptor chain, or a queue set up on a device without one.
    #[test]
    fn setup_queue_picks_the_largest_power_of_two_the_device_allows() {
        let (desc, avail, used) = rings();
        for (max, min_len, expected) in [
            (1, 1, Some(1)),
            (6, 1, Some(4)),
            (8, 1, Some(8)),
            (1000, 1, Some(8)),
            (4, 3, Some(4)),
            // 3 descを要する呼び出し側には、最大3でも2の冪の2しか使えない。
            (3, 3, None),
            (1, 2, None),
            (0, 1, None),
        ] {
            let mut registers = Registers::device(MMIO_VERSION, DEVICE_ID);
            registers.words[reg::QUEUE_NUM_MAX / 4] = max;
            assert_eq!(
                setup_queue(&mut registers, 0, desc, avail, used, min_len),
                expected,
                "max {max}, min_len {min_len}"
            );
            match expected {
                Some(len) => assert_eq!(registers.words[reg::QUEUE_NUM / 4], u32::from(len)),
                None => assert_eq!(registers.writes(), [(reg::QUEUE_SEL, 0)]),
            }
        }
    }

    // Catches registering the rings out of order or dropping an address
    // half: QUEUE_SEL comes first and QUEUE_READY last, with each 64-bit
    // address written as its low word, then its high word.
    #[test]
    fn setup_queue_writes_the_ring_addresses_before_queue_ready() {
        let (desc, avail, used) = rings();
        let mut registers = Registers::device(MMIO_VERSION, DEVICE_ID);
        registers.words[reg::QUEUE_NUM_MAX / 4] = 8;
        assert_eq!(
            setup_queue(&mut registers, 1, desc, avail, used, 3),
            Some(8)
        );
        assert_eq!(
            registers.writes(),
            [
                (reg::QUEUE_SEL, 1),
                (reg::QUEUE_NUM, 8),
                (reg::QUEUE_DESC_LO, 0x2345_6000),
                (reg::QUEUE_DESC_HI, 1),
                (reg::QUEUE_DRIVER_LO, 0x100),
                (reg::QUEUE_DRIVER_HI, 2),
                (reg::QUEUE_DEVICE_LO, 0x200),
                (reg::QUEUE_DEVICE_HI, 3),
                (reg::QUEUE_READY, 1),
            ]
        );
    }

    // Catches skipping the generation check, or reading the generation only
    // before or only after the fields.
    #[test]
    fn read_config_brackets_a_stable_read_with_two_generation_reads() {
        let registers = Registers::new(|_| 7);
        let value = read_config(&registers, |regs| {
            [regs.read8(reg::CONFIG + 1), regs.read8(reg::CONFIG + 2)]
        });
        assert_eq!(value, Some([0x22, 0x33]));
        assert_eq!(
            *registers.log.borrow(),
            [
                Access::Word(reg::CONFIG_GENERATION),
                Access::Byte(reg::CONFIG + 1),
                Access::Byte(reg::CONFIG + 2),
                Access::Word(reg::CONFIG_GENERATION),
            ]
        );
    }

    // Catches returning fields read across a configuration change: the first
    // attempt straddles a generation bump, so only the second one counts.
    #[test]
    fn read_config_repeats_a_read_that_straddled_a_generation_change() {
        let registers = Registers::new(|n| u32::from(n > 0));
        let mut attempts = 0;
        let value = read_config(&registers, |_| {
            attempts += 1;
            attempts
        });
        assert_eq!(value, Some(2));
        assert_eq!(registers.generation_reads.get(), 4);
    }

    // Catches an unbounded retry loop: a device whose generation never
    // settles is given up on after CONFIG_READ_ATTEMPTS attempts.
    #[test]
    fn read_config_gives_up_when_the_generation_never_settles() {
        let registers = Registers::new(|n| n);
        let mut attempts = 0;
        assert_eq!(read_config(&registers, |_| attempts += 1), None);
        assert_eq!(attempts, CONFIG_READ_ATTEMPTS);
        assert_eq!(registers.generation_reads.get(), 2 * CONFIG_READ_ATTEMPTS);
    }
}
