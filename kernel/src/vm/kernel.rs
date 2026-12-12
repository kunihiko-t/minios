use core::ops::Range;

use crate::fdt::VIRTIO_MMIO_MAX;
use crate::memory::{KernelSections, frame::PAGE_SIZE};

use super::{PageFlags, PhysAddr, VirtPage};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelMapError {
    Unaligned,
    InvalidManagedRange,
    /// payload rangeが予約窓の外、非整列、またはmanaged範囲と隣接していない。
    InvalidPayloadRange,
    /// device MMIO pageが非整列、既存mappingと重複、または数がslotを超えた。
    InvalidDeviceRange,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MappingRange {
    addresses: Range<usize>,
    flags: PageFlags,
}

impl MappingRange {
    fn empty() -> Self {
        Self {
            addresses: 0..0,
            flags: PageFlags::supervisor_rw(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelMapPlan {
    /// 0..7は既定mapping、7以降はdevice MMIOの1page mapping
    /// (`with_device_pages`が順に埋める。空rangeはmappingを生まない)。
    /// 末尾1枠は`with_plic_page`が使うPLIC専用slotである。
    ranges: [MappingRange; 8 + VIRTIO_MMIO_MAX],
}

impl KernelMapPlan {
    /// `uart_page_start`はmachine記述 (FDT) から得たUARTのMMIO page。
    /// `managed_end`はpayload窓の直下 (FDT予約領域と窓を除いた管理RAMの上端) である。
    pub fn new(
        sections: &KernelSections,
        managed_start: usize,
        managed_end: usize,
        uart_page_start: usize,
    ) -> Result<Self, KernelMapError> {
        if !managed_start.is_multiple_of(PAGE_SIZE)
            || !managed_end.is_multiple_of(PAGE_SIZE)
            || !uart_page_start.is_multiple_of(PAGE_SIZE)
        {
            return Err(KernelMapError::Unaligned);
        }
        if managed_start != sections.kernel_end() || managed_start > managed_end {
            return Err(KernelMapError::InvalidManagedRange);
        }

        Ok(Self {
            ranges: [
                MappingRange {
                    addresses: sections.text(),
                    flags: PageFlags::supervisor_rx(),
                },
                MappingRange {
                    addresses: sections.rodata(),
                    flags: PageFlags::supervisor_r(),
                },
                MappingRange {
                    addresses: sections.writable(),
                    flags: PageFlags::supervisor_rw(),
                },
                MappingRange {
                    addresses: sections.boot_stack(),
                    flags: PageFlags::supervisor_rw(),
                },
                MappingRange {
                    addresses: managed_start..managed_end,
                    flags: PageFlags::supervisor_rw(),
                },
                MappingRange {
                    addresses: uart_page_start..uart_page_start + PAGE_SIZE,
                    flags: PageFlags::supervisor_rw(),
                },
                // boot payloadの予約窓は既定では1pageもmapしない。
                // with_payload_pagesが検証済みの使用pageだけをS-mode read-onlyで加える。
                MappingRange {
                    addresses: managed_end..managed_end,
                    flags: PageFlags::supervisor_r(),
                },
                // device MMIO slots (VIRTIO_MMIO_MAX個) — 空rangeで初期化。
                // 以降はMappingRange::empty()が8連続で並ぶ。
                MappingRange::empty(),
                MappingRange::empty(),
                MappingRange::empty(),
                MappingRange::empty(),
                MappingRange::empty(),
                MappingRange::empty(),
                MappingRange::empty(),
                MappingRange::empty(),
                // PLICのMMIO page用slot。`with_plic_page`だけが使う。
                MappingRange::empty(),
            ],
        })
    }

    /// boot payloadの使用page (4 KiB単位で切り上げ) だけをS-mode read-onlyで
    /// 追加する。窓全体を常時mapしない。
    ///
    /// `window`はmachine記述が導く予約窓であり、managed RAMの上端と隣接して
    /// いなければならない。payloadは窓の先端から始まり、窓の中に収まる。
    pub fn with_payload_pages(
        mut self,
        window: Range<usize>,
        len: usize,
    ) -> Result<Self, KernelMapError> {
        if !window.start.is_multiple_of(PAGE_SIZE)
            || !window.end.is_multiple_of(PAGE_SIZE)
            || window.start >= window.end
            || window.start != self.ranges[4].addresses.end
        {
            return Err(KernelMapError::InvalidPayloadRange);
        }
        if len == 0 {
            return Ok(self);
        }
        if len > window.len() {
            return Err(KernelMapError::InvalidPayloadRange);
        }
        let page_count = len
            .checked_add(PAGE_SIZE - 1)
            .ok_or(KernelMapError::InvalidPayloadRange)?
            / PAGE_SIZE;
        let rounded_len = page_count
            .checked_mul(PAGE_SIZE)
            .ok_or(KernelMapError::InvalidPayloadRange)?;
        let end = window
            .start
            .checked_add(rounded_len)
            .ok_or(KernelMapError::InvalidPayloadRange)?;
        if end > window.end {
            return Err(KernelMapError::InvalidPayloadRange);
        }
        self.ranges[6] = MappingRange {
            addresses: window.start..end,
            flags: PageFlags::supervisor_r(),
        };
        Ok(self)
    }

    /// device MMIO page (4 KiB整列のベース) を1 pageずつS-mode R+Wで追加する。
    /// `MachineSpec::virtio_mmio`のようにFDTが報告したMMIO領域を渡す。
    /// 既存mapping (kernel・managed・UART・payload) との重複は拒否する。
    pub fn with_device_pages(mut self, bases: &[usize]) -> Result<Self, KernelMapError> {
        if bases.len() > VIRTIO_MMIO_MAX {
            return Err(KernelMapError::InvalidDeviceRange);
        }
        for (slot, base) in bases.iter().enumerate() {
            let base = *base;
            if base == 0 || !base.is_multiple_of(PAGE_SIZE) {
                return Err(KernelMapError::InvalidDeviceRange);
            }
            let range = base..base + PAGE_SIZE;
            let overlaps = self.ranges.iter().any(|existing| {
                existing.addresses.start < range.end && range.start < existing.addresses.end
            });
            if overlaps {
                return Err(KernelMapError::InvalidDeviceRange);
            }
            self.ranges[7 + slot] = MappingRange {
                addresses: range,
                flags: PageFlags::supervisor_rw(),
            };
        }
        Ok(self)
    }

    /// PLICのMMIO窓 (4 KiB整列のベース) をS-mode R+Wで追加する。
    /// `MachineSpec::plic_base`と、boot hartのS-mode context番号
    /// (`MachineSpec::plic_s_context`) を渡し、device slotsとは別の末尾slotへ置く。
    /// PLICのregisterは散在しており、優先度 (先頭4 KiB) とenable bitmap
    /// (0x2000から、contextごとに0x80 byte)、`context`のthreshold/claim block
    /// (0x20_0000 + context×0x1000) までを連続した窓としてmapする。QEMU `virt`の
    /// hart 1でbootするとcontextは3になり、窓はhart 0のときより2 block長い。
    /// 既存mappingとの重複と、窓がaddress空間を越える`context`は拒否する。
    pub fn with_plic_page(mut self, base: usize, context: usize) -> Result<Self, KernelMapError> {
        /// threshold/claim blockが始まるoffsetと、contextごとのblock長。
        const CONTEXT_BLOCKS: usize = 0x20_0000;
        const CONTEXT_BLOCK_LEN: usize = 0x1000;
        if base == 0 || !base.is_multiple_of(PAGE_SIZE) {
            return Err(KernelMapError::InvalidDeviceRange);
        }
        let end = context
            .checked_add(1)
            .and_then(|blocks| blocks.checked_mul(CONTEXT_BLOCK_LEN))
            .and_then(|len| len.checked_add(CONTEXT_BLOCKS))
            .and_then(|len| base.checked_add(len))
            .ok_or(KernelMapError::InvalidDeviceRange)?;
        let range = base..end;
        let overlaps = self.ranges.iter().any(|existing| {
            existing.addresses.start < range.end && range.start < existing.addresses.end
        });
        if overlaps {
            return Err(KernelMapError::InvalidDeviceRange);
        }
        self.ranges[7 + VIRTIO_MMIO_MAX] = MappingRange {
            addresses: range,
            flags: PageFlags::supervisor_rw(),
        };
        Ok(self)
    }

    pub fn flags_at(&self, address: usize) -> Option<PageFlags> {
        self.ranges
            .iter()
            .find(|range| range.addresses.contains(&address))
            .map(|range| range.flags)
    }

    /// `mappings`と同じ範囲を、2 MiB境界に揃って丸ごと入る部分は
    /// megapage（Sv39のlevel 1 leaf）1個として、残りは4 KiB pageとして返す。
    /// user address spaceへkernelを借用させるspawnとexecが使う。管理RAMの
    /// 大半がmegapageになるため、写すleafは約3万個から数十個へ減る。
    pub fn blocks(&self) -> impl Iterator<Item = KernelMapping> + '_ {
        self.ranges.iter().flat_map(|range| {
            let end = range.addresses.end;
            let mut address = range.addresses.start;
            core::iter::from_fn(move || {
                if address >= end {
                    return None;
                }
                let mega = address.is_multiple_of(MEGAPAGE_SIZE) && end - address >= MEGAPAGE_SIZE;
                let mapping = KernelMapping {
                    page: VirtPage::from_start(address as u64)
                        .expect("validated kernel mapping ranges are page-aligned"),
                    physical: PhysAddr::try_new(address as u64)
                        .expect("kernel identity mappings fit the physical address field"),
                    flags: range.flags,
                    mega,
                };
                address += if mega { MEGAPAGE_SIZE } else { PAGE_SIZE };
                Some(mapping)
            })
        })
    }

    pub fn mappings(&self) -> impl Iterator<Item = KernelMapping> + '_ {
        self.ranges.iter().flat_map(|range| {
            range.addresses.clone().step_by(PAGE_SIZE).map(|address| {
                KernelMapping::new(
                    VirtPage::from_start(address as u64)
                        .expect("validated kernel mapping ranges are page-aligned"),
                    PhysAddr::try_new(address as u64)
                        .expect("kernel identity mappings fit the physical address field"),
                    range.flags,
                )
            })
        })
    }
}

/// Sv39のmegapage（level 1 leaf）が覆うbyte数。
pub const MEGAPAGE_SIZE: usize = 512 * PAGE_SIZE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelMapping {
    page: VirtPage,
    physical: PhysAddr,
    flags: PageFlags,
    /// `true`なら`page`から2 MiBを覆うmegapage、`false`なら4 KiB page。
    mega: bool,
}

impl KernelMapping {
    /// Creates a kernel mapping for crate-internal consumers that validate
    /// borrowed kernel leaves before installation.
    pub(crate) const fn new(page: VirtPage, physical: PhysAddr, flags: PageFlags) -> Self {
        Self {
            page,
            physical,
            flags,
            mega: false,
        }
    }

    /// 2 MiBのmegapageなら`true`。`page`と`physical`は2 MiB境界にある。
    pub const fn is_mega(self) -> bool {
        self.mega
    }

    pub const fn page(self) -> VirtPage {
        self.page
    }

    pub const fn physical(self) -> PhysAddr {
        self.physical
    }

    pub const fn flags(self) -> PageFlags {
        self.flags
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::{KernelMapError, KernelMapPlan, MEGAPAGE_SIZE, PAGE_SIZE};
    use crate::{memory::KernelSections, vm::PageFlags};
    use std::{collections::BTreeSet, vec::Vec};

    fn fixture_sections() -> KernelSections {
        KernelSections::new(
            0x8020_0000..0x8020_2000,
            0x8020_2000..0x8020_3000,
            0x8020_3000..0x8020_5000,
            0x8020_5000..0x8021_5000,
            0x8021_5000,
        )
        .unwrap()
    }

    // Catches granting write access to executable/read-only sections, omitting
    // the UART mapping, or mapping the first page of the reserved payload.
    #[test]
    fn kernel_plan_uses_minimum_supervisor_permissions() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();

        assert_eq!(
            plan.flags_at(0x8020_0000).unwrap(),
            PageFlags::supervisor_rx()
        );
        assert_eq!(
            plan.flags_at(0x8020_2000).unwrap(),
            PageFlags::supervisor_r()
        );
        assert_eq!(
            plan.flags_at(0x8020_3000).unwrap(),
            PageFlags::supervisor_rw()
        );
        assert_eq!(
            plan.flags_at(0x1000_0000).unwrap(),
            PageFlags::supervisor_rw()
        );
        assert_eq!(plan.flags_at(0x8780_0000), None);
    }

    // Catches accidentally setting U on any section, managed-RAM, or UART
    // leaf while keeping the individual R/W/X bits otherwise correct.
    #[test]
    fn every_kernel_mapping_is_supervisor_only() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();

        assert!(plan.mappings().all(|mapping| !mapping.flags().user()));
    }

    // Catches unaligned device bases, overlap with kernel/managed/UART
    // pages, or more slots than the plan reserves.
    #[test]
    fn kernel_plan_maps_device_pages_and_rejects_invalid_ones() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();
        let plan = plan.with_device_pages(&[0x1000_1000, 0x1000_8000]).unwrap();

        assert_eq!(
            plan.flags_at(0x1000_1000).unwrap(),
            PageFlags::supervisor_rw()
        );
        assert_eq!(
            plan.flags_at(0x1000_8fff).unwrap(),
            PageFlags::supervisor_rw()
        );
        assert_eq!(plan.flags_at(0x1000_2000), None);
        assert!(plan.mappings().all(|mapping| !mapping.flags().user()));

        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();
        // 非整列
        assert_eq!(
            plan.clone().with_device_pages(&[0x1000_1001]),
            Err(KernelMapError::InvalidDeviceRange)
        );
        // UART pageと重複
        assert_eq!(
            plan.clone().with_device_pages(&[0x1000_0000]),
            Err(KernelMapError::InvalidDeviceRange)
        );
        // managed RAMと重複
        assert_eq!(
            plan.clone().with_device_pages(&[0x8021_5000]),
            Err(KernelMapError::InvalidDeviceRange)
        );
        // device同士の重複
        assert_eq!(
            plan.clone().with_device_pages(&[0x1000_1000, 0x1000_1000]),
            Err(KernelMapError::InvalidDeviceRange)
        );
        // slot超過
        assert_eq!(
            plan.with_device_pages(&[0x1000_1000; 9]),
            Err(KernelMapError::InvalidDeviceRange)
        );
    }

    // Catches an off-by-one slot limit (refusing the eighth device page or
    // letting a ninth one take the PLIC slot) and a slot index that writes a
    // device page over one of the default mappings.
    #[test]
    fn kernel_plan_fills_every_device_slot_and_keeps_the_default_mappings() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();
        // QEMU `virt`のvirtio-mmio 8個と同じ配置に、重複しない9個目を足す。
        let bases: Vec<usize> = (0..9).map(|slot| 0x1000_1000 + slot * PAGE_SIZE).collect();
        let pages = |plan: &KernelMapPlan| {
            plan.mappings()
                .map(|mapping| (mapping.page().start().as_u64() as usize, mapping.flags()))
                .collect::<Vec<_>>()
        };

        // 9個は互いに重複しないので、拒否の理由はslot数だけである。
        assert_eq!(
            plan.clone().with_device_pages(&bases),
            Err(KernelMapError::InvalidDeviceRange)
        );

        let devices = plan.clone().with_device_pages(&bases[..8]).unwrap();
        let mut expected = pages(&plan);
        expected.extend(
            bases[..8]
                .iter()
                .map(|&base| (base, PageFlags::supervisor_rw())),
        );
        assert_eq!(pages(&devices), expected);

        // device slotを使い切っても、PLIC専用slotは空いたまま残る。
        let with_plic = devices.with_plic_page(0x0c00_0000, 1).unwrap();
        assert_eq!(
            with_plic.flags_at(0x0c00_0000),
            Some(PageFlags::supervisor_rw())
        );
        assert_eq!(
            with_plic.flags_at(bases[7]),
            Some(PageFlags::supervisor_rw())
        );
    }

    // Catches treating a device page or PLIC window that only touches
    // another mapping as an overlap, and missing a device page that lies
    // inside the PLIC window away from both of its ends.
    #[test]
    fn kernel_plan_rejects_only_real_overlaps_with_device_and_plic_windows() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();
        let rw = Some(PageFlags::supervisor_rw());

        // UART pageの直下で終わるdevice pageは、接しているだけで重複しない。
        let below_uart = plan.clone().with_device_pages(&[0x0fff_f000]).unwrap();
        assert_eq!(below_uart.flags_at(0x0fff_f000), rw);

        // context 1のPLIC窓は0x0c00_0000..0x0c20_2000であり、
        // 両端に接するdevice pageとは共存できる。
        let touching = plan
            .clone()
            .with_device_pages(&[0x0bff_f000, 0x0c20_2000])
            .unwrap()
            .with_plic_page(0x0c00_0000, 1)
            .unwrap();
        for address in [0x0bff_f000, 0x0c00_0000, 0x0c20_1fff, 0x0c20_2000] {
            assert_eq!(touching.flags_at(address), rw);
        }

        // 窓の内側にあるdevice pageは、窓のどちらの端にも接していなくても重複である。
        assert_eq!(
            plan.with_device_pages(&[0x0c10_0000])
                .unwrap()
                .with_plic_page(0x0c00_0000, 1),
            Err(KernelMapError::InvalidDeviceRange)
        );
    }

    // Catches mapping only up to hart 0's claim block: a kernel booted on
    // hart 1 of QEMU `virt` claims through context 3 at base + 0x20_3004,
    // which must lie inside the window while the following block stays
    // unmapped. Unaligned bases and windows past the address space fail.
    #[test]
    fn kernel_plan_maps_the_plic_up_to_the_boot_context() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();
        let rw = Some(PageFlags::supervisor_rw());

        let hart0 = plan.clone().with_plic_page(0x0c00_0000, 1).unwrap();
        assert_eq!(hart0.flags_at(0x0c20_1004), rw);
        assert_eq!(hart0.flags_at(0x0c20_2000), None);

        let hart1 = plan.clone().with_plic_page(0x0c00_0000, 3).unwrap();
        assert_eq!(hart1.flags_at(0x0c00_002c), rw);
        assert_eq!(hart1.flags_at(0x0c00_2180), rw);
        assert_eq!(hart1.flags_at(0x0c20_3004), rw);
        assert_eq!(hart1.flags_at(0x0c20_4000), None);
        assert!(hart1.mappings().all(|mapping| !mapping.flags().user()));

        assert_eq!(
            plan.clone().with_plic_page(0x0c00_0000, usize::MAX),
            Err(KernelMapError::InvalidDeviceRange)
        );
        assert_eq!(
            plan.with_plic_page(0x0c00_0800, 1),
            Err(KernelMapError::InvalidDeviceRange)
        );
    }

    // Catches skipped, duplicated, reordered, or non-identity pages anywhere
    // in the complete section/stack/managed-RAM/UART mapping sequence.
    #[test]
    fn kernel_plan_enumerates_the_exact_identity_page_sequence_once() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();
        let mappings = plan.mappings().collect::<Vec<_>>();
        let expected_pages = (0x8020_0000usize..0x8020_2000)
            .step_by(0x1000)
            .chain((0x8020_2000..0x8020_3000).step_by(0x1000))
            .chain((0x8020_3000..0x8020_5000).step_by(0x1000))
            .chain((0x8020_5000..0x8021_5000).step_by(0x1000))
            .chain((0x8021_5000..0x8780_0000).step_by(0x1000))
            .chain((0x1000_0000..0x1000_1000).step_by(0x1000))
            .map(|address| address as u64)
            .collect::<Vec<_>>();
        let actual_pages = mappings
            .iter()
            .map(|mapping| mapping.page().start().as_u64())
            .collect::<Vec<_>>();
        let unique_pages = actual_pages.iter().copied().collect::<BTreeSet<_>>();

        assert_eq!(mappings.len(), 30_209);
        assert_eq!(actual_pages, expected_pages);
        assert_eq!(unique_pages.len(), mappings.len());
        assert!(
            mappings
                .iter()
                .all(|mapping| { mapping.page().start().as_u64() == mapping.physical().as_u64() })
        );
    }

    // Catches inclusive range ends, a missing first/final page, permission
    // bleed across section boundaries, or any payload page becoming mapped.
    #[test]
    fn kernel_plan_honors_every_mapping_and_payload_boundary() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();

        for address in [0x8020_0000, 0x8020_1000] {
            assert_eq!(plan.flags_at(address), Some(PageFlags::supervisor_rx()));
        }
        assert_eq!(plan.flags_at(0x8020_2000), Some(PageFlags::supervisor_r()));
        for address in [
            0x8020_3000,
            0x8020_4000,
            0x8020_5000,
            0x8021_4000,
            0x8021_5000,
            0x877f_f000,
            0x1000_0000,
        ] {
            assert_eq!(plan.flags_at(address), Some(PageFlags::supervisor_rw()));
        }
        assert_eq!(plan.flags_at(0x8780_0000), None);
        assert_eq!(plan.flags_at(0x1000_1000), None);

        for payload_address in [0x8780_0000, 0x87c0_0000, 0x87ff_f000, 0x8800_0000] {
            assert_eq!(plan.flags_at(payload_address), None);
        }
        assert!(plan.mappings().all(|mapping| {
            let address = mapping.page().start().as_u64();
            !(0x8780_0000..0x8800_0000).contains(&address)
        }));
    }

    // Catches mapping the whole 6 MiB window, granting write or user access to
    // payload pages, rounding pages down, or letting payload pages replace the
    // identity mappings.
    #[test]
    fn payload_pages_map_exactly_the_used_pages_supervisor_read_only() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000)
            .unwrap()
            .with_payload_pages(0x8780_0000..0x87e0_0000, 0x1234)
            .unwrap();

        // 0x1234 byteは2 pageへ切り上げされる。
        assert_eq!(plan.flags_at(0x8780_0000), Some(PageFlags::supervisor_r()));
        assert_eq!(plan.flags_at(0x8780_1000), Some(PageFlags::supervisor_r()));
        assert_eq!(plan.flags_at(0x8780_2000), None);
        for address in [0x8780_0000, 0x8780_1000] {
            let flags = plan.flags_at(address).unwrap();
            assert!(!flags.user());
            assert!(!flags.write());
            assert!(flags.read());
        }

        // 既存のidentity mappingはpayload pageに隣接したまま保たれる。
        assert_eq!(plan.flags_at(0x877f_f000), Some(PageFlags::supervisor_rw()));
        // 窓の残り (6 MiB - 8 KiB) はmapしない。
        assert_eq!(plan.flags_at(0x8790_0000), None);
        let payload_mappings = plan
            .mappings()
            .filter(|mapping| (0x8780_0000..0x8800_0000).contains(&mapping.page().start().as_u64()))
            .count();
        assert_eq!(payload_mappings, 2);
    }

    // Catches a payload range that does not start at the reserved window base
    // or that reaches past the window end.
    #[test]
    fn payload_pages_reject_ranges_outside_the_reserved_window() {
        let sections = fixture_sections();
        let base = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();

        assert_eq!(
            base.clone()
                .with_payload_pages(0x8780_0001..0x87e0_0000, 0x1000),
            Err(KernelMapError::InvalidPayloadRange)
        );
        assert_eq!(
            base.clone()
                .with_payload_pages(0x8790_0000..0x87e0_0000, 0x1000),
            Err(KernelMapError::InvalidPayloadRange)
        );
        assert_eq!(
            base.with_payload_pages(0x8780_0000..0x87e0_0000, 6 * 1024 * 1024 + 1),
            Err(KernelMapError::InvalidPayloadRange)
        );
    }

    // Catches refusing a payload that fills the reserved window exactly, and
    // accepting a window whose end is not page-aligned or that is empty.
    #[test]
    fn payload_pages_fill_an_exact_window_and_reject_malformed_windows() {
        let sections = fixture_sections();
        let base = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();

        // 6 MiBちょうどのpayloadは窓の最後のpageまでmapし、窓の外はmapしない。
        let exact = base
            .clone()
            .with_payload_pages(0x8780_0000..0x87e0_0000, 6 * 1024 * 1024)
            .unwrap();
        assert_eq!(exact.flags_at(0x87df_ffff), Some(PageFlags::supervisor_r()));
        assert_eq!(exact.flags_at(0x87e0_0000), None);

        // 窓の終端が非整列なら、payloadが先頭pageに収まっても拒否する。
        assert_eq!(
            base.clone()
                .with_payload_pages(0x8780_0000..0x8780_2001, 0x1000),
            Err(KernelMapError::InvalidPayloadRange)
        );
        // 空の窓は、payloadが空でも拒否する。
        assert_eq!(
            base.with_payload_pages(0x8780_0000..0x8780_0000, 0),
            Err(KernelMapError::InvalidPayloadRange)
        );
    }

    // Catches a payload window that does not start at the plan's managed-RAM
    // end, which would map a suffix detached from the reserved window.
    #[test]
    fn payload_pages_reject_a_window_detached_from_managed_ram() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_1000, 0x1000_0000).unwrap();

        assert_eq!(
            plan.with_payload_pages(0x8790_0000..0x87e0_0000, 0x1000),
            Err(KernelMapError::InvalidPayloadRange)
        );
    }

    // Catches rejecting a nonstandard managed end even though the payload
    // window is derived from the discovered machine, not a fixed address.
    #[test]
    fn payload_pages_accept_a_window_adjacent_to_a_nonstandard_managed_end() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_1000, 0x1000_0000)
            .unwrap()
            .with_payload_pages(0x8780_1000..0x8780_1000 + 0x2000, 0x1000)
            .unwrap();

        assert_eq!(plan.flags_at(0x8780_1000), Some(PageFlags::supervisor_r()));
        assert_eq!(plan.flags_at(0x8780_2000), None);
    }

    // Catches overflowing while rounding an untrusted payload length up to a
    // page boundary before the reservation-window check can reject it.
    #[test]
    fn payload_pages_reject_an_overflowing_length_without_panicking() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000).unwrap();

        assert_eq!(
            plan.with_payload_pages(0x8780_0000..0x87e0_0000, usize::MAX),
            Err(KernelMapError::InvalidPayloadRange)
        );
    }

    // Catches a zero-length payload range changing the plan at all.
    #[test]
    fn payload_pages_accept_an_empty_range_as_a_no_op() {
        let sections = fixture_sections();
        let plan = KernelMapPlan::new(&sections, 0x8021_5000, 0x8780_0000, 0x1000_0000)
            .unwrap()
            .with_payload_pages(0x8780_0000..0x87e0_0000, 0)
            .unwrap();

        assert_eq!(plan.flags_at(0x8780_0000), None);
        assert_eq!(plan.mappings().count(), 30_209);

        // blocksは同じpage集合を、2 MiBに揃った部分をmegapageにして覆う。
        let mut covered = Vec::new();
        for block in plan.blocks() {
            let start = block.page().start().as_u64() as usize;
            assert_eq!(block.physical().as_u64() as usize, start);
            let len = if block.is_mega() {
                assert!(start.is_multiple_of(MEGAPAGE_SIZE));
                MEGAPAGE_SIZE
            } else {
                PAGE_SIZE
            };
            covered.extend((start..start + len).step_by(PAGE_SIZE));
        }
        let pages: Vec<usize> = plan
            .mappings()
            .map(|mapping| mapping.page().start().as_u64() as usize)
            .collect();
        assert_eq!(covered, pages);
        assert!(plan.blocks().count() < 1_000);
    }
}
