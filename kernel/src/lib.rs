#![no_std]

//! MiniOSのうち、ホストでテストできる純粋なロジックを置くクレートです。
//!
//! RISC-V固有の起動、CSR、SBI、MMIOは`main.rs`以下で
//! `target_arch = "riscv64"`に限定し、ホスト上のライブラリーテストから分離します。

// ホストテストでは、純粋なトラップ原因の解読を`arch::riscv64`から検証する。
// RISC-Vバイナリー側は`main.rs`の`arch`を使い、起動シンボルの二重定義を避ける。
// heap-backedの所有権台帳が`Vec`を使う。global allocatorは最終binary
// (RV64: main.rsのKernelHeap、host test: std) が供給する。
// RV32 lib buildは対象外（vm/user/processをコンパイルしない）。
#[cfg(not(target_arch = "riscv32"))]
extern crate alloc;
// `SpinLock`の排他検証だけstdのthreadを使う。
#[cfg(test)]
extern crate std;

// RV32ターゲット追加後は`not(riscv64)`がRV32のlibビルドにも一致してしまうため、
// ホストテスト用モジュールは`test`に限定する。RISC-Vのlib側には置かない。
#[cfg(test)]
pub mod arch;
#[cfg(not(target_arch = "riscv32"))]
pub mod boot_payload;
// guest契約の定数 (USER_START等) をxtaskのhost検査からも参照できるように、
// RV32 lib build以外は常時compileする。中身は純粋な検証logicである。
#[cfg(not(target_arch = "riscv32"))]
pub mod elf;
// FDTパーサーはu64アドレス前提のためRV32のlibビルドから外す。
// NEORV32実機経路にはDTBが存在しない。ホストテストでは検証を続ける。
#[cfg(not(target_arch = "riscv32"))]
pub mod fdt;
// `frame.rs`のビットマップとID採番はu64前提のため、RV32のlibビルドから外す。
// RV32用アロケーターは幅汎化と合わせて別途対応する。ホストテストでは検証を続ける。
#[cfg(not(target_arch = "riscv32"))]
pub mod memory;
// codecとdriverはalloc非依存の純粋な実装であり、全targetでcompileする。
// NEORV32実機にvirtio-mmioはないが、lib側のhost検証を共用するためRV32
// buildからも外さない。heap-backedの`net/stack`だけはmod.rs側でRV32を
// 除いている。
pub mod net;
// pipe bufferはfd tableとprocess tableへ統合されるためprocessと同じく
// RV32から外す。
#[cfg(not(target_arch = "riscv32"))]
pub mod pipe;
// cwdとpathの連結はprocess単位の機能なのでprocessと同じくRV32から外す。
#[cfg(not(target_arch = "riscv32"))]
pub mod path;
// ELF/vm/userに依存するprocess tableはu64アドレス前提のためRV32から外す。
// RV32シェルにはprocess実行経路がない。ホストテストでは検証を続ける。
#[cfg(not(target_arch = "riscv32"))]
pub mod process;
pub mod sbi;
// spinlockはatomic前提のため、NEORV32向けのrv32im (atomic無し) から外す。
// RV32実機はsingle-hartでありmulti-hart経路はRV64の仕事である。
#[cfg(test)]
pub mod shell;
#[cfg(not(target_arch = "riscv32"))]
pub mod spin;
// storageは全targetでcompileする: fat32/sd/virtio_blkはalloc非依存の
// 純粋なtransport/parserであり、xtaskのhost側image検証もこの実装を再利用する。
pub mod storage;
#[cfg(test)]
pub mod time;
#[cfg(not(target_arch = "riscv32"))]
pub mod user;
// virtio-mmioのregister/queue共通部はstorage::virtio_blkとnet::virtio_netが
// 共有する純粋な定数・traitである。
pub mod virtio;
#[cfg(not(target_arch = "riscv32"))]
pub mod vm;

#[cfg(test)]
mod tests {
    use super::memory;
    use super::sbi::{SbiError, SbiRet};

    #[test]
    fn managed_memory_stops_before_the_boot_payload_window() {
        assert_eq!(memory::PHYSICAL_MEMORY_END, 0x8780_0000);
        assert_eq!(memory::BOOT_PAYLOAD_START, memory::PHYSICAL_MEMORY_END);
        assert_eq!(memory::BOOT_PAYLOAD_END, 0x87e0_0000);
        assert_eq!(memory::FDT_RESERVED_START, memory::BOOT_PAYLOAD_END);
        assert_eq!(memory::FDT_RESERVED_END, 0x8800_0000);
    }

    // Catches the initial heap drifting from the documented layout: the
    // guide and the memory map promise 1 MiB at 0x8770_0000..0x8780_0000
    // under QEMU virt -m 128M, as a whole number of frames.
    #[test]
    fn the_initial_heap_is_the_documented_mebibyte_below_managed_memory() {
        assert_eq!(memory::KERNEL_HEAP_LEN, 0x10_0000);
        assert_eq!(
            memory::PHYSICAL_MEMORY_END - memory::KERNEL_HEAP_LEN,
            0x8770_0000
        );
        assert!(memory::KERNEL_HEAP_LEN.is_multiple_of(memory::frame::PAGE_SIZE));
    }

    #[test]
    fn kernel_sections_require_page_aligned_non_overlapping_ranges() {
        let sections = memory::KernelSections::new(
            0x8020_0000..0x8020_2000,
            0x8020_2000..0x8020_3000,
            0x8020_3000..0x8020_5000,
            0x8020_5000..0x8021_5000,
            0x8021_5000,
        )
        .unwrap();

        assert_eq!(sections.kernel_end(), 0x8021_5000);
    }

    #[test]
    fn kernel_sections_reject_unaligned_ranges() {
        assert!(matches!(
            memory::KernelSections::new(
                0x8020_0001..0x8020_2000,
                0x8020_2000..0x8020_3000,
                0x8020_3000..0x8020_5000,
                0x8020_5000..0x8021_5000,
                0x8021_5000,
            ),
            Err(memory::LayoutError::Unaligned)
        ));
    }

    #[test]
    fn kernel_sections_reject_empty_ranges() {
        assert!(matches!(
            memory::KernelSections::new(
                0x8020_0000..0x8020_0000,
                0x8020_2000..0x8020_3000,
                0x8020_3000..0x8020_5000,
                0x8020_5000..0x8021_5000,
                0x8021_5000,
            ),
            Err(memory::LayoutError::Empty)
        ));
    }

    #[test]
    fn kernel_sections_reject_overlapping_ranges() {
        assert!(matches!(
            memory::KernelSections::new(
                0x8020_0000..0x8020_2000,
                0x8020_1000..0x8020_3000,
                0x8020_3000..0x8020_5000,
                0x8020_5000..0x8021_5000,
                0x8021_5000,
            ),
            Err(memory::LayoutError::Overlap)
        ));
    }

    #[test]
    fn kernel_sections_require_boot_stack_to_end_at_kernel_end() {
        assert!(matches!(
            memory::KernelSections::new(
                0x8020_0000..0x8020_2000,
                0x8020_2000..0x8020_3000,
                0x8020_3000..0x8020_5000,
                0x8020_5000..0x8021_5000,
                0x8021_6000,
            ),
            Err(memory::LayoutError::EndMismatch)
        ));
    }

    #[test]
    fn sbi_return_value_is_available_on_success() {
        assert_eq!(
            SbiRet {
                error: 0,
                value: 42,
            }
            .into_result(),
            Ok(42)
        );
    }

    #[test]
    fn sbi_error_is_preserved_on_failure() {
        assert_eq!(
            SbiRet {
                error: -2,
                value: 42,
            }
            .into_result(),
            Err(SbiError(-2))
        );
    }
}
