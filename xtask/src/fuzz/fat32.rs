//! FAT32の読み出し経路のfuzz harness。
//!
//! 入力をそのままvolume imageとして読ませ、mountから読み出しまでを試す。
//! volumeを書き換える経路は`fat32_write`が受け持つ。

use minios_kernel::storage::SectorReader;
use minios_kernel::storage::fat32::Fat32;

/// fuzz入力をそのままvolume imageとして読ませるsector backend。
/// 512 byteに満たない末尾や存在しないlbaはMissingSectorとして報告する。
struct SliceReader<'a> {
    bytes: &'a [u8],
}

impl SectorReader for SliceReader<'_> {
    type Error = ();

    fn read_sector(&mut self, lba: u32, destination: &mut [u8; 512]) -> Result<(), Self::Error> {
        let start = (lba as usize).checked_mul(512).ok_or(())?;
        let end = start.checked_add(512).ok_or(())?;
        destination.copy_from_slice(self.bytes.get(start..end).ok_or(())?);
        Ok(())
    }
}

/// mount、root走査、root fileの読み出しまでを一連で試す。mountが通った
/// imageだけがFAT走査とdir entryのparserを踏むため、単にparse失敗を
/// 重ねるより深い経路を検査できる。
pub(super) fn execute(bytes: &[u8]) {
    let mut fs = match Fat32::mount(SliceReader { bytes }) {
        Ok(fs) => fs,
        Err(_) => return,
    };
    let mut names = std::vec::Vec::new();
    let _ = fs.for_each_root_entry(|entry| {
        if names.len() < 16 {
            names.push(entry.name().to_owned());
        }
    });
    for name in names {
        let _ = fs.read_root_file(&name, |_| {});
    }
}

/// `fat32` targetの組み込みseed。
pub(super) fn builtin_seeds() -> Vec<Vec<u8>> {
    vec![image_seed()]
}

/// BPBが矛盾しない最小のFAT32 image。boot+FAT+root dirの3 sectorで、
/// mountからroot走査まで到達する。実際のcluster数要件(65,525)を満たす
/// volume sizeをBPBに宣言する。
fn image_seed() -> Vec<u8> {
    let mut boot = [0u8; 512];
    boot[0..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
    boot[3..11].copy_from_slice(b"MSWIN4.1");
    boot[11..13].copy_from_slice(&512u16.to_le_bytes());
    boot[13] = 1;
    boot[14..16].copy_from_slice(&32u16.to_le_bytes());
    boot[16] = 1;
    boot[21] = 0xf8;
    boot[32..36].copy_from_slice(&66_000u32.to_le_bytes());
    boot[36..40].copy_from_slice(&1u32.to_le_bytes());
    boot[44..48].copy_from_slice(&2u32.to_le_bytes());
    boot[48..50].copy_from_slice(&1u16.to_le_bytes());
    boot[50..52].copy_from_slice(&6u16.to_le_bytes());
    boot[510..512].copy_from_slice(&[0x55, 0xaa]);

    let mut fat = [0u8; 512];
    fat[0..4].copy_from_slice(&0x0fff_fff8u32.to_le_bytes());
    fat[4..8].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
    fat[8..12].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());

    let mut image = Vec::with_capacity(512 * 34);
    image.extend_from_slice(&boot);
    image.extend_from_slice(&[0; 512 * 31]);
    image.extend_from_slice(&fat);
    image.extend_from_slice(&[0; 512]);
    image
}
