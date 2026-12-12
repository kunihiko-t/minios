//! Flattened Device Tree (FDT/DTB) の読み取り。
//!
//! OpenSBIは`a1`へDTBの物理addressを渡す。QEMU `virt`はFDTをDRAM上端から
//! 2 MiB下の2 MiB整列境界へ置くため、MiniOSはRAM最後の2 MiBを予約し、
//! boot payload窓をその直下へ置く。
//!
//! パーサーは`&[u8]`だけを対象とする純粋ロジックであり、ホストテストで
//! 検証する。`kernel_main`が一度だけ呼び、結果を[`MachineSpec`]として保持する。

use core::ops::Range;

use minios_abi::boot::BUNDLE_MAX_LEN;

/// QEMUがFDTを配置するDRAM上端の予約長。payload窓はこの直下に置く。
pub const FDT_RESERVED_LEN: usize = 2 * 1024 * 1024;

const FDT_MAGIC: u32 = 0xd00d_feed;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_NOP: u32 = 4;
const FDT_END: u32 = 9;

/// 同時に開いているnodeの数（root nodeを含む）の上限。rootを深さ0と数えると
/// QEMU `virt`の最深nodeは深さ4（`/cpus/cpu-map/cluster0/core0`）で、開いた
/// nodeは5個になる。8はこれに余裕を持たせた値であり、超えるDTBは
/// `BadStructure`として全体を拒否する。
const MAX_DEPTH: usize = 8;
/// node名とproperty名の読み取り上限。QEMUが出す名前はすべてこれより短い。
const MAX_NAME: usize = 64;

/// PLIC contextを記録するhart idの上限。MiniOSはこれ以上のhart idでは
/// 動かないため、`interrupts-extended`のうち該当hartを指す組は読み飛ばす。
pub const PLIC_HARTS_MAX: usize = 8;
/// PLIC仕様が定めるcontext数の上限。これ以上の位置にある組は採らない。
pub const PLIC_CONTEXTS_MAX: usize = 15_872;
/// PLIC仕様が定めるsource番号の上限（この値は含まない）。source 0は
/// 「割り込みなし」に予約され、使えるのは1から1023である。
pub const PLIC_SOURCES_MAX: u32 = 1024;
/// RISC-Vの割り込みcauseでS-mode external割り込みを表す番号。PLICの
/// `interrupts-extended`は各contextを`<cpu-intcのphandle cause>`で記述する。
const IRQ_S_EXT: u32 = 9;

const HEADER_LEN: usize = 40;
/// このparserが読めるFDTのversion。`size_dt_struct`はversion 17で加わった。
const FDT_VERSION: u32 = 17;
/// 親nodeが`#address-cells`と`#size-cells`を書かないときの既定値。
/// devicetree仕様の既定値であり、libfdtの`fdt_address_cells`と
/// `fdt_size_cells`も同じ値を返す。
const DEFAULT_CELLS: (u32, u32) = (2, 1);

/// DTBから取り出したmachine記述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineSpec {
    /// `/memory`のreg第1エントリが示す物理RAM全体。
    pub ram: Range<usize>,
    /// `ns16550a`/`ns16550`互換の先頭nodeのregベース。
    pub uart_base: usize,
    /// `/cpus`の`timebase-frequency`。
    pub timebase_hz: u64,
    /// `compatible="virtio,mmio"`の各nodeのregベース（発見順、最大
    /// [`VIRTIO_MMIO_MAX`]個）。
    pub virtio_mmio: [usize; VIRTIO_MMIO_MAX],
    /// `virtio_mmio`の各nodeの`interrupts`先頭cell（PLIC source番号）。
    /// nodeが`interrupts`を持たないslotは0であり、そのdeviceの割り込みは
    /// 有効化されない。[`PLIC_SOURCES_MAX`]以上の番号も0にする。
    pub virtio_mmio_irq: [u32; VIRTIO_MMIO_MAX],
    /// `virtio_mmio`の有効個数。
    pub virtio_mmio_count: usize,
    /// `sifive,plic-1.0.0`/`riscv,plic0`互換の先頭nodeのregベース。
    /// PLICを持たないmachine記述では0となり、その場合kernelは割り込み
    /// 経路を初期化せずpollingだけで動く。
    pub plic_base: usize,
    /// PLICの`interrupts-extended`から読んだ、hart idごとのS-mode context番号。
    /// indexがhart id（[`PLIC_HARTS_MAX`]未満）で、FDTがそのhartのS-mode
    /// external割り込みを記述しない場合は`None`。
    pub plic_s_contexts: [Option<usize>; PLIC_HARTS_MAX],
    /// `google,goldfish-rtc`互換の先頭nodeのregベース。RTCを持たない
    /// machine記述では0となり、kernelは実時刻を返せない（`realtime`が
    /// `ENODEV`）。
    pub rtc_base: usize,
    /// `rtc_base`のnodeが持つ`interrupts`の先頭cell（PLIC source番号）。
    /// RTCが無いか`interrupts`を持たない場合は0。[`PLIC_SOURCES_MAX`]以上の
    /// 番号も0にする。
    pub rtc_irq: u32,
}

/// QEMU virtが提供するvirtio-mmio transportのslot数。
pub const VIRTIO_MMIO_MAX: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FdtError {
    BadMagic,
    Truncated,
    UnsupportedVersion,
    BadStructure,
    MissingMemory,
    MissingUart,
    MissingTimebase,
    /// DTBは読めたが、MiniOSの配置契約に合わないRAM構成だった。
    UnsupportedMachine,
}

/// 走査中のnodeひとつ分の状態。`reg`の解読には親nodeのcellsを使う。
#[derive(Default)]
struct NodeScan<'a> {
    name_is_memory: bool,
    name_is_cpus: bool,
    device_is_memory: bool,
    device_is_cpu: bool,
    has_ns16550: bool,
    is_virtio_mmio: bool,
    has_plic: bool,
    has_goldfish_rtc: bool,
    is_cpu_intc: bool,
    reg_cells: (u32, u32),
    reg_first: Option<(u64, u64)>,
    irq_first: Option<u32>,
    interrupt_cells: Option<u32>,
    phandle: Option<u32>,
    interrupts_extended: Option<&'a [u8]>,
    timebase: Option<u32>,
}

impl MachineSpec {
    /// DTBを検証し、MiniOSが必要とするmachine記述を取り出す。
    ///
    /// 構造と必要nodeの両方を確認する。不正なblobや、RAM・UART・
    /// timebaseを欠くmachine記述は`Err`で拒否する。
    pub fn from_dtb(bytes: &[u8]) -> Result<Self, FdtError> {
        let spec = parse_machine_spec(bytes)?;
        // RAM範囲がpayload窓とFDT予約を収められないmachineは受け付けない。
        let minimum = FDT_RESERVED_LEN + BUNDLE_MAX_LEN as usize;
        let aligned = spec.ram.start % 4096 == 0 && spec.ram.end % 4096 == 0;
        if !aligned || spec.ram.len() <= minimum || spec.uart_base == 0 {
            return Err(FdtError::UnsupportedMachine);
        }
        Ok(spec)
    }

    /// boot payloadの予約窓。FDT予約領域の直下の`BUNDLE_MAX_LEN`だけ。
    pub fn payload_window(&self) -> Range<usize> {
        let end = self.ram.end - FDT_RESERVED_LEN;
        end - BUNDLE_MAX_LEN as usize..end
    }

    /// フレームアロケーターが管理する物理RAMの上端。
    pub fn managed_end(&self) -> usize {
        self.payload_window().start
    }

    /// FDTが置かれるRAM最後の予約領域。
    pub fn fdt_region(&self) -> Range<usize> {
        self.ram.end - FDT_RESERVED_LEN..self.ram.end
    }

    /// `hart`のS-mode external割り込みを受けるPLIC context番号。PLICが無いか、
    /// FDTが`hart`のS-mode接続を記述しないmachineでは`None`を返し、kernelは
    /// そのhartで割り込み経路を立てずpollingだけで動く。
    pub fn plic_s_context(&self, hart: usize) -> Option<usize> {
        if self.plic_base == 0 {
            return None;
        }
        self.plic_s_contexts.get(hart).copied().flatten()
    }
}

fn read_be32(bytes: &[u8], offset: usize) -> Result<u32, FdtError> {
    let field = bytes.get(offset..offset + 4).ok_or(FdtError::Truncated)?;
    Ok(u32::from_be_bytes(
        field.try_into().map_err(|_| FdtError::Truncated)?,
    ))
}

fn parse_machine_spec(bytes: &[u8]) -> Result<MachineSpec, FdtError> {
    if bytes.len() < HEADER_LEN {
        return Err(FdtError::Truncated);
    }
    if read_be32(bytes, 0)? != FDT_MAGIC {
        return Err(FdtError::BadMagic);
    }
    let totalsize = read_be32(bytes, 4)? as usize;
    if totalsize < HEADER_LEN || totalsize > bytes.len() {
        return Err(FdtError::Truncated);
    }
    let dtb = &bytes[..totalsize];
    let off_struct = read_be32(dtb, 8)? as usize;
    let off_strings = read_be32(dtb, 12)? as usize;
    let version = read_be32(dtb, 20)?;
    let last_compatible = read_be32(dtb, 24)?;
    // version 17より前のheaderは`size_dt_struct`を持たない。`last_comp_version`は
    // そのblobを読めるもっとも古いversionであり、17を超えるblobはversion 17の
    // 読み手と互換がない。QEMUはversion 17、last_comp_version 16を出す。
    if version < FDT_VERSION || last_compatible > FDT_VERSION {
        return Err(FdtError::UnsupportedVersion);
    }
    let size_strings = read_be32(dtb, 32)? as usize;
    let size_struct = read_be32(dtb, 36)? as usize;
    let structure = dtb
        .get(off_struct..off_struct + size_struct)
        .ok_or(FdtError::Truncated)?;
    let strings = dtb
        .get(off_strings..off_strings + size_strings)
        .ok_or(FdtError::Truncated)?;

    walk_structure(structure, strings)
}

fn prop_name(strings: &[u8], offset: usize) -> Result<&str, FdtError> {
    let tail = strings.get(offset..).ok_or(FdtError::BadStructure)?;
    let end = tail
        .iter()
        .position(|byte| *byte == 0)
        .ok_or(FdtError::BadStructure)?;
    if end > MAX_NAME {
        return Err(FdtError::BadStructure);
    }
    core::str::from_utf8(&tail[..end]).map_err(|_| FdtError::BadStructure)
}

/// `reg`の先頭エントリを`#address-cells`/`#size-cells`で解読する。
/// cellsは0、1、2 (field無し、32ビット、64ビット) だけを受け付ける。
fn decode_reg(value: &[u8], cells: (u32, u32)) -> Result<(u64, u64), FdtError> {
    fn cell_bytes(value: &[u8], cursor: &mut usize, cells: u32) -> Result<u64, FdtError> {
        match cells {
            // `#size-cells = <0>`はsize fieldそのものを持たないことを表す
            // (`/cpus`以下の`cpu@n`の`reg`がこの形を取る)。
            0 => Ok(0),
            1 => {
                let number = read_be32(value, *cursor).map_err(|_| FdtError::BadStructure)?;
                *cursor += 4;
                Ok(u64::from(number))
            }
            2 => {
                let high = read_be32(value, *cursor).map_err(|_| FdtError::BadStructure)?;
                let low = read_be32(value, *cursor + 4).map_err(|_| FdtError::BadStructure)?;
                *cursor += 8;
                Ok((u64::from(high) << 32) | u64::from(low))
            }
            _ => Err(FdtError::BadStructure),
        }
    }
    let mut cursor = 0;
    let address = cell_bytes(value, &mut cursor, cells.0)?;
    let size = cell_bytes(value, &mut cursor, cells.1)?;
    Ok((address, size))
}

fn compatible_has_virtio_mmio(value: &[u8]) -> bool {
    value
        .split(|byte| *byte == 0)
        .any(|entry| entry == b"virtio,mmio")
}

fn compatible_has_ns16550(value: &[u8]) -> bool {
    value
        .split(|byte| *byte == 0)
        .any(|entry| entry == b"ns16550a" || entry == b"ns16550")
}

fn compatible_has_plic(value: &[u8]) -> bool {
    value
        .split(|byte| *byte == 0)
        .any(|entry| entry == b"sifive,plic-1.0.0" || entry == b"riscv,plic0")
}

fn compatible_has_goldfish_rtc(value: &[u8]) -> bool {
    value
        .split(|byte| *byte == 0)
        .any(|entry| entry == b"google,goldfish-rtc")
}

fn compatible_has_cpu_intc(value: &[u8]) -> bool {
    value
        .split(|byte| *byte == 0)
        .any(|entry| entry == b"riscv,cpu-intc")
}

fn device_type_is(value: &[u8], expected: &[u8]) -> bool {
    value.strip_suffix(b"\0").unwrap_or(value) == expected
}

/// PLICの`interrupts-extended`を`<phandle cause>`の組として読み、各組の位置を
/// context番号とする。S-mode external（cause 9）を指す組が、phandleの指す
/// cpu-intcを持つhartのS-mode contextになる。
///
/// `intc_harts`は`#interrupt-cells = <1>`を確かめたcpu-intcの
/// `(phandle, hart id)`だけを持つ。参照先がそこに無い組に出会ったら、以降の
/// 組の区切りを確かめられないため解読をやめ、残りのhartは`None`のままにする。
/// 組に割り切れない長さの値も壊れた記述として扱い、どのhartも決めない。
fn plic_s_contexts(
    interrupts_extended: &[u8],
    intc_harts: &[(u32, usize)],
) -> [Option<usize>; PLIC_HARTS_MAX] {
    let mut contexts = [None; PLIC_HARTS_MAX];
    let (pairs, rest) = interrupts_extended.as_chunks::<8>();
    if !rest.is_empty() {
        return contexts;
    }
    for (context, pair) in pairs.iter().take(PLIC_CONTEXTS_MAX).enumerate() {
        let [p0, p1, p2, p3, c0, c1, c2, c3] = *pair;
        let phandle = u32::from_be_bytes([p0, p1, p2, p3]);
        let cause = u32::from_be_bytes([c0, c1, c2, c3]);
        let Some(&(_, hart)) = intc_harts.iter().find(|(known, _)| *known == phandle) else {
            break;
        };
        if cause == IRQ_S_EXT
            && let Some(slot) = contexts.get_mut(hart)
            && slot.is_none()
        {
            *slot = Some(context);
        }
    }
    contexts
}

/// nodeの`interrupts`先頭cellをPLIC source番号として採る。PLICのsourceは
/// 1から[`PLIC_SOURCES_MAX`]未満である。範囲外の番号ではpriorityとenableの
/// register位置がPLICの配列の外を指すため、「割り込みなし」の0として扱う。
fn plic_source(irq_first: Option<u32>) -> u32 {
    irq_first
        .filter(|source| *source < PLIC_SOURCES_MAX)
        .unwrap_or(0)
}

fn walk_structure(structure: &[u8], strings: &[u8]) -> Result<MachineSpec, FdtError> {
    let mut cursor = 0usize;
    let mut depth = 0usize;
    // cells[depth]はその深さのnodeが子に与えるcells。nodeの`reg`自体は
    // 親のcellsで解読するため、BEGIN時点の親cellsを`reg_cells`へ写す。
    // cellsは祖先から継承せず、書かれていなければ既定値を使う。
    let mut cells = [DEFAULT_CELLS; MAX_DEPTH];
    let mut scans: [Option<NodeScan<'_>>; MAX_DEPTH] = Default::default();
    let mut ram: Option<(u64, u64)> = None;
    let mut uart: Option<u64> = None;
    let mut timebase: Option<u32> = None;
    let mut virtio_mmio = [0usize; VIRTIO_MMIO_MAX];
    let mut virtio_mmio_irq = [0u32; VIRTIO_MMIO_MAX];
    let mut virtio_mmio_count = 0usize;
    let mut plic: Option<u64> = None;
    let mut plic_contexts: Option<&[u8]> = None;
    let mut rtc: Option<u64> = None;
    let mut rtc_irq = 0u32;
    // `#interrupt-cells = <1>`を確かめたcpu-intcの`(phandle, hart id)`。
    // PLICの`interrupts-extended`はこのphandleでhartを指す。
    let mut intc_harts = [(0u32, 0usize); PLIC_HARTS_MAX];
    let mut intc_count = 0usize;

    loop {
        let token = read_be32(structure, cursor).map_err(|_| FdtError::BadStructure)?;
        cursor += 4;
        match token {
            FDT_BEGIN_NODE => {
                if depth >= MAX_DEPTH {
                    return Err(FdtError::BadStructure);
                }
                let name_end = structure[cursor..]
                    .iter()
                    .position(|byte| *byte == 0)
                    .ok_or(FdtError::BadStructure)?;
                if name_end > MAX_NAME {
                    return Err(FdtError::BadStructure);
                }
                let name = core::str::from_utf8(&structure[cursor..cursor + name_end])
                    .map_err(|_| FdtError::BadStructure)?;
                cursor = (cursor + name_end + 1 + 3) & !3;
                let parent_cells = if depth == 0 {
                    DEFAULT_CELLS
                } else {
                    cells[depth - 1]
                };
                scans[depth] = Some(NodeScan {
                    name_is_memory: name.starts_with("memory"),
                    name_is_cpus: name == "cpus",
                    reg_cells: parent_cells,
                    ..NodeScan::default()
                });
                cells[depth] = DEFAULT_CELLS;
                depth += 1;
            }
            FDT_END_NODE => {
                if depth == 0 {
                    return Err(FdtError::BadStructure);
                }
                depth -= 1;
                let scan = scans[depth].take().unwrap_or_default();
                if depth == 0 {
                    // root node自体のproperty評価は不要である。
                    continue;
                }
                if scan.name_is_memory && scan.device_is_memory && ram.is_none() {
                    ram = scan.reg_first;
                }
                if scan.name_is_cpus && scan.timebase.is_some() {
                    timebase = scan.timebase;
                }
                if scan.has_ns16550 && uart.is_none() {
                    uart = scan.reg_first.map(|(address, _)| address);
                }
                if scan.has_plic && plic.is_none() {
                    plic = scan.reg_first.map(|(address, _)| address);
                    plic_contexts = scan.interrupts_extended;
                }
                if scan.has_goldfish_rtc && rtc.is_none() {
                    rtc = scan.reg_first.map(|(address, _)| address);
                    rtc_irq = plic_source(scan.irq_first);
                }
                // cpu-intcは`/cpus/cpu@N`の子nodeであり、親の`reg`がhart idを
                // 持つ。FDTではpropertyが子nodeより前に並ぶため、親の`reg`は
                // この時点で読み終えている。
                if scan.is_cpu_intc
                    && scan.interrupt_cells == Some(1)
                    && let Some(phandle) = scan.phandle
                    && let Some(Some(cpu)) = scans.get(depth - 1)
                    && cpu.device_is_cpu
                    && let Some((hart, _)) = cpu.reg_first
                    && let Ok(hart) = usize::try_from(hart)
                    && hart < PLIC_HARTS_MAX
                    && intc_count < PLIC_HARTS_MAX
                {
                    intc_harts[intc_count] = (phandle, hart);
                    intc_count += 1;
                }
                if scan.is_virtio_mmio
                    && virtio_mmio_count < VIRTIO_MMIO_MAX
                    && let Some((base, _)) = scan.reg_first
                    && let Ok(base) = usize::try_from(base)
                {
                    // `interrupts`の先頭cellがdeviceのPLIC source番号。FDTの
                    // node列挙順はaddress順とは限らないため、indexからirqを
                    // 推測せず宣言値を採る。
                    virtio_mmio[virtio_mmio_count] = base;
                    virtio_mmio_irq[virtio_mmio_count] = plic_source(scan.irq_first);
                    virtio_mmio_count += 1;
                }
            }
            FDT_PROP => {
                if depth == 0 {
                    return Err(FdtError::BadStructure);
                }
                let len = read_be32(structure, cursor)? as usize;
                let name_offset = read_be32(structure, cursor + 4)? as usize;
                cursor += 8;
                let value = structure
                    .get(cursor..cursor + len)
                    .ok_or(FdtError::BadStructure)?;
                cursor = (cursor + len + 3) & !3;
                let name = prop_name(strings, name_offset)?;
                let scan = scans[depth - 1].as_mut().ok_or(FdtError::BadStructure)?;
                match name {
                    "#address-cells" => cells[depth - 1].0 = read_be32(value, 0)?,
                    "#size-cells" => cells[depth - 1].1 = read_be32(value, 0)?,
                    "reg" => {
                        scan.reg_first = Some(decode_reg(value, scan.reg_cells)?);
                    }
                    "device_type" => {
                        scan.device_is_memory = device_type_is(value, b"memory");
                        scan.device_is_cpu = device_type_is(value, b"cpu");
                    }
                    "compatible" => {
                        scan.has_ns16550 = compatible_has_ns16550(value);
                        scan.is_virtio_mmio = compatible_has_virtio_mmio(value);
                        scan.has_plic = compatible_has_plic(value);
                        scan.has_goldfish_rtc = compatible_has_goldfish_rtc(value);
                        scan.is_cpu_intc = compatible_has_cpu_intc(value);
                    }
                    "timebase-frequency" => scan.timebase = Some(read_be32(value, 0)?),
                    "interrupts" => scan.irq_first = Some(read_be32(value, 0)?),
                    "#interrupt-cells" => scan.interrupt_cells = Some(read_be32(value, 0)?),
                    "phandle" | "linux,phandle" => scan.phandle = Some(read_be32(value, 0)?),
                    "interrupts-extended" => scan.interrupts_extended = Some(value),
                    _ => {}
                }
            }
            FDT_NOP => {}
            FDT_END => {
                if depth != 0 {
                    return Err(FdtError::BadStructure);
                }
                break;
            }
            _ => return Err(FdtError::BadStructure),
        }
    }

    let (ram_start, ram_len) = ram.ok_or(FdtError::MissingMemory)?;
    let ram_end = ram_start
        .checked_add(ram_len)
        .ok_or(FdtError::BadStructure)?;
    Ok(MachineSpec {
        ram: usize::try_from(ram_start).map_err(|_| FdtError::BadStructure)?
            ..usize::try_from(ram_end).map_err(|_| FdtError::BadStructure)?,
        uart_base: usize::try_from(uart.ok_or(FdtError::MissingUart)?)
            .map_err(|_| FdtError::BadStructure)?,
        timebase_hz: u64::from(timebase.ok_or(FdtError::MissingTimebase)?),
        virtio_mmio,
        virtio_mmio_irq,
        virtio_mmio_count,
        // PLICは必須ではない。見つからないmachineでは0のまま返し、
        // kernel側が割り込み経路を立てずpollingだけで動く。
        plic_base: match plic {
            Some(address) => usize::try_from(address).map_err(|_| FdtError::BadStructure)?,
            None => 0,
        },
        // cpu-intcは`/soc`のPLICより後に現れることもあるため、全nodeを
        // 読み終えてからphandleを解決する。
        plic_s_contexts: match plic_contexts {
            Some(value) => plic_s_contexts(value, &intc_harts[..intc_count]),
            None => [None; PLIC_HARTS_MAX],
        },
        // RTCも必須ではない。無いmachineでは実時刻だけが使えない。
        rtc_base: match rtc {
            Some(address) => usize::try_from(address).map_err(|_| FdtError::BadStructure)?,
            None => 0,
        },
        rtc_irq,
    })
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::{
        FDT_RESERVED_LEN, FdtError, MachineSpec, PLIC_HARTS_MAX, PLIC_SOURCES_MAX, VIRTIO_MMIO_MAX,
    };
    use minios_abi::boot::BUNDLE_MAX_LEN;

    struct Prop {
        name: &'static str,
        value: Vec<u8>,
    }

    struct Node {
        name: &'static str,
        props: Vec<Prop>,
        children: Vec<Node>,
    }

    fn prop(name: &'static str, value: Vec<u8>) -> Prop {
        Prop { name, value }
    }

    fn be32(value: u32) -> Vec<u8> {
        value.to_be_bytes().to_vec()
    }

    fn reg(cells: (u32, u32), address: u64, size: u64) -> Vec<u8> {
        let mut value = Vec::new();
        let mut push = |cells: u32, number: u64| {
            if cells == 2 {
                value.extend_from_slice(&((number >> 32) as u32).to_be_bytes());
            }
            value.extend_from_slice(&(number as u32).to_be_bytes());
        };
        push(cells.0, address);
        push(cells.1, size);
        value
    }

    /// cpu nodeひとつ分の記述。`intc_cells`と`intc_compatible`は子の
    /// interrupt controllerが宣言する`#interrupt-cells`と`compatible`で、
    /// cpu node自身のphandleはinterrupt controllerのものと区別する。
    struct Cpu {
        hart: u32,
        cpu_phandle: u32,
        intc_phandle: u32,
        intc_cells: u32,
        intc_compatible: &'static [u8],
    }

    fn cpu(hart: u32, cpu_phandle: u32, intc_phandle: u32) -> Cpu {
        Cpu {
            hart,
            cpu_phandle,
            intc_phandle,
            intc_cells: 1,
            intc_compatible: b"riscv,cpu-intc\0",
        }
    }

    /// 組み立てるDTBの形。`qemu()`はQEMU `virt -smp 2 -m 128M`が渡すDTBと
    /// 同じ形で、phandleも実機の値を使う。
    struct Layout {
        timebase: bool,
        uart: bool,
        rtc: bool,
        cpus: Vec<Cpu>,
        /// PLICの`interrupts-extended`のcell列。`None`ならpropertyを置かない。
        plic_contexts: Option<Vec<u32>>,
        /// `/soc`を`/cpus`より前に置き、PLICがcpu-intcを前方参照する形にする。
        soc_first: bool,
        /// virtio-mmio nodeとRTC nodeが`interrupts`に書くsource番号。
        virtio_irq: u32,
        rtc_irq: u32,
    }

    impl Layout {
        fn qemu() -> Self {
            Self {
                timebase: true,
                uart: true,
                rtc: true,
                cpus: std::vec![cpu(0, 3, 4), cpu(1, 1, 2)],
                // hartごとにM-mode external (11) とS-mode external (9) の
                // contextがこの順で並ぶ。
                plic_contexts: Some(std::vec![4, 11, 4, 9, 2, 11, 2, 9]),
                soc_first: false,
                virtio_irq: 1,
                rtc_irq: 11,
            }
        }
    }

    /// QEMU `virt`が渡すDTBと同じ形を組み立てる。
    /// `timebase`と`uart`を外せるのは、欠落経路の再現のためである。
    fn qemu_virt_dtb() -> Vec<u8> {
        layout_dtb(&Layout::qemu())
    }

    fn qemu_virt_dtb_with(with_timebase: bool, with_uart: bool) -> Vec<u8> {
        layout_dtb(&Layout {
            timebase: with_timebase,
            uart: with_uart,
            ..Layout::qemu()
        })
    }

    /// 組み立てた名前をtestの間だけ`Node`と`Prop`へ渡すため、`'static`にする。
    fn leak(name: std::string::String) -> &'static str {
        std::boxed::Box::leak(name.into_boxed_str())
    }

    fn cpu_node(cpu: &Cpu) -> Node {
        Node {
            name: leak(std::format!("cpu@{}", cpu.hart)),
            props: std::vec![
                prop("phandle", be32(cpu.cpu_phandle)),
                prop("device_type", b"cpu\0".to_vec()),
                prop("reg", be32(cpu.hart)),
            ],
            children: std::vec![Node {
                name: "interrupt-controller",
                props: std::vec![
                    prop("#interrupt-cells", be32(cpu.intc_cells)),
                    prop("interrupt-controller", std::vec![]),
                    prop("compatible", cpu.intc_compatible.to_vec()),
                    prop("phandle", be32(cpu.intc_phandle)),
                ],
                children: std::vec![],
            }],
        }
    }

    fn layout_dtb(layout: &Layout) -> Vec<u8> {
        build_dtb(&layout_tree(layout))
    }

    /// QEMU `virt`の形の木を`edit`で書き換えてからDTBにする。
    fn qemu_dtb_edited(edit: impl FnOnce(&mut Node)) -> Vec<u8> {
        let mut root = layout_tree(&Layout::qemu());
        edit(&mut root);
        build_dtb(&root)
    }

    fn child<'a>(node: &'a mut Node, name: &str) -> &'a mut Node {
        node.children
            .iter_mut()
            .find(|child| child.name == name)
            .unwrap()
    }

    fn layout_tree(layout: &Layout) -> Node {
        let mut cpus_props = std::vec![
            prop("#address-cells", be32(1)),
            prop("#size-cells", be32(0)),
        ];
        if layout.timebase {
            cpus_props.push(prop("timebase-frequency", be32(10_000_000)));
        }
        let mut soc_children = std::vec![];
        soc_children.push(Node {
            name: "virtio_mmio@10001000",
            props: std::vec![
                prop("reg", reg((2, 2), 0x1000_1000, 0x1000)),
                prop("compatible", b"virtio,mmio\0".to_vec()),
                prop("interrupts", be32(layout.virtio_irq)),
            ],
            children: std::vec![],
        });
        if layout.uart {
            soc_children.push(Node {
                name: "serial@10000000",
                props: std::vec![
                    prop("reg", reg((2, 2), 0x1000_0000, 0x100)),
                    prop("compatible", b"ns16550a\0".to_vec()),
                ],
                children: std::vec![],
            });
        }
        if layout.rtc {
            soc_children.push(Node {
                name: "rtc@101000",
                props: std::vec![
                    prop("interrupts", be32(layout.rtc_irq)),
                    prop("interrupt-parent", be32(5)),
                    prop("reg", reg((2, 2), 0x0010_1000, 0x1000)),
                    prop("compatible", b"google,goldfish-rtc\0".to_vec()),
                ],
                children: std::vec![],
            });
        }
        let mut plic_props = std::vec![
            prop("phandle", be32(5)),
            prop("reg", reg((2, 2), 0x0c00_0000, 0x0600_0000)),
        ];
        if let Some(cells) = &layout.plic_contexts {
            let value = cells.iter().flat_map(|cell| cell.to_be_bytes()).collect();
            plic_props.push(prop("interrupts-extended", value));
        }
        plic_props.push(prop("interrupt-controller", std::vec![]));
        plic_props.push(prop(
            "compatible",
            b"sifive,plic-1.0.0\0riscv,plic0\0".to_vec(),
        ));
        plic_props.push(prop("#interrupt-cells", be32(1)));
        soc_children.push(Node {
            name: "plic@c000000",
            props: plic_props,
            children: std::vec![],
        });
        let memory = Node {
            name: "memory@80000000",
            props: std::vec![
                prop("device_type", b"memory\0".to_vec()),
                prop("reg", reg((2, 2), 0x8000_0000, 0x0800_0000)),
            ],
            children: std::vec![],
        };
        let cpus = Node {
            name: "cpus",
            props: cpus_props,
            children: layout.cpus.iter().map(cpu_node).collect(),
        };
        let soc = Node {
            name: "soc",
            props: std::vec![
                prop("#address-cells", be32(2)),
                prop("#size-cells", be32(2)),
                prop("compatible", b"simple-bus\0".to_vec()),
            ],
            children: soc_children,
        };
        let children = if layout.soc_first {
            std::vec![memory, soc, cpus]
        } else {
            std::vec![memory, cpus, soc]
        };
        Node {
            name: "",
            props: std::vec![
                prop("#address-cells", be32(2)),
                prop("#size-cells", be32(2)),
                prop("compatible", b"riscv-virtio\0".to_vec()),
            ],
            children,
        }
    }

    const FDT_BEGIN_NODE: u32 = 1;
    const FDT_END_NODE: u32 = 2;
    const FDT_PROP: u32 = 3;
    const FDT_END: u32 = 9;

    fn build_dtb(root: &Node) -> Vec<u8> {
        let mut strings: Vec<u8> = Vec::new();
        let mut offsets: Vec<(&'static str, u32)> = Vec::new();
        let mut structure: Vec<u8> = Vec::new();

        fn string_offset(
            name: &'static str,
            strings: &mut Vec<u8>,
            offsets: &mut Vec<(&'static str, u32)>,
        ) -> u32 {
            if let Some((_, offset)) = offsets.iter().find(|(seen, _)| *seen == name) {
                return *offset;
            }
            let offset = strings.len() as u32;
            strings.extend_from_slice(name.as_bytes());
            strings.push(0);
            offsets.push((name, offset));
            offset
        }

        fn emit(
            node: &Node,
            structure: &mut Vec<u8>,
            strings: &mut Vec<u8>,
            offsets: &mut Vec<(&'static str, u32)>,
        ) {
            structure.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
            structure.extend_from_slice(node.name.as_bytes());
            structure.push(0);
            while !structure.len().is_multiple_of(4) {
                structure.push(0);
            }
            for entry in &node.props {
                structure.extend_from_slice(&FDT_PROP.to_be_bytes());
                structure.extend_from_slice(&(entry.value.len() as u32).to_be_bytes());
                let offset = string_offset(entry.name, strings, offsets);
                structure.extend_from_slice(&offset.to_be_bytes());
                structure.extend_from_slice(&entry.value);
                while !structure.len().is_multiple_of(4) {
                    structure.push(0);
                }
            }
            for child in &node.children {
                emit(child, structure, strings, offsets);
            }
            structure.extend_from_slice(&FDT_END_NODE.to_be_bytes());
        }

        emit(root, &mut structure, &mut strings, &mut offsets);
        structure.extend_from_slice(&FDT_END.to_be_bytes());

        let header_len = 40;
        let reserve_len = 16;
        let off_struct = header_len + reserve_len;
        let off_strings = off_struct + structure.len();
        let total = off_strings + strings.len();

        let mut dtb = Vec::with_capacity(total);
        let mut push = |value: u32| dtb.extend_from_slice(&value.to_be_bytes());
        push(0xd00d_feed);
        push(total as u32);
        push(off_struct as u32);
        push(off_strings as u32);
        push(header_len as u32);
        push(17);
        push(16);
        push(0);
        push(strings.len() as u32);
        push(structure.len() as u32);
        dtb.extend_from_slice(&[0; 16]);
        dtb.extend_from_slice(&structure);
        dtb.extend_from_slice(&strings);
        dtb
    }

    #[test]
    fn parses_the_qemu_virt_machine_spec() {
        let spec = MachineSpec::from_dtb(&qemu_virt_dtb()).unwrap();

        assert_eq!(spec.ram, 0x8000_0000..0x8800_0000);
        assert_eq!(spec.uart_base, 0x1000_0000);
        assert_eq!(spec.timebase_hz, 10_000_000);
        assert_eq!(spec.virtio_mmio[..spec.virtio_mmio_count], [0x1000_1000]);
        assert_eq!(spec.virtio_mmio_irq[..spec.virtio_mmio_count], [1]);
        assert_eq!(spec.plic_base, 0x0c00_0000);
        assert_eq!(spec.rtc_base, 0x0010_1000);
        assert_eq!(spec.rtc_irq, 11);
    }

    // Catches hardcoding context 1 (hart 0's S-mode) or mistaking a cpu
    // node's own phandle for its cpu-intc's: under `-smp 2` OpenSBI can boot
    // the kernel on hart 1, whose S-mode context on QEMU `virt` is 3.
    #[test]
    fn plic_s_contexts_come_from_interrupts_extended() {
        let spec = MachineSpec::from_dtb(&qemu_virt_dtb()).unwrap();
        assert_eq!(spec.plic_s_context(0), Some(1));
        assert_eq!(spec.plic_s_context(1), Some(3));
        assert_eq!(spec.plic_s_context(2), None);
        assert_eq!(spec.plic_s_context(PLIC_HARTS_MAX), None);
    }

    // Catches deriving the context from the hart id, or resolving phandles
    // before `/cpus` has been read: this PLIC precedes `/cpus` and lists
    // hart 1 first, so hart 1 owns context 1 and hart 0 owns context 3.
    #[test]
    fn plic_s_contexts_follow_the_listed_order_even_before_cpus() {
        let spec = MachineSpec::from_dtb(&layout_dtb(&Layout {
            plic_contexts: Some(std::vec![2, 11, 2, 9, 4, 11, 4, 9]),
            soc_first: true,
            ..Layout::qemu()
        }))
        .unwrap();
        assert_eq!(spec.plic_s_context(0), Some(3));
        assert_eq!(spec.plic_s_context(1), Some(1));
    }

    // Catches trusting a specifier whose cell count was never checked: a
    // pair naming an unknown parent, or a cpu-intc without
    // `#interrupt-cells = <1>`, stops decoding, so a later hart stays unset
    // instead of taking a misaligned context. An unconnected context
    // (`0xffffffff`) still occupies its slot in the count.
    #[test]
    fn plic_s_contexts_stop_at_an_unverified_parent() {
        let unknown = MachineSpec::from_dtb(&layout_dtb(&Layout {
            plic_contexts: Some(std::vec![4, 0xffff_ffff, 4, 9, 7, 9, 2, 9]),
            ..Layout::qemu()
        }))
        .unwrap();
        assert_eq!(unknown.plic_s_context(0), Some(1));
        assert_eq!(unknown.plic_s_context(1), None);

        let two_cells = MachineSpec::from_dtb(&layout_dtb(&Layout {
            cpus: std::vec![
                Cpu {
                    intc_cells: 2,
                    ..cpu(0, 3, 4)
                },
                cpu(1, 1, 2),
            ],
            ..Layout::qemu()
        }))
        .unwrap();
        assert_eq!(two_cells.plic_s_context(0), None);
        assert_eq!(two_cells.plic_s_context(1), None);
    }

    // Catches decoding a truncated trailing pair, and handing out a context
    // when the PLIC itself is unusable: a value that is not whole pairs
    // decides no hart, and a spec without a PLIC base has no context at all.
    #[test]
    fn plic_s_contexts_need_whole_pairs_and_a_plic() {
        let partial = MachineSpec::from_dtb(&layout_dtb(&Layout {
            plic_contexts: Some(std::vec![4, 11, 4, 9, 2]),
            ..Layout::qemu()
        }))
        .unwrap();
        assert_eq!(partial.plic_s_contexts, [None; PLIC_HARTS_MAX]);

        let undescribed = MachineSpec::from_dtb(&layout_dtb(&Layout {
            plic_contexts: None,
            ..Layout::qemu()
        }))
        .unwrap();
        assert_eq!(undescribed.plic_s_context(0), None);

        let without_plic = MachineSpec {
            plic_base: 0,
            ..MachineSpec::from_dtb(&qemu_virt_dtb()).unwrap()
        };
        assert_eq!(without_plic.plic_s_contexts[0], Some(1));
        assert_eq!(without_plic.plic_s_context(0), None);
    }

    // Catches indexing the context table with a hart id MiniOS never runs
    // on: cpu@8's cpu-intc is not recorded, so its pairs end the decoding
    // after the harts the table holds instead of panicking.
    #[test]
    fn plic_s_contexts_ignore_harts_beyond_the_table() {
        let spec = MachineSpec::from_dtb(&layout_dtb(&Layout {
            cpus: std::vec![cpu(0, 3, 4), cpu(8, 6, 7)],
            plic_contexts: Some(std::vec![4, 11, 4, 9, 7, 11, 7, 9]),
            ..Layout::qemu()
        }))
        .unwrap();
        assert_eq!(spec.plic_s_context(0), Some(1));
        assert_eq!(spec.plic_s_context(8), None);
    }

    // Catches a missing RTC node failing the boot: the RTC is optional, so
    // a machine without one must still parse with `rtc_base` left at 0.
    #[test]
    fn a_machine_without_an_rtc_reports_base_zero() {
        let spec = MachineSpec::from_dtb(&layout_dtb(&Layout {
            rtc: false,
            ..Layout::qemu()
        }))
        .unwrap();
        assert_eq!(spec.rtc_base, 0);
        assert_eq!(spec.rtc_irq, 0);
        assert_eq!(spec.uart_base, 0x1000_0000);
    }

    // Catches handing the PLIC driver a source it would place outside its
    // registers: a source at or above 1024 has no priority or enable bit
    // (`cargo xtask fuzz --target fdt` found 9175046), so the device stays
    // in the spec but without an interrupt, as if `interrupts` were absent.
    #[test]
    fn interrupts_outside_the_plic_source_range_mean_no_interrupt() {
        for source in [PLIC_SOURCES_MAX, 9_175_046, u32::MAX] {
            let spec = MachineSpec::from_dtb(&layout_dtb(&Layout {
                virtio_irq: source,
                rtc_irq: source,
                ..Layout::qemu()
            }))
            .unwrap();
            assert_eq!(spec.virtio_mmio[..spec.virtio_mmio_count], [0x1000_1000]);
            assert_eq!(spec.virtio_mmio_irq[..spec.virtio_mmio_count], [0]);
            assert_eq!((spec.rtc_base, spec.rtc_irq), (0x0010_1000, 0));
        }

        let highest = MachineSpec::from_dtb(&layout_dtb(&Layout {
            virtio_irq: PLIC_SOURCES_MAX - 1,
            rtc_irq: PLIC_SOURCES_MAX - 1,
            ..Layout::qemu()
        }))
        .unwrap();
        assert_eq!(highest.virtio_mmio_irq[0], PLIC_SOURCES_MAX - 1);
        assert_eq!(highest.rtc_irq, PLIC_SOURCES_MAX - 1);
    }

    #[test]
    fn derived_layout_keeps_the_fdt_reserve_clear_of_the_payload() {
        let spec = MachineSpec::from_dtb(&qemu_virt_dtb()).unwrap();

        assert_eq!(spec.managed_end(), 0x8780_0000);
        assert_eq!(spec.payload_window(), 0x8780_0000..0x87e0_0000);
        assert_eq!(spec.fdt_region(), 0x87e0_0000..0x8800_0000);
        assert_eq!(spec.payload_window().len(), BUNDLE_MAX_LEN as usize);
        assert_eq!(spec.fdt_region().len(), FDT_RESERVED_LEN);
    }

    #[test]
    fn rejects_a_bad_magic() {
        let mut dtb = qemu_virt_dtb();
        dtb[0] = 0xff;
        assert_eq!(MachineSpec::from_dtb(&dtb), Err(FdtError::BadMagic));
    }

    #[test]
    fn rejects_a_truncated_blob() {
        let dtb = qemu_virt_dtb();
        let cut = &dtb[..dtb.len() - 200];
        assert_eq!(MachineSpec::from_dtb(cut), Err(FdtError::Truncated));
    }

    #[test]
    fn rejects_a_dtb_without_the_required_nodes() {
        assert_eq!(
            MachineSpec::from_dtb(&qemu_virt_dtb_with(false, true)),
            Err(FdtError::MissingTimebase)
        );
        assert_eq!(
            MachineSpec::from_dtb(&qemu_virt_dtb_with(true, false)),
            Err(FdtError::MissingUart)
        );
    }

    #[test]
    fn rejects_a_dtb_without_memory() {
        let dtb = build_dtb(&Node {
            name: "",
            props: std::vec![
                prop("#address-cells", be32(2)),
                prop("#size-cells", be32(2)),
            ],
            children: std::vec![Node {
                name: "cpus",
                props: std::vec![prop("timebase-frequency", be32(10_000_000))],
                children: std::vec![],
            }],
        });
        assert_eq!(MachineSpec::from_dtb(&dtb), Err(FdtError::MissingMemory));
    }

    #[test]
    fn rejects_a_ram_too_small_for_the_mini_os_layout() {
        let mut dtb = qemu_virt_dtb();
        // memory regのsize (0x0800_0000) を1 MiBへ書き換える。
        let needle = 0x0800_0000_u32.to_be_bytes();
        let index = dtb.windows(4).position(|window| window == needle).unwrap();
        dtb[index..index + 4].copy_from_slice(&0x0010_0000_u32.to_be_bytes());
        assert_eq!(
            MachineSpec::from_dtb(&dtb),
            Err(FdtError::UnsupportedMachine)
        );
    }

    #[test]
    fn rejects_an_unterminated_structure_block() {
        let mut dtb = qemu_virt_dtb();
        // FDT_END tokenをNOPへ置き換え、構造が終わらないblobにする。
        let end_offset = u32::from_be_bytes(dtb[8..12].try_into().unwrap()) as usize
            + u32::from_be_bytes(dtb[36..40].try_into().unwrap()) as usize
            - 4;
        dtb[end_offset..end_offset + 4].copy_from_slice(&4_u32.to_be_bytes());
        assert_eq!(MachineSpec::from_dtb(&dtb), Err(FdtError::BadStructure));
    }

    #[test]
    fn rejects_an_old_format_version() {
        let mut dtb = qemu_virt_dtb();
        dtb[20..24].copy_from_slice(&3_u32.to_be_bytes());
        assert_eq!(
            MachineSpec::from_dtb(&dtb),
            Err(FdtError::UnsupportedVersion)
        );
    }

    // Catches reading `size_dt_struct` from a version 16 header, which ends
    // before that field, and parsing a blob whose `last_comp_version` says a
    // version 17 reader cannot read it.
    #[test]
    fn accepts_only_versions_a_version_17_reader_understands() {
        for (version, last_compatible, expected) in [
            (16, 16, Err(FdtError::UnsupportedVersion)),
            (17, 17, Ok(())),
            (18, 16, Ok(())),
            (18, 18, Err(FdtError::UnsupportedVersion)),
        ] {
            let mut dtb = qemu_virt_dtb();
            dtb[20..24].copy_from_slice(&u32::to_be_bytes(version));
            dtb[24..28].copy_from_slice(&u32::to_be_bytes(last_compatible));
            assert_eq!(
                MachineSpec::from_dtb(&dtb).map(|_| ()),
                expected,
                "version {version}, last_comp_version {last_compatible}"
            );
        }
    }

    // Catches reading header fields past a blob or a `totalsize` shorter than
    // the 40-byte header: both are truncation whatever the bytes they do hold
    // say, while a header of exactly 40 bytes with empty blocks reaches the
    // structure check.
    #[test]
    fn a_blob_or_totalsize_shorter_than_the_header_is_truncated() {
        assert_eq!(MachineSpec::from_dtb(&[0; 39]), Err(FdtError::Truncated));

        let mut short_total = qemu_virt_dtb();
        short_total[4..8].copy_from_slice(&39_u32.to_be_bytes());
        // versionも壊れていても、先に長さの不足を報告する。
        short_total[20..24].copy_from_slice(&1_u32.to_be_bytes());
        assert_eq!(
            MachineSpec::from_dtb(&short_total),
            Err(FdtError::Truncated)
        );

        let header_only: Vec<u8> = [0xd00d_feed_u32, 40, 40, 40, 40, 17, 16, 0, 0, 0]
            .iter()
            .flat_map(|word| word.to_be_bytes())
            .collect();
        assert_eq!(
            MachineSpec::from_dtb(&header_only),
            Err(FdtError::BadStructure)
        );
    }

    // Catches accepting RAM when only one of its ends is page aligned: the
    // frame allocator and the payload window both count whole pages.
    #[test]
    fn rejects_ram_that_starts_or_ends_inside_a_page() {
        for (start, len) in [(0x8000_0800, 0x07ff_f800), (0x8000_0000, 0x0800_0800)] {
            let dtb = qemu_dtb_edited(|root| {
                child(root, "memory@80000000").props[1] = prop("reg", reg((2, 2), start, len));
            });
            assert_eq!(
                MachineSpec::from_dtb(&dtb),
                Err(FdtError::UnsupportedMachine),
                "ram {start:#x} + {len:#x}"
            );
        }
    }

    // Catches an off-by-one in the 64-byte name limit: a node or property
    // name of exactly 64 bytes parses, and one byte more rejects the blob.
    #[test]
    fn node_and_property_names_may_be_64_bytes() {
        for (len, expected) in [(64, Ok(())), (65, Err(FdtError::BadStructure))] {
            let with_node = qemu_dtb_edited(|root| {
                root.children.push(Node {
                    name: leak("n".repeat(len)),
                    props: std::vec![],
                    children: std::vec![],
                });
            });
            let with_prop = qemu_dtb_edited(|root| {
                root.props.push(prop(leak("p".repeat(len)), std::vec![]));
            });
            for dtb in [with_node, with_prop] {
                assert_eq!(
                    MachineSpec::from_dtb(&dtb).map(|_| ()),
                    expected,
                    "{len}-byte name"
                );
            }
        }
    }

    // Catches reading a one-cell size from the address's offset, dropping a
    // two-cell value's high word, and assuming two size cells where the
    // parent leaves `#size-cells` out: devicetree's defaults are two address
    // cells and one size cell, as libfdt's `fdt_size_cells` also returns.
    #[test]
    fn reg_follows_the_parent_cells_or_their_defaults() {
        for (cells, value, ram) in [
            (
                Some((1, 1)),
                reg((1, 1), 0x8000_0000, 0x0800_0000),
                0x8000_0000..0x8800_0000,
            ),
            (
                Some((2, 2)),
                reg((2, 2), 0x8000_0000, 0x1_0000_0000),
                0x8000_0000..0x1_8000_0000,
            ),
            (
                None,
                reg((2, 1), 0x8000_0000, 0x0800_0000),
                0x8000_0000..0x8800_0000,
            ),
        ] {
            let dtb = qemu_dtb_edited(|root| {
                root.props.retain(|entry| !entry.name.ends_with("-cells"));
                if let Some((address, size)) = cells {
                    root.props.push(prop("#address-cells", be32(address)));
                    root.props.push(prop("#size-cells", be32(size)));
                }
                child(root, "memory@80000000").props[1] = prop("reg", value);
            });
            assert_eq!(MachineSpec::from_dtb(&dtb).unwrap().ram, ram, "{cells:?}");
        }
    }

    // Catches taking a node on its name or position alone: RAM needs
    // `device_type = "memory"`, only `riscv,cpu-intc` names a hart's local
    // interrupt controller, and the timer frequency comes from `/cpus`.
    #[test]
    fn nodes_count_only_with_the_type_and_place_they_are_read_for() {
        let not_memory = qemu_dtb_edited(|root| {
            child(root, "memory@80000000").props[0] = prop("device_type", b"reserved\0".to_vec());
        });
        assert_eq!(
            MachineSpec::from_dtb(&not_memory),
            Err(FdtError::MissingMemory)
        );

        let other_intc = MachineSpec::from_dtb(&layout_dtb(&Layout {
            cpus: std::vec![
                cpu(0, 3, 4),
                Cpu {
                    intc_compatible: b"vendor,other-intc\0",
                    ..cpu(1, 1, 2)
                },
            ],
            ..Layout::qemu()
        }))
        .unwrap();
        assert_eq!(other_intc.plic_s_context(0), Some(1));
        assert_eq!(other_intc.plic_s_context(1), None);

        // `/soc`は`/cpus`より後に閉じるが、そのpropertyでtimebaseは変わらない。
        let stray_timebase = qemu_dtb_edited(|root| {
            child(root, "soc")
                .props
                .push(prop("timebase-frequency", be32(1)));
        });
        assert_eq!(
            MachineSpec::from_dtb(&stray_timebase).unwrap().timebase_hz,
            10_000_000
        );
    }

    // Catches a later memory node replacing the first, and a machine without
    // a PLIC borrowing another node's address as its PLIC base: RAM is the
    // first `memory` node, and without a PLIC the kernel only polls.
    #[test]
    fn the_first_memory_node_is_the_ram_and_the_plic_is_optional() {
        let two_banks = qemu_dtb_edited(|root| {
            root.children.push(Node {
                name: "memory@100000000",
                props: std::vec![
                    prop("device_type", b"memory\0".to_vec()),
                    prop("reg", reg((2, 2), 0x1_0000_0000, 0x1000_0000)),
                ],
                children: std::vec![],
            });
        });
        assert_eq!(
            MachineSpec::from_dtb(&two_banks).unwrap().ram,
            0x8000_0000..0x8800_0000
        );

        let without_plic = qemu_dtb_edited(|root| {
            child(root, "soc")
                .children
                .retain(|node| !node.name.starts_with("plic"));
        });
        let spec = MachineSpec::from_dtb(&without_plic).unwrap();
        assert_eq!(spec.plic_base, 0);
        assert_eq!(spec.plic_s_contexts, [None; PLIC_HARTS_MAX]);
    }

    // Catches rejecting FDT_NOP: libfdt's `fdt_nop_property` removes a
    // property by overwriting it with NOP tokens in place, so a blob whose
    // root `compatible` became NOPs describes the same machine.
    #[test]
    fn nop_tokens_are_skipped() {
        let original = qemu_virt_dtb();
        let mut dtb = original.clone();
        let value = dtb
            .windows(13)
            .position(|window| window == b"riscv-virtio\0")
            .unwrap();
        // FDT_PROP、長さ、名前offsetの12 byteと、4 byteへ揃えた値の16 byte。
        for word in (value - 12..value + 16).step_by(4) {
            dtb[word..word + 4].copy_from_slice(&4_u32.to_be_bytes());
        }
        assert_eq!(
            MachineSpec::from_dtb(&dtb),
            MachineSpec::from_dtb(&original)
        );
    }

    // Catches spending one of the eight cpu-intc slots on a hart MiniOS cannot
    // run, and writing past the slots: cpu@8 comes first and a second cpu@0
    // comes last, yet harts 0-7 all get their S-mode contexts.
    #[test]
    fn cpu_intc_slots_go_to_the_harts_the_table_holds() {
        let mut cpus = std::vec![cpu(8, 100, 101)];
        cpus.extend((0..8).map(|hart| cpu(hart, 20 + hart, 40 + hart)));
        cpus.push(cpu(0, 102, 103));
        let mut contexts = std::vec![];
        for hart in 0..8 {
            contexts.extend([40 + hart, 11, 40 + hart, 9]);
        }
        let spec = MachineSpec::from_dtb(&layout_dtb(&Layout {
            cpus,
            plic_contexts: Some(contexts),
            ..Layout::qemu()
        }))
        .unwrap();
        for hart in 0..PLIC_HARTS_MAX {
            assert_eq!(spec.plic_s_context(hart), Some(2 * hart + 1), "hart {hart}");
        }
    }

    // Catches writing past the eight virtio-mmio slots: a ninth node is left
    // out instead of overflowing the table.
    #[test]
    fn virtio_mmio_nodes_beyond_eight_are_left_out() {
        let dtb = qemu_dtb_edited(|root| {
            let soc = child(root, "soc");
            for slot in 1..=VIRTIO_MMIO_MAX as u64 {
                let base = 0x1000_1000 + slot * 0x1000;
                soc.children.push(Node {
                    name: leak(std::format!("virtio_mmio@{base:x}")),
                    props: std::vec![
                        prop("reg", reg((2, 2), base, 0x1000)),
                        prop("compatible", b"virtio,mmio\0".to_vec()),
                        prop("interrupts", be32(slot as u32 + 1)),
                    ],
                    children: std::vec![],
                });
            }
        });
        let spec = MachineSpec::from_dtb(&dtb).unwrap();
        assert_eq!(spec.virtio_mmio_count, VIRTIO_MMIO_MAX);
        assert_eq!(
            spec.virtio_mmio,
            core::array::from_fn(|slot| 0x1000_1000 + slot * 0x1000)
        );
        assert_eq!(
            spec.virtio_mmio_irq,
            core::array::from_fn(|slot| slot as u32 + 1)
        );
    }
}
