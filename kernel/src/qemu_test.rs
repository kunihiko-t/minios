#[cfg(any(
    feature = "qemu-test-fdt",
    feature = "qemu-test-virtio",
    feature = "qemu-test-heap",
    feature = "qemu-test-vm",
    feature = "qemu-test-elf",
    feature = "qemu-test-memory",
    feature = "qemu-test-net-arp",
    feature = "qemu-test-net-ping",
    feature = "qemu-test-smp-boot",
    feature = "qemu-test-smp-timer",
    feature = "qemu-test-smp-ipi",
    feature = "qemu-test-smp-irq",
    feature = "qemu-test-smp-heap"
))]
use super::*;

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
const ELF_FIXTURE_OWNED_FRAMES: usize = 23;
#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
const ELF_DIRTY_FRAME_COUNT: usize = 64;
#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
const _: () = assert!(ELF_DIRTY_FRAME_COUNT >= ELF_FIXTURE_OWNED_FRAMES);

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-fdt"))]
// FDTから発見したmachine記述をhostが期待するQEMU `virt`の値と照合する。
// 値そのものをmarkerに載せ、違いがあればMissingMarkerとして検出される。
pub(crate) fn run_fdt_test(spec: &minios_kernel::fdt::MachineSpec) {
    crate::println!(
        "[MINIOS_TEST] fdt: ram=0x{:x}..0x{:x} uart=0x{:x} timebase={}",
        spec.ram.start,
        spec.ram.end,
        spec.uart_base,
        spec.timebase_hz
    );
    crate::println!("[MINIOS_TEST] fdt: ok");
    successful_qemu_test_shutdown()
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-virtio"))]
// FDTが報告するvirtio-mmio slotからblock deviceをprobeし、FAT32 volumeを
// mountして既知fileの内容を検証する。
pub(crate) fn run_virtio_test(
    spec: &minios_kernel::fdt::MachineSpec,
    frames: &mut dyn FrameSource,
) {
    use minios_kernel::storage::fat32::Fat32;
    use minios_kernel::storage::virtio_blk::{VirtioBlk, VirtioError};

    let mut blk = None;
    for &base in &spec.virtio_mmio[..spec.virtio_mmio_count] {
        // Safety: `base`はFDTが報告したMMIO領域で、`with_device_pages`が
        // S-mode R+Wとしてmap済み。
        let mmio = unsafe { drivers::virtio_mmio::MmioRegs::new(base) };
        let Some(frame) = frames.allocate() else {
            fatal_qemu_test(format_args!("virtio: region frame allocation failed"));
        };
        match VirtioBlk::init(mmio, VirtioRegionPage::new(frame)) {
            Ok(device) => {
                crate::println!(
                    "[MINIOS_TEST] virtio: block at 0x{base:x} capacity={} sectors",
                    device.capacity_sectors()
                );
                blk = Some(device);
                break;
            }
            // 空slot (BadMagic) かblock以外のdeviceなら次のslotを試す。
            // 失敗したregionはdropでframeがpoolへ返る。
            Err(
                VirtioError::BadMagic
                | VirtioError::NotBlockDevice(_)
                | VirtioError::UnsupportedVersion(_),
            ) => {}
            Err(error) => {
                fatal_qemu_test(format_args!("virtio: init failed at 0x{base:x}: {error:?}"));
            }
        }
    }
    let Some(blk) = blk else {
        fatal_qemu_test(format_args!("virtio: no block device found"));
    };

    let mut fs = match Fat32::mount(blk) {
        Ok(fs) => fs,
        Err(error) => fatal_qemu_test(format_args!("virtio: mount failed: {error:?}")),
    };

    let mut listed = false;
    if fs
        .for_each_root_entry(|entry| {
            if entry.name() == "HELLO.TXT" {
                listed = true;
            }
        })
        .is_err()
    {
        fatal_qemu_test(format_args!("virtio: root listing failed"));
    }
    if !listed {
        fatal_qemu_test(format_args!("virtio: HELLO.TXT not in root listing"));
    }

    // disk image builderが書き込む固定内容と照合する。
    const EXPECTED: &[u8] = b"hello from virtio\n";
    let mut collected = [0u8; 64];
    let mut len = 0usize;
    if fs
        .read_root_file("HELLO.TXT", |chunk| {
            let end = (len + chunk.len()).min(collected.len());
            collected[len..end].copy_from_slice(&chunk[..end - len]);
            len = end;
        })
        .is_err()
    {
        fatal_qemu_test(format_args!("virtio: read HELLO.TXT failed"));
    }
    if &collected[..len] != EXPECTED {
        fatal_qemu_test(format_args!("virtio: HELLO.TXT content mismatch len={len}"));
    }
    crate::println!("[MINIOS_TEST] virtio: ok");
    successful_qemu_test_shutdown()
}

#[cfg(all(
    target_arch = "riscv64",
    any(feature = "qemu-test-net-arp", feature = "qemu-test-net-ping")
))]
type NetDevice = minios_kernel::net::virtio_net::VirtioNet<
    drivers::virtio_mmio::MmioRegs,
    FrameRegion<minios_kernel::net::virtio_net::NetQueueRegion>,
    FrameRegion<minios_kernel::net::virtio_net::NetRxBufPage>,
>;

#[cfg(all(
    target_arch = "riscv64",
    any(feature = "qemu-test-net-arp", feature = "qemu-test-net-ping")
))]
// FDTが報告するvirtio-mmio slotからnet deviceをprobeし、deviceとその
// PLIC sourceを返す。queue領域とrx pageはframe poolから取り、初期化できた
// deviceを見つけるまでslotを順に試す。
fn probe_net_device(
    spec: &minios_kernel::fdt::MachineSpec,
    frames: &mut dyn FrameSource,
) -> (NetDevice, u32) {
    use minios_kernel::net::virtio_net::{NetError, NetQueueRegion, NetRxBufPage, VirtioNet};

    for (slot, &base) in spec.virtio_mmio[..spec.virtio_mmio_count]
        .iter()
        .enumerate()
    {
        // Safety: `base`はFDTが報告したMMIO領域で、`with_device_pages`が
        // S-mode R+Wとしてmap済み。
        let mmio = unsafe { drivers::virtio_mmio::MmioRegs::new(base) };
        let Some(queue_frame) = frames.allocate() else {
            fatal_qemu_test(format_args!("net: queue frame allocation failed"));
        };
        let region = FrameRegion::<NetQueueRegion>::new(queue_frame);
        let mut rx_slots = [None, None, None, None];
        for slot in &mut rx_slots {
            let Some(frame) = frames.allocate() else {
                fatal_qemu_test(format_args!("net: rx frame allocation failed"));
            };
            *slot = Some(FrameRegion::<NetRxBufPage>::new(frame));
        }
        let rx_pages = rx_slots.map(|page| page.expect("rx page slots are all populated above"));
        match VirtioNet::init(mmio, region, rx_pages) {
            Ok(device) => {
                crate::println!(
                    "[MINIOS_TEST] net: virtio-net at 0x{base:x} mac={:02x?}",
                    device.mac()
                );
                let irq = spec.virtio_mmio_irq[slot];
                if irq != 0 {
                    drivers::plic::enable(irq);
                }
                return (device, irq);
            }
            // 空slotかnet以外のdeviceなら次のslotを試す。
            Err(
                NetError::BadMagic | NetError::NotNetDevice(_) | NetError::UnsupportedVersion(_),
            ) => {}
            Err(error) => {
                fatal_qemu_test(format_args!("net: init failed at 0x{base:x}: {error:?}"));
            }
        }
    }
    fatal_qemu_test(format_args!("net: no net device found"));
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-net-arp"))]
// FDTが報告するvirtio-mmio slotからnet deviceをprobeし、QEMU user-netの
// gateway (10.0.2.2) へARP requestを送ってreplyを受け取る。TX/RXの両
// queueが実際にframeを運んだことと、used-buffer割り込みがPLIC経由で
// claimできたことをmarkerで観測する。
pub(crate) fn run_net_arp_test(
    spec: &minios_kernel::fdt::MachineSpec,
    frames: &mut dyn FrameSource,
) {
    use minios_kernel::net::arp;

    const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];
    const GUEST_IP: [u8; 4] = [10, 0, 2, 15];

    let (mut net, net_irq) = probe_net_device(spec, frames);

    let mut request = [0u8; arp::ARP_FRAME_LEN];
    arp::encode_request(&mut request, net.mac(), GUEST_IP, GATEWAY_IP);
    if let Err(error) = net.transmit(&request) {
        fatal_qemu_test(format_args!("net: transmit failed: {error:?}"));
    }

    // replyをdeadlineまでpollする。used-buffer割り込みはPLIC claimで
    // 処理し、claim回数が割り込み経路の稼働証拠になる。
    let deadline = time::ticks() + 100;
    let mac = net.mac();
    let mut reply = None;
    while time::ticks() < deadline && reply.is_none() {
        drivers::plic::handle_external_pending();
        let mut found = None;
        match net.drain_rx(&mut |frame| {
            if let Some(candidate) = arp::parse_reply(frame, &mac) {
                found = Some(candidate);
            }
        }) {
            Ok(_) => reply = found,
            Err(error) => fatal_qemu_test(format_args!("net: drain failed: {error:?}")),
        }
    }
    let Some(reply) = reply else {
        let (rx_avail, rx_used, tx_used, queue_len, istatus) = net.debug_state();
        fatal_qemu_test(format_args!(
            "net: no ARP reply within deadline rx_avail={rx_avail} rx_used={rx_used} tx_used={tx_used} qlen={queue_len} istatus={istatus}"
        ));
    };
    crate::println!(
        "[MINIOS_TEST] net-arp: gateway {}.{}.{}.{} at {:02x?}",
        reply.sender_ip[0],
        reply.sender_ip[1],
        reply.sender_ip[2],
        reply.sender_ip[3],
        reply.sender_mac
    );
    // claimが一度も無ければdeviceのinterrupt lineが動いていない。
    if net_irq != 0 && drivers::plic::virtio_irq_claims_for(net_irq) == 0 {
        fatal_qemu_test(format_args!(
            "net: ARP reply arrived without a virtio interrupt claim"
        ));
    }
    crate::println!("[MINIOS_TEST] net-arp: ok");
    successful_qemu_test_shutdown()
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-net-ping"))]
// virtio-netの上に最小network stackを載せ、QEMU user-netのgateway
// (10.0.2.2) へICMP echo requestを投げてreplyを受け取る。stack内の
// ARP解決・IPv4/ICMP codec・RX demuxが実deviceで動くことと、used-buffer
// 割り込みがPLIC経由でclaimできたことを観測する。
pub(crate) fn run_net_ping_test(
    spec: &minios_kernel::fdt::MachineSpec,
    frames: &mut dyn FrameSource,
) {
    use minios_kernel::net::stack::Stack;

    const GATEWAY_IP: [u8; 4] = [10, 0, 2, 2];
    const GUEST_IP: [u8; 4] = [10, 0, 2, 15];

    let (net, net_irq) = probe_net_device(spec, frames);
    let mut stack = Stack::new(net, GUEST_IP);
    if let Err(error) = stack.ping(GATEWAY_IP, 0x4d53, 1, b"minios-ping") {
        fatal_qemu_test(format_args!("net-ping: ping failed: {error:?}"));
    }
    crate::println!(
        "[MINIOS_TEST] net-ping: gateway {}.{}.{}.{} replied",
        GATEWAY_IP[0],
        GATEWAY_IP[1],
        GATEWAY_IP[2],
        GATEWAY_IP[3]
    );
    // stackの待機loopはused ringを直接pollするため、積まれたpending分を
    // 最後にまとめてclaimし、deviceのinterrupt lineが上がったことを確認する。
    drivers::plic::handle_external_pending();
    if net_irq != 0 && drivers::plic::virtio_irq_claims_for(net_irq) == 0 {
        fatal_qemu_test(format_args!(
            "net-ping: echo reply arrived without a virtio interrupt claim"
        ));
    }
    crate::println!("[MINIOS_TEST] net-ping: ok");
    successful_qemu_test_shutdown()
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-heap"))]
// `GlobalAlloc`経由の`alloc`crate型と、ヒープ統計の整合をゲスト上で確認する。
pub(crate) fn run_heap_test() {
    use alloc::boxed::Box;
    use alloc::vec::Vec;

    // kernel address spaceの所有権台帳などがすでにheap上にあるため、
    // 検査はtest自身の割り当てが解放へ戻るかの差分で行う。基準値は
    // test自身が割り当てる前に取る。
    let baseline = KERNEL_HEAP.stats();

    // Vecの成長が再割り当てと既存内容の保持を繰り返すことを確認する。
    let mut values: Vec<u64> = Vec::new();
    for i in 0..512u64 {
        values.push(i * 3);
    }
    let sum: u64 = values.iter().sum();
    if values.len() != 512 || sum != 512 * 511 / 2 * 3 {
        fatal_qemu_test(format_args!("heap: vec contents mismatch"));
    }
    drop(values);

    // 解放後の新規割り当てが再利用と`dealloc`経路を通ることを確認する。
    let boxed = Box::new(0x5a5a_u64);
    if *boxed != 0x5a5a {
        fatal_qemu_test(format_args!("heap: box readback mismatch"));
    }
    drop(boxed);

    // VecとBoxをすべて解放したので、割り当て量は基準値へ戻っているはずである。
    let stats = KERNEL_HEAP.stats();
    if stats.total != KERNEL_HEAP_LEN || stats.free == 0 || stats.allocated != baseline.allocated {
        fatal_qemu_test(format_args!("heap: unexpected stats {stats:?}"));
    }

    // 初期領域を超える割り当てはframe poolからの成長で賄われる。
    // 台帳spanがheap下端に居座るため、要求は拡張側の空きだけで賄う。
    let frames_before = GlobalFrames.stats();
    let mut large: Vec<u8> = Vec::new();
    if large
        .try_reserve_exact(KERNEL_HEAP_LEN + PAGE_SIZE)
        .is_err()
    {
        fatal_qemu_test(format_args!("heap: growth allocation failed"));
    }
    let grown = KERNEL_HEAP.stats();
    let frames_after = GlobalFrames.stats();
    if grown.total <= KERNEL_HEAP_LEN || frames_after.allocated <= frames_before.allocated {
        fatal_qemu_test(format_args!(
            "heap: no growth: stats={grown:?} frames={frames_after:?}"
        ));
    }
    crate::println!(
        "[MINIOS_TEST] heap: grew total={} pool_free={}",
        grown.total,
        frames_after.free
    );
    drop(large);
    if KERNEL_HEAP.stats().allocated != baseline.allocated {
        fatal_qemu_test(format_args!("heap: grown allocation was not released"));
    }
    // 成長分がまとめて空くと、下端の空きpageはframe poolへ返され、
    // 領域とpoolの占有は成長前の基準へ戻る。
    let released = KERNEL_HEAP.stats();
    let frames_released = GlobalFrames.stats();
    if released.total != KERNEL_HEAP_LEN || frames_released.allocated != frames_before.allocated {
        fatal_qemu_test(format_args!(
            "heap: grown pages were not returned: stats={released:?} frames={frames_released:?}"
        ));
    }
    crate::println!(
        "[MINIOS_TEST] heap: returned total={} pool_allocated={}",
        released.total,
        frames_released.allocated
    );

    crate::println!(
        "[MINIOS_TEST] heap: total={} largest_free={} blocks={}",
        stats.total,
        stats.largest_free,
        stats.free_blocks
    );
    crate::println!("[MINIOS_TEST] heap: ok");
    successful_qemu_test_shutdown()
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-vm"))]
pub(crate) fn run_vm_test(kernel_space: &AddressSpace, memory: &IdentityFrameStore) {
    expect_kernel_range(
        kernel_space,
        memory,
        ".text",
        core::ptr::addr_of!(__text_start) as usize,
        core::ptr::addr_of!(__text_end) as usize,
        (true, false, true, false),
    );
    expect_kernel_range(
        kernel_space,
        memory,
        ".rodata",
        core::ptr::addr_of!(__rodata_start) as usize,
        core::ptr::addr_of!(__rodata_end) as usize,
        (true, false, false, false),
    );
    expect_kernel_range(
        kernel_space,
        memory,
        ".data/.bss",
        core::ptr::addr_of!(__data_start) as usize,
        core::ptr::addr_of!(__bss_end) as usize,
        (true, true, false, false),
    );
    expect_kernel_range(
        kernel_space,
        memory,
        "boot stack",
        core::ptr::addr_of!(__boot_stack_start) as usize,
        core::ptr::addr_of!(__boot_stack_end) as usize,
        (true, true, false, false),
    );
    expect_kernel_range(
        kernel_space,
        memory,
        "UART",
        machine::spec().uart_base,
        machine::spec().uart_base + PAGE_SIZE,
        (true, true, false, false),
    );

    let payload = VirtAddr::try_new(machine::spec().payload_window().start as u64)
        .expect("payload start is an Sv39 address");
    let actual = kernel_space.translate(memory, payload);
    if !matches!(actual, Err(VmError::NotMapped)) {
        fatal_qemu_test(format_args!(
            "vm mapping payload @ {:#x}: expected NotMapped, actual {actual:?}",
            payload.as_u64()
        ));
    }

    crate::println!("[MINIOS_TEST] vm: ok");
    successful_qemu_test_shutdown()
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-vm"))]
fn expect_kernel_range(
    kernel_space: &AddressSpace,
    memory: &IdentityFrameStore,
    region: &str,
    start: usize,
    end: usize,
    expected_flags: (bool, bool, bool, bool),
) {
    if start >= end || !start.is_multiple_of(PAGE_SIZE) || !end.is_multiple_of(PAGE_SIZE) {
        fatal_qemu_test(format_args!(
            "vm range {region}: expected nonempty page-aligned [start,end), actual [{start:#x},{end:#x})"
        ));
    }
    let expected_pages = (end - start) / PAGE_SIZE;
    let mut checked_pages = 0usize;
    for address in (start..end).step_by(PAGE_SIZE) {
        let virtual_address = VirtAddr::try_new(address as u64)
            .expect("linker and MMIO addresses are valid Sv39 values");
        let actual = kernel_space.translate(memory, virtual_address);
        let matches = matches!(
            actual,
            Ok((physical, flags))
                if physical.as_u64() == address as u64
                    && (flags.read(), flags.write(), flags.execute(), flags.user())
                        == expected_flags
        );
        if !matches {
            fatal_qemu_test(format_args!(
                "vm range {region} page {checked_pages}/{expected_pages} @ {address:#x} in [{start:#x},{end:#x}): expected identity physical={address:#x} flags(R,W,X,U)={expected_flags:?}, actual {actual:?}"
            ));
        }
        checked_pages += 1;
    }
    let observed_end = start + checked_pages * PAGE_SIZE;
    if checked_pages != expected_pages || observed_end != end {
        fatal_qemu_test(format_args!(
            "vm range {region}: expected {expected_pages} pages ending exclusively at {end:#x}, actual {checked_pages} pages ending at {observed_end:#x}"
        ));
    }
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
pub(crate) fn run_elf_test(
    kernel_space: &AddressSpace,
    frames: &mut dyn FrameSource,
    memory: &mut IdentityFrameStore,
) {
    let before = frames.stats();
    dirty_reusable_elf_frames(frames, memory, before);
    if frames.stats() != before {
        fatal_qemu_test(format_args!(
            "elf dirty-frame recovery: allocator expected={before:?} actual={:?}",
            frames.stats()
        ));
    }

    let fixture = valid_riscv64_elf();
    let image = match load_image(&fixture, frames, memory) {
        Ok(image) => image,
        Err(error) => {
            fatal_qemu_test(format_args!(
                "elf load: {error:?}; allocator expected={before:?} actual={:?}",
                frames.stats()
            ));
        }
    };

    let inspection = inspect_loaded_elf(&image, kernel_space, memory);
    if let Err(error) = image.destroy(frames) {
        fatal_qemu_test(format_args!(
            "elf destroy: {:?}; inspection={inspection:?}; allocator expected={before:?} actual={:?}",
            error.frame_error(),
            frames.stats()
        ));
    }

    let after = frames.stats();
    if let Err(error) = inspection {
        fatal_qemu_test(format_args!(
            "elf inspection: {error:?}; recovery allocator expected={before:?} actual={after:?}"
        ));
    }
    if after != before {
        fatal_qemu_test(format_args!(
            "elf recovery allocator: expected={before:?}, actual={after:?}"
        ));
    }

    crate::println!("[MINIOS_TEST] elf: ok");
    successful_qemu_test_shutdown()
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
fn dirty_reusable_elf_frames(
    frames: &mut dyn FrameSource,
    memory: &mut IdentityFrameStore,
    baseline: FrameStats,
) {
    let mut dirty_frames: [Option<PhysFrame>; ELF_DIRTY_FRAME_COUNT] =
        [const { None }; ELF_DIRTY_FRAME_COUNT];
    let pattern = [0xa5; 64];

    // FrameAllocator::allocate scans its bitmap from index zero. Holding the
    // lowest 64 free frames, dirtying them, and then releasing all of them
    // makes the next 23 fixture allocations reuse dirty frames before any
    // untouched frame. The host characterization test fixes that 23-frame
    // requirement (five page tables, two segments, and sixteen stack pages).
    for index in 0..ELF_DIRTY_FRAME_COUNT {
        let frame = match frames.allocate() {
            Some(frame) => frame,
            None => {
                let cleanup_error = release_dirty_elf_frames(frames, &mut dirty_frames);
                fatal_qemu_test(format_args!(
                    "elf dirty-frame allocation {index}/{ELF_DIRTY_FRAME_COUNT}: out of frames; cleanup={cleanup_error:?}; allocator expected={baseline:?} actual={:?}",
                    frames.stats()
                ));
            }
        };
        let frame_start = frame.start();
        dirty_frames[index] = Some(frame);
        for offset in (0..PAGE_SIZE).step_by(pattern.len()) {
            if let Err(error) = memory.copy_into(frame_start, offset, &pattern) {
                let cleanup_error = release_dirty_elf_frames(frames, &mut dirty_frames);
                fatal_qemu_test(format_args!(
                    "elf dirty-frame write {index}/{ELF_DIRTY_FRAME_COUNT} frame={frame_start:#x} offset={offset:#x}: {error:?}; cleanup={cleanup_error:?}; allocator expected={baseline:?} actual={:?}",
                    frames.stats()
                ));
            }
        }
    }

    if let Some(error) = release_dirty_elf_frames(frames, &mut dirty_frames) {
        fatal_qemu_test(format_args!(
            "elf dirty-frame release: {error:?}; allocator expected={baseline:?} actual={:?}",
            frames.stats()
        ));
    }
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
fn release_dirty_elf_frames(
    frames: &mut dyn FrameSource,
    dirty_frames: &mut [Option<PhysFrame>; ELF_DIRTY_FRAME_COUNT],
) -> Option<FrameError> {
    let mut first_error = None;
    for slot in dirty_frames {
        if let Some(frame) = slot.take()
            && let Err(error) = frames.deallocate(frame)
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }
    first_error
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
#[derive(Debug)]
enum ElfTestFailure {
    Entry {
        expected: u64,
        actual: u64,
    },
    Mapping {
        region: &'static str,
        address: u64,
        expected: PageFlags,
        actual: Result<(PhysAddr, PageFlags), VmError<IdentityFrameStoreError>>,
    },
    Read {
        region: &'static str,
        address: u64,
        error: VmError<IdentityFrameStoreError>,
    },
    Bytes {
        region: &'static str,
        address: u64,
        expected: [u8; 4],
        actual: [u8; 4],
    },
    NonZero {
        region: &'static str,
        address: u64,
        actual: u8,
    },
    Guard {
        address: u64,
        actual: Result<(PhysAddr, PageFlags), VmError<IdentityFrameStoreError>>,
    },
    UserSeparation {
        kernel: PageFlags,
        user: PageFlags,
    },
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
impl core::fmt::Display for ElfTestFailure {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Entry { expected, actual } => {
                write!(
                    formatter,
                    "entry: expected={expected:#x}, actual={actual:#x}"
                )
            }
            Self::Mapping {
                region,
                address,
                expected,
                actual,
            } => write!(
                formatter,
                "{region} mapping @ {address:#x}: expected flags={expected:?}, actual={actual:?}"
            ),
            Self::Read {
                region,
                address,
                error,
            } => write!(
                formatter,
                "{region} bytes @ {address:#x}: translate/copy_out error={error:?}"
            ),
            Self::Bytes {
                region,
                address,
                expected,
                actual,
            } => write!(
                formatter,
                "{region} bytes @ {address:#x}: expected={expected:02x?}, actual={actual:02x?}"
            ),
            Self::NonZero {
                region,
                address,
                actual,
            } => write!(
                formatter,
                "{region} zero fill @ {address:#x}: expected=00, actual={actual:02x}"
            ),
            Self::Guard { address, actual } => write!(
                formatter,
                "guard @ {address:#x}: expected NotMapped, actual={actual:?}"
            ),
            Self::UserSeparation { kernel, user } => write!(
                formatter,
                "U-bit separation: expected kernel U=0/user U=1, actual kernel={kernel:?} user={user:?}"
            ),
        }
    }
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
fn inspect_loaded_elf(
    image: &LoadedImage,
    kernel_space: &AddressSpace,
    memory: &IdentityFrameStore,
) -> Result<(), ElfTestFailure> {
    const ENTRY: u64 = 0x0010_0000;
    const DATA: u64 = 0x0020_0000;

    if image.entry().as_u64() != ENTRY {
        return Err(ElfTestFailure::Entry {
            expected: ENTRY,
            actual: image.entry().as_u64(),
        });
    }

    let user_rx =
        PageFlags::new(true, false, true, true).expect("fixture user text permissions are valid");
    let user_rw =
        PageFlags::new(true, true, false, true).expect("fixture user data permissions are valid");
    let text_flags = expect_elf_mapping(image, memory, "text", ENTRY, user_rx)?;
    let mut text = [0u8; 4];
    copy_virtual(image, memory, "text", ENTRY, &mut text)?;
    if text != [0x13, 0x00, 0x00, 0x00] {
        return Err(ElfTestFailure::Bytes {
            region: "text",
            address: ENTRY,
            expected: [0x13, 0x00, 0x00, 0x00],
            actual: text,
        });
    }
    expect_zero_virtual(image, memory, "text padding", ENTRY + 4, PAGE_SIZE - 4)?;

    expect_elf_mapping(image, memory, "data", DATA, user_rw)?;
    let mut data = [0u8; 4];
    copy_virtual(image, memory, "data", DATA, &mut data)?;
    if data != *b"MCB1" {
        return Err(ElfTestFailure::Bytes {
            region: "data",
            address: DATA,
            expected: *b"MCB1",
            actual: data,
        });
    }
    expect_zero_virtual(image, memory, "data/BSS", DATA + 4, PAGE_SIZE - 4)?;

    expect_elf_mapping(image, memory, "stack", USER_STACK_BOTTOM, user_rw)?;
    expect_zero_virtual(
        image,
        memory,
        "stack first page",
        USER_STACK_BOTTOM,
        PAGE_SIZE,
    )?;

    let guard = VirtAddr::try_new(USER_GUARD_BOTTOM).expect("guard address is valid Sv39");
    let actual_guard = image.address_space().translate(memory, guard);
    if !matches!(actual_guard, Err(VmError::NotMapped)) {
        return Err(ElfTestFailure::Guard {
            address: USER_GUARD_BOTTOM,
            actual: actual_guard,
        });
    }

    let kernel_text = core::ptr::addr_of!(__text_start) as usize;
    let kernel_virtual =
        VirtAddr::try_new(kernel_text as u64).expect("linker text start is a valid Sv39 address");
    let kernel_actual = kernel_space.translate(memory, kernel_virtual);
    let kernel_flags = match kernel_actual {
        Ok((physical, flags))
            if physical.as_u64() == kernel_text as u64 && flags == PageFlags::supervisor_rx() =>
        {
            flags
        }
        actual => {
            return Err(ElfTestFailure::Mapping {
                region: "kernel text",
                address: kernel_text as u64,
                expected: PageFlags::supervisor_rx(),
                actual,
            });
        }
    };
    if kernel_flags.user() || !text_flags.user() {
        return Err(ElfTestFailure::UserSeparation {
            kernel: kernel_flags,
            user: text_flags,
        });
    }

    Ok(())
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
fn expect_elf_mapping(
    image: &LoadedImage,
    memory: &IdentityFrameStore,
    region: &'static str,
    address: u64,
    expected: PageFlags,
) -> Result<PageFlags, ElfTestFailure> {
    let virtual_address = VirtAddr::try_new(address).expect("fixture addresses are valid Sv39");
    let actual = image.address_space().translate(memory, virtual_address);
    match actual {
        Ok((_physical, flags)) if flags == expected => Ok(flags),
        actual => Err(ElfTestFailure::Mapping {
            region,
            address,
            expected,
            actual,
        }),
    }
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
fn copy_virtual(
    image: &LoadedImage,
    memory: &IdentityFrameStore,
    region: &'static str,
    address: u64,
    output: &mut [u8],
) -> Result<(), ElfTestFailure> {
    let virtual_address = VirtAddr::try_new(address).expect("fixture addresses are valid Sv39");
    let (physical, _flags) = image
        .address_space()
        .translate(memory, virtual_address)
        .map_err(|error| ElfTestFailure::Read {
            region,
            address,
            error,
        })?;
    let physical = physical.as_u64() as usize;
    let frame_start = physical & !(PAGE_SIZE - 1);
    let offset = physical & (PAGE_SIZE - 1);
    memory
        .copy_out(frame_start, offset, output)
        .map_err(|error| ElfTestFailure::Read {
            region,
            address,
            error: VmError::Store(error),
        })
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-elf"))]
fn expect_zero_virtual(
    image: &LoadedImage,
    memory: &IdentityFrameStore,
    region: &'static str,
    start: u64,
    len: usize,
) -> Result<(), ElfTestFailure> {
    let mut checked = 0usize;
    let mut bytes = [0u8; 64];
    while checked < len {
        let address = start + checked as u64;
        let page_remaining = PAGE_SIZE - address as usize % PAGE_SIZE;
        let chunk_len = core::cmp::min(core::cmp::min(bytes.len(), len - checked), page_remaining);
        copy_virtual(image, memory, region, address, &mut bytes[..chunk_len])?;
        if let Some((index, actual)) = bytes[..chunk_len]
            .iter()
            .copied()
            .enumerate()
            .find(|(_, byte)| *byte != 0)
        {
            return Err(ElfTestFailure::NonZero {
                region,
                address: address + index as u64,
                actual,
            });
        }
        checked += chunk_len;
    }
    Ok(())
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-memory"))]
pub(crate) fn run_memory_test(frames: &mut dyn FrameSource) -> ! {
    let first = match frames.allocate() {
        Some(frame) => frame,
        None => fatal_memory_test(),
    };
    let first_start = first.start();
    let second = match frames.allocate() {
        Some(frame) => frame,
        None => fatal_memory_test(),
    };
    // アロケーターは4 KiB単位の物理フレームを返すため、二つのアドレスが異なり、境界にそろっていることをゲスト上で確認する。
    if first == second || first.start() % PAGE_SIZE != 0 || second.start() % PAGE_SIZE != 0 {
        fatal_memory_test();
    }
    if frames.deallocate(first).is_err() {
        fatal_memory_test();
    }
    let reused = match frames.allocate() {
        Some(frame) => frame,
        None => fatal_memory_test(),
    };
    if reused.start() != first_start {
        fatal_memory_test();
    }
    crate::println!("[MINIOS_TEST] memory: ok");
    arch::riscv64::sbi::system_reset(
        arch::riscv64::sbi::ResetType::Shutdown,
        arch::riscv64::sbi::ResetReason::NoReason,
    )
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-memory"))]
fn fatal_memory_test() -> ! {
    crate::console::emergency_print(format_args!("MiniOS memory test failed\r\n"));
    arch::riscv64::sbi::system_reset(
        arch::riscv64::sbi::ResetType::Shutdown,
        arch::riscv64::sbi::ResetReason::SystemFailure,
    )
}

/// `-smp 2`でsecondary hartを起動するtest共通の仕組み。HSM entryの
/// asm stub、専用bss stack、`hart_start`呼び出しをまとめる。
#[cfg(all(
    target_arch = "riscv64",
    any(
        feature = "qemu-test-smp-boot",
        feature = "qemu-test-smp-timer",
        feature = "qemu-test-smp-ipi",
        feature = "qemu-test-smp-irq",
        feature = "qemu-test-smp-heap"
    )
))]
pub(crate) mod smp {
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// secondary hartの専用stack。HSM entryが`sp`をここへ切り替えるまで
    /// Rustのコードは走らせられないため、bssの領域をそのまま使い切る。
    /// `u128`要素で16 byte整列を担保する。
    const SECONDARY_STACK_LEN: usize = 16 * 1024;
    static mut SECONDARY_STACK: [u128; SECONDARY_STACK_LEN / 16] = [0; SECONDARY_STACK_LEN / 16];

    /// secondary hart側で走らせるRust関数へのentry。`start`が
    /// `hart_start`の前に書き、asm entryが読んでtail jumpする。
    static SECONDARY_MAIN: AtomicUsize = AtomicUsize::new(0);

    /// SBI HSM `hart_start`が呼ぶentry。`a0`=hart id、`a1`=opaqueで、
    /// opaqueにはboot側がstack topを渡す。`sp`を立ててから
    /// `SECONDARY_MAIN`へ登録された関数へ`a0`を保ったままjumpする。
    /// entryの最初に`stvec`をpark loopへ向け、stack未設定の区間の
    /// faultを無限loopで留める。
    #[unsafe(naked)]
    unsafe extern "C" fn secondary_entry() -> ! {
        core::arch::naked_asm!(
            "lla t0, 1f",
            "csrw stvec, t0",
            "mv sp, a1",
            "lla t0, {main_slot}",
            "ld t0, 0(t0)",
            "jr t0",
            "1: wfi",
            "j 1b",
            main_slot = sym SECONDARY_MAIN
        )
    }

    /// `-smp 2`でboot側でない方のhart id。OpenSBIはどちらのhartでもkernelを
    /// 起動し得るため、boot hartから決める。
    pub(crate) fn secondary_of(boot_hart: usize) -> usize {
        if boot_hart == 0 { 1 } else { 0 }
    }

    /// QEMU `virt`の`-smp 2`でboot側でないhartを起動し、`a0`=hart idを
    /// 保ったまま`main`へ入らせる。戻り値は起動したhart id。
    pub(crate) fn start(
        boot_hart: usize,
        main: extern "C" fn(usize) -> !,
    ) -> Result<usize, arch::riscv64::sbi::SbiError> {
        SECONDARY_MAIN.store(main as usize, Ordering::Relaxed);
        let secondary = secondary_of(boot_hart);
        // Safety: SECONDARY_STACKはこのtest専用の静的領域で、起動される
        // secondary hartだけがstackとして使う。参照は作らずraw pointerで
        // 渡す。
        let stack_top = (&raw mut SECONDARY_STACK)
            .cast::<u8>()
            .wrapping_add(SECONDARY_STACK_LEN) as usize;
        arch::riscv64::sbi::hart_start(secondary, secondary_entry as *const () as usize, stack_top)
            .map(|_| secondary)
    }
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-smp-boot"))]
pub(crate) mod smp_boot {
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::smp;
    use super::*;

    static SECONDARY_READY: AtomicBool = AtomicBool::new(false);
    static SECONDARY_HART: AtomicUsize = AtomicUsize::new(usize::MAX);

    /// secondary hartの起動確認だけを行い、以降はparkする。schedulerへの
    /// 参加はsmp-sched段階の仕事で、ここではS-modeへ自力到達した証拠を
    /// atomic flagとして残す。printはflagより先に済ませ、boot hartが
    /// 観測してshutdownする前にUARTへ確実に届くようにする（consoleの
    /// print lock経由なのでboot側の出力と混ざらない）。
    extern "C" fn secondary_main(hart_id: usize) -> ! {
        SECONDARY_HART.store(hart_id, Ordering::Relaxed);
        crate::println!("[MINIOS_TEST] smp-boot: secondary running hart={hart_id}");
        SECONDARY_READY.store(true, Ordering::Release);
        // `sie`が0なので`wfi`は何にも起こされない。spurious wakeupだけ吸収する。
        loop {
            // Safety: `wfi`は参照を持たない命令である。
            unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
        }
    }

    /// `-smp 2`環境でboot hartがSBI HSM経由でsecondary hartを起動し、
    /// secondaryがS-mode codeを実行したことをmarkerで観測する。
    pub(crate) fn run(boot_hart: usize) {
        let secondary = match smp::start(boot_hart, secondary_main) {
            Ok(secondary) => secondary,
            Err(error) => fatal_qemu_test(format_args!(
                "smp-boot: hart_start boot={boot_hart}: {error:?}"
            )),
        };
        let deadline = time::ticks() + 100;
        while !SECONDARY_READY.load(Ordering::Acquire) {
            if time::ticks() >= deadline {
                fatal_qemu_test(format_args!(
                    "smp-boot: secondary hart {secondary} did not start"
                ));
            }
        }
        if SECONDARY_HART.load(Ordering::Relaxed) != secondary {
            fatal_qemu_test(format_args!("smp-boot: wrong hart id"));
        }
        crate::println!("[MINIOS_TEST] smp-boot: secondary hart={secondary}");
        crate::println!("[MINIOS_TEST] smp-boot: ok");
        successful_qemu_test_shutdown()
    }
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-smp-timer"))]
pub(crate) mod smp_timer {
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::smp;
    use super::*;

    static TIMER_HIT: AtomicBool = AtomicBool::new(false);
    static SECONDARY_READY: AtomicBool = AtomicBool::new(false);
    static SECONDARY_HART: AtomicUsize = AtomicUsize::new(usize::MAX);

    /// secondary hart専用のtimer trap handler。割り込まれる側は`wfi`
    /// loopだけなのでregisterの保存を省略する。`stimecmp`は期限切れの
    /// まま`STIP`を出し続けるため、`sie.STIE`を降ろして再割り込みを
    /// 止めてから`stvec`をpark loopへ差し替えて`sret`する。
    #[unsafe(naked)]
    unsafe extern "C" fn timer_trap() -> ! {
        core::arch::naked_asm!(
            "lla t0, {hit}",
            "li t1, 1",
            "sb t1, 0(t0)",
            "li t1, 0x20",
            "csrc sie, t1",
            "lla t0, 1f",
            "csrw stvec, t0",
            "sret",
            "1: wfi",
            "j 1b",
            hit = sym TIMER_HIT
        )
    }

    /// secondary hartが自分の`stimecmp`経由のtimer割り込みを専用handlerで
    /// 受けることを確かめる。SBIのtimer設定はhartごとなので、これが通れば
    /// per-hartの割り込み配送とper-hartのtrap entryが動いた証拠になる。
    extern "C" fn secondary_main(hart_id: usize) -> ! {
        SECONDARY_HART.store(hart_id, Ordering::Relaxed);
        use arch::riscv64::csr;
        // Safety: 割り込まれるのは下の`wfi`loopだけで、registerを使い回さない。
        unsafe {
            csr::write_stvec(timer_trap as *const () as usize);
        }
        // 2 tick先にdeadlineをarmする。`stimecmp`はhartごとのCSRなので
        // このtimerはsecondary hartへだけ届く。
        let deadline = csr::read_time().wrapping_add(2 * time::CYCLES_PER_TICK);
        if let Err(error) = arch::riscv64::sbi::set_timer(deadline) {
            fatal_qemu_test(format_args!(
                "smp-timer: set_timer on hart {hart_id}: {error:?}"
            ));
        }
        // Safety: `stvec`とtimer deadlineを先に設定済み。STIE(5)とSIE(1)を
        // 立ててtimer割り込みを受ける。
        unsafe {
            csr::write_sie(csr::read_sie() | (1 << 5));
            csr::write_sstatus(csr::read_sstatus() | (1 << 1));
        }
        while !TIMER_HIT.load(Ordering::Acquire) {
            // Safety: STIE/SIEを立てた`wfi`なのでtimer割り込みが起こす。
            unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
        }
        crate::println!("[MINIOS_TEST] smp-timer: secondary running hart={hart_id}");
        SECONDARY_READY.store(true, Ordering::Release);
        loop {
            // Safety: `sie`はhandlerが0にしているので`wfi`は二度と起きない。
            unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
        }
    }

    /// `-smp 2`環境でsecondary hartが自分専用のtrap handlerでtimer
    /// 割り込みを受けることをdeadline内に観測する。
    pub(crate) fn run(boot_hart: usize) {
        let secondary = match smp::start(boot_hart, secondary_main) {
            Ok(secondary) => secondary,
            Err(error) => fatal_qemu_test(format_args!(
                "smp-timer: hart_start boot={boot_hart}: {error:?}"
            )),
        };
        let deadline = time::ticks() + 100;
        while !SECONDARY_READY.load(Ordering::Acquire) {
            if time::ticks() >= deadline {
                fatal_qemu_test(format_args!(
                    "smp-timer: secondary hart {secondary} did not fire (TIMER_HIT={})",
                    TIMER_HIT.load(Ordering::Relaxed)
                ));
            }
        }
        if SECONDARY_HART.load(Ordering::Relaxed) != secondary {
            fatal_qemu_test(format_args!("smp-timer: wrong hart id"));
        }
        crate::println!("[MINIOS_TEST] smp-timer: ok");
        successful_qemu_test_shutdown()
    }
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-smp-ipi"))]
pub(crate) mod smp_ipi {
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::smp;
    use super::*;

    static ARMED: AtomicBool = AtomicBool::new(false);
    static IPI_HIT: AtomicBool = AtomicBool::new(false);
    static SECONDARY_READY: AtomicBool = AtomicBool::new(false);
    static SECONDARY_HART: AtomicUsize = AtomicUsize::new(usize::MAX);

    /// secondary hart専用のsoftware割り込みhandler。IPIはhartごとの
    /// `sip.SSIP`をpendingにするだけなので、flagを立ててからpendingを
    /// クリアし、`sie.SSIE`を降ろして再割り込みを止め、`stvec`をpark
    /// loopへ差し替えて`sret`する。
    #[unsafe(naked)]
    unsafe extern "C" fn ipi_trap() -> ! {
        core::arch::naked_asm!(
            "lla t0, {hit}",
            "li t1, 1",
            "sb t1, 0(t0)",
            "csrci sip, 2",
            "li t1, 0x2",
            "csrc sie, t1",
            "lla t0, 1f",
            "csrw stvec, t0",
            "sret",
            "1: wfi",
            "j 1b",
            hit = sym IPI_HIT
        )
    }

    /// secondary hartがboot hartからのSBI IPIを専用handlerで受けることを
    /// 確かめる。SSIE/SIEを立ててから`ARMED`を公開し、boot hartはその後に
    /// `send_ipi`するため順序の穴はない。
    extern "C" fn secondary_main(hart_id: usize) -> ! {
        SECONDARY_HART.store(hart_id, Ordering::Relaxed);
        use arch::riscv64::csr;
        // Safety: 割り込まれるのは下の`wfi`loopだけで、registerを使い回さない。
        unsafe {
            csr::write_stvec(ipi_trap as *const () as usize);
            csr::write_sie(csr::read_sie() | (1 << 1));
            csr::write_sstatus(csr::read_sstatus() | (1 << 1));
        }
        ARMED.store(true, Ordering::Release);
        while !IPI_HIT.load(Ordering::Acquire) {
            // Safety: SSIE/SIEを立てた`wfi`なのでIPIが起こす。
            unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
        }
        crate::println!("[MINIOS_TEST] smp-ipi: secondary running hart={hart_id}");
        SECONDARY_READY.store(true, Ordering::Release);
        loop {
            // Safety: `sie`はhandlerが0にしているので`wfi`は二度と起きない。
            unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
        }
    }

    /// `-smp 2`環境でboot hartがSBI IPI経由のsupervisor software割り込みを
    /// secondary hartへ届け、secondaryのhandlerが`sip.SSIP`をクリアして
    /// 復帰することをdeadline内に観測する。
    pub(crate) fn run(boot_hart: usize) {
        let secondary = match smp::start(boot_hart, secondary_main) {
            Ok(secondary) => secondary,
            Err(error) => fatal_qemu_test(format_args!(
                "smp-ipi: hart_start boot={boot_hart}: {error:?}"
            )),
        };
        let deadline = time::ticks() + 100;
        while !ARMED.load(Ordering::Acquire) {
            if time::ticks() >= deadline {
                fatal_qemu_test(format_args!(
                    "smp-ipi: secondary hart {secondary} did not arm"
                ));
            }
        }
        if let Err(error) = arch::riscv64::sbi::send_ipi(1 << secondary, 0) {
            fatal_qemu_test(format_args!(
                "smp-ipi: send_ipi secondary={secondary}: {error:?}"
            ));
        }
        let deadline = time::ticks() + 100;
        while !SECONDARY_READY.load(Ordering::Acquire) {
            if time::ticks() >= deadline {
                fatal_qemu_test(format_args!(
                    "smp-ipi: secondary hart {secondary} did not fire (IPI_HIT={})",
                    IPI_HIT.load(Ordering::Relaxed)
                ));
            }
        }
        if SECONDARY_HART.load(Ordering::Relaxed) != secondary {
            fatal_qemu_test(format_args!("smp-ipi: wrong hart id"));
        }
        crate::println!("[MINIOS_TEST] smp-ipi: ok");
        successful_qemu_test_shutdown()
    }
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-smp-irq"))]
pub(crate) mod smp_irq {
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

    use minios_kernel::fdt::MachineSpec;

    use super::smp;
    use super::*;

    const SIE_SEIE: usize = 1 << 9;
    const SIP_SEIP: usize = 1 << 9;

    /// boot hartが`hart_start`の前に書く受け取り設定。`CONTEXT`をRelease
    /// storeで最後に公開し、secondaryはそれをAcquireで読んでから残りを読む。
    static CONTEXT: AtomicUsize = AtomicUsize::new(usize::MAX);
    static RTC_BASE: AtomicUsize = AtomicUsize::new(0);
    static RTC_IRQ: AtomicU32 = AtomicU32::new(0);
    /// secondaryがclaimしたsource番号。
    static CLAIMED: AtomicU32 = AtomicU32::new(0);
    static DONE: AtomicBool = AtomicBool::new(false);

    /// secondary hartが自分のS-mode contextだけにRTC sourceを開き、alarmを
    /// 過去の時刻で発火させて、自分の`sip.SEIP`が立つのを待つ。`sstatus.SIE`は
    /// 0のままなのでtrapには入らず、`sie.SEIE`の割り込みがpendingになると
    /// `wfi`が戻る。contextを取り違えると割り込みは別hartへ届き、このhartの
    /// `SEIP`は立たない。secondaryはbare mode（satp=0）で動くため、boot hartが
    /// mapしないRTCのregisterにも直接触れる。
    extern "C" fn secondary_main(hart_id: usize) -> ! {
        use arch::riscv64::csr;

        let context = drivers::plic::Context::new(CONTEXT.load(Ordering::Acquire));
        let rtc = RTC_BASE.load(Ordering::Relaxed);
        context.open();
        context.enable(RTC_IRQ.load(Ordering::Relaxed));
        // Safety: `sstatus.SIE`は0のまま`SEIE`だけを立てる。trapは起きず、
        // `wfi`の起床条件が増えるだけである。
        unsafe { csr::write_sie(csr::read_sie() | SIE_SEIE) };
        // Safety: `rtc`はFDTが報告したGoldfish RTCのMMIO baseで、このhartは
        // bare modeなので物理addressのまま書ける。
        unsafe { drivers::goldfish_rtc::raise_alarm_now(rtc) };
        while csr::read_sip() & SIP_SEIP == 0 {
            // Safety: `SEIE`を立てた`wfi`なので、external割り込みのpendingで戻る。
            unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
        }
        let source = context.claim();
        // Safety: 上と同じRTC registerである。level割り込みなので、lineを
        // 下げてからcompleteしないと同じsourceが再びpendingになる。
        unsafe { drivers::goldfish_rtc::clear_alarm_interrupt(rtc) };
        if source != 0 {
            context.complete(source);
        }
        // Safety: 立てた`SEIE`を降ろし、park中の`wfi`を起こさないようにする。
        unsafe { csr::write_sie(csr::read_sie() & !SIE_SEIE) };
        crate::println!(
            "[MINIOS_TEST] smp-irq: secondary claimed source={source} hart={hart_id} context={}",
            context.index()
        );
        CLAIMED.store(source, Ordering::Relaxed);
        DONE.store(true, Ordering::Release);
        loop {
            // Safety: `sie`の割り込みは全て降ろしてあり、`wfi`は参照を持たない。
            unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
        }
    }

    /// `-smp 2`環境で、secondary hartがFDTの`interrupts-extended`から引いた
    /// 自分のS-mode contextでPLIC割り込み（Goldfish RTCのalarm）をclaimする
    /// ことをdeadline内に観測する。どちらのhartでbootしても、boot hartとは
    /// 別のcontextを使うことも確かめる。
    pub(crate) fn run(boot_hart: usize, machine: &MachineSpec) {
        let secondary = smp::secondary_of(boot_hart);
        if machine.rtc_base == 0 || machine.rtc_irq == 0 {
            fatal_qemu_test(format_args!(
                "smp-irq: no goldfish RTC interrupt in the FDT"
            ));
        }
        let (Some(boot_context), Some(context)) = (
            machine.plic_s_context(boot_hart),
            machine.plic_s_context(secondary),
        ) else {
            fatal_qemu_test(format_args!(
                "smp-irq: no S-mode PLIC context for hart {boot_hart} or {secondary}"
            ));
        };
        if boot_context == context {
            fatal_qemu_test(format_args!(
                "smp-irq: harts {boot_hart} and {secondary} share PLIC context {context}"
            ));
        }
        RTC_BASE.store(machine.rtc_base, Ordering::Relaxed);
        RTC_IRQ.store(machine.rtc_irq, Ordering::Relaxed);
        CONTEXT.store(context, Ordering::Release);
        if let Err(error) = smp::start(boot_hart, secondary_main) {
            fatal_qemu_test(format_args!(
                "smp-irq: hart_start boot={boot_hart}: {error:?}"
            ));
        }
        let deadline = time::ticks() + 100;
        while !DONE.load(Ordering::Acquire) {
            if time::ticks() >= deadline {
                fatal_qemu_test(format_args!(
                    "smp-irq: hart {secondary} saw no interrupt on context {context} (pending={})",
                    drivers::plic::is_pending(machine.rtc_irq)
                ));
            }
        }
        let claimed = CLAIMED.load(Ordering::Relaxed);
        if claimed != machine.rtc_irq {
            fatal_qemu_test(format_args!(
                "smp-irq: hart {secondary} claimed source {claimed}, expected {}",
                machine.rtc_irq
            ));
        }
        crate::println!(
            "[MINIOS_TEST] smp-irq: boot hart={boot_hart} context={boot_context} secondary hart={secondary} context={context}"
        );
        crate::println!("[MINIOS_TEST] smp-irq: ok");
        successful_qemu_test_shutdown()
    }
}

#[cfg(all(target_arch = "riscv64", feature = "qemu-test-smp-heap"))]
pub(crate) mod smp_heap {
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::smp;
    use super::*;

    /// 各hartがroundごとに同時に抱える割り当ての数と、roundの数。
    const LIVE: usize = 48;
    const ROUNDS: usize = 64;
    /// この間隔のroundで初期領域より大きい割り当てを挟む。heapはframe pool
    /// から成長し、解放後に成長分を返すので、その経路も他hartの割り当てと
    /// 競合させる。
    const GROWTH_EVERY: usize = 16;
    /// secondaryの結果。完了前は`PENDING`、成功は`PASSED`、それ以外は
    /// 壊れた割り当てを見つけたround。
    const PENDING: usize = usize::MAX;
    const PASSED: usize = usize::MAX - 1;

    static READY: AtomicBool = AtomicBool::new(false);
    static GO: AtomicBool = AtomicBool::new(false);
    static RESULT: AtomicUsize = AtomicUsize::new(PENDING);

    /// 割り当ての中身。hartごとに必ず違う値になるので、二つのhartの
    /// 割り当てが重なると、片方の書き込みが他方の検査で見つかる。
    fn pattern(hart: usize, round: usize, index: usize) -> u8 {
        (hart.wrapping_mul(131) ^ round.wrapping_mul(17) ^ index.wrapping_mul(7)) as u8
    }

    /// 割り当ての大きさ。16 byteから1 KiB弱までを散らし、分割と併合を起こす。
    fn size(hart: usize, round: usize, index: usize) -> usize {
        16 + (round * 37 + index * 101 + hart * 53) % 1000
    }

    fn filled(hart: usize, round: usize, index: usize) -> Box<[u8]> {
        alloc::vec![pattern(hart, round, index); size(hart, round, index)].into_boxed_slice()
    }

    fn intact(block: &[u8], hart: usize, round: usize, index: usize) -> bool {
        let expected = pattern(hart, round, index);
        block.len() == size(hart, round, index) && block.iter().all(|byte| *byte == expected)
    }

    /// 一つのhartの負荷。各roundで`LIVE`個の割り当てを抱えて中身を確かめ、
    /// 奇数番を別の大きさで取り直して（古い方は解放される）もう一度確かめ、
    /// 全て解放する。壊れた割り当てを見つけたroundを`Err`で返す。
    fn workload(hart: usize) -> Result<(), usize> {
        for round in 0..ROUNDS {
            let mut live: Vec<Box<[u8]>> =
                (0..LIVE).map(|index| filled(hart, round, index)).collect();
            let large = (round % GROWTH_EVERY == 0)
                .then(|| alloc::vec![pattern(hart, round, LIVE); KERNEL_HEAP_LEN + PAGE_SIZE]);
            if !live
                .iter()
                .enumerate()
                .all(|(index, block)| intact(block, hart, round, index))
            {
                return Err(round);
            }
            let renewed = round + ROUNDS;
            for index in (1..LIVE).step_by(2) {
                live[index] = filled(hart, renewed, index);
            }
            let intact_live = live.iter().enumerate().all(|(index, block)| {
                let generation = if index % 2 == 1 { renewed } else { round };
                intact(block, hart, generation, index)
            });
            let intact_large = large.as_ref().is_none_or(|large| {
                let expected = pattern(hart, round, LIVE);
                large.iter().all(|byte| *byte == expected)
            });
            if !intact_live || !intact_large {
                return Err(round);
            }
        }
        Ok(())
    }

    /// secondary hartはboot hartの合図を待ってから同じ負荷を走らせ、
    /// 結果を`RESULT`へ残してparkする。bare mode（satp=0）で動くが、heapと
    /// frame poolはboot hartの恒等mapと同じ物理addressにある。
    extern "C" fn secondary_main(hart_id: usize) -> ! {
        READY.store(true, Ordering::Release);
        while !GO.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
        let result = match workload(hart_id) {
            Ok(()) => PASSED,
            Err(round) => round,
        };
        RESULT.store(result, Ordering::Release);
        loop {
            // Safety: `sie`は0のままで、`wfi`は参照を持たない。
            unsafe { core::arch::asm!("wfi", options(nomem, nostack)) };
        }
    }

    /// `-smp 2`環境で、二つのhartが同時にkernel heapへ割り当てと解放を重ね、
    /// どの割り当ても他と重ならずに中身を保つことを確かめる。最後にheapの
    /// 割り当て量と大きさ、frame poolの占有が開始前へ戻ることも確かめる。
    pub(crate) fn run(boot_hart: usize) {
        let baseline = KERNEL_HEAP.stats();
        let frames_before = GlobalFrames.stats();
        let secondary = match smp::start(boot_hart, secondary_main) {
            Ok(secondary) => secondary,
            Err(error) => fatal_qemu_test(format_args!(
                "smp-heap: hart_start boot={boot_hart}: {error:?}"
            )),
        };
        let deadline = time::ticks() + 100;
        while !READY.load(Ordering::Acquire) {
            if time::ticks() >= deadline {
                fatal_qemu_test(format_args!("smp-heap: hart {secondary} did not start"));
            }
        }
        GO.store(true, Ordering::Release);
        if let Err(round) = workload(boot_hart) {
            fatal_qemu_test(format_args!(
                "smp-heap: hart {boot_hart} found a corrupted block in round {round}"
            ));
        }
        let deadline = time::ticks() + 500;
        let result = loop {
            match RESULT.load(Ordering::Acquire) {
                PENDING if time::ticks() >= deadline => {
                    fatal_qemu_test(format_args!("smp-heap: hart {secondary} did not finish"))
                }
                PENDING => core::hint::spin_loop(),
                result => break result,
            }
        };
        if result != PASSED {
            fatal_qemu_test(format_args!(
                "smp-heap: hart {secondary} found a corrupted block in round {result}"
            ));
        }
        let stats = KERNEL_HEAP.stats();
        let frames = GlobalFrames.stats();
        if stats.allocated != baseline.allocated
            || stats.total != baseline.total
            || frames.allocated != frames_before.allocated
        {
            fatal_qemu_test(format_args!(
                "smp-heap: heap did not return to its baseline: before={baseline:?} after={stats:?} frames={frames:?}"
            ));
        }
        crate::println!(
            "[MINIOS_TEST] smp-heap: boot hart={boot_hart} secondary hart={secondary} rounds={ROUNDS} live={LIVE}"
        );
        crate::println!("[MINIOS_TEST] smp-heap: ok");
        successful_qemu_test_shutdown()
    }
}
