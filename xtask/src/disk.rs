//! QEMU virtio-blk検査用の決定的なFAT32 disk image生成。
//!
//! kernel側`storage::fat32`が要求するgeometry制約
//! (`bytes_per_sector=512`、`data_cluster_count >= 65525`等) を満たす
//! superfloppy (パーティション無し) imageを組み立てる。
//! root directoryには`HELLO.TXT`（内容は[`HELLO_TXT`]）、`DOCS`、LFN名のfileを置き、
//! 検査によっては`BIN` directoryも足す。`DOCS`には`NOTE.TXT`と、guestの
//! process検査が起動する最小ELF（`CHILD.ELF`・`FDCHILD.ELF`・`PIPECH.ELF`）を置く。
//! 検査が渡す追加fileは`DOCS`か`BIN`の下へ並べる。cluster配置は[`image_bytes`]を参照。
//!
//! imageはsparse fileとして書き出す: 総サイズ約34 MiBだが、実際に書くのは
//! boot sector・FSInfo・FAT 2面・directory・file dataのうち0以外を含むsector
//! だけである。
//!
//! QEMU検査は使い終えたimageを[`fsck`]（dosfstoolsの`fsck.fat -n`）で確かめる。
//! kernelがvirtio-blk越しに書いたFAT32の構造を、kernelとは別の実装で照合する。

use std::ffi::OsStr;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// QEMU検査で`run_virtio_test`が照合する`HELLO.TXT`の内容。
pub const HELLO_TXT: &[u8] = b"hello from virtio\n";

/// `DOCS`subdirectory内の`NOTE.TXT`の内容。shellの`cat DOCS/NOTE.TXT`が
/// path解決とsubdirectory読み出しをend-to-endで検査する。
pub const NOTE_TXT: &[u8] = b"note inside docs\n";

/// rootの`Long File Name.txt`（8.3 alias `LONGFI~1.TXT`）の内容。
/// `ls`の長い名前表示と`cat`のLFN解決を検査する。
pub const LFN_TXT: &[u8] = b"long file contents\n";

/// user shellのdiskへ`DOCS/LINES.TXT`として置く`line 001`から`line 100`までの
/// 100行（900 byte）。2 clusterにまたがる。pipeの容量（256 byte）と、`head`が
/// 1回のreadでpipeから受け取れる量（同じく256 byte）の和より長いため、
/// `cat DOCS/LINES.TXT | head -n 2`の`cat`は書き終える前に必ず`EPIPE`を受け取る。
pub fn lines_txt() -> Vec<u8> {
    (1..=100)
        .flat_map(|line| format!("line {line:03}\n").into_bytes())
        .collect()
}

/// user shellのdiskへ`DOCS/DEMO.SH`として置くscript。`sh DOCS/DEMO.SH`で
/// 1行ずつ実行され、comment、pipeline、`||`、`exit`を通る。`exit 3`の後ろの
/// 行は実行されない。
pub const DEMO_SH: &[u8] = b"# MiniOS user shell script\n\
echo script start\n\
cat HELLO.TXT | wc # a comment after a command\n\
false || echo recovered\n\
exit 3\n\
echo not reached\n";

const SECTOR: usize = 512;
/// fixtureのentryが持つFATの日付（1980-01-01）。年は1980年からの7 bit、
/// 月は4 bit、日は5 bitで、`(0 << 9) | (1 << 5) | 1`である。
const FIXTURE_FAT_DATE: u16 = (1 << 5) | 1;
const SECTORS_PER_CLUSTER: u8 = 1;
const RESERVED_SECTORS: u16 = 32;
const FAT_COUNT: u8 = 2;
const ROOT_CLUSTER: u32 = 2;
const FILE_CLUSTER: u32 = 3;
const DOCS_CLUSTER: u32 = 4;
const NOTE_CLUSTER: u32 = 5;
const LFN_CLUSTER: u32 = 6;
const CHILD_CLUSTER: u32 = 7;
const FDCHILD_CLUSTER: u32 = 8;
const PIPECH_CLUSTER: u32 = 9;
/// 追加file（`image_bytes`の`files`）を置き始めるcluster。`BIN`
/// directoryが要ればその1 clusterを先に取り、各fileは連続clusterの
/// chainで順に置く。
const EXTRA_FIRST_CLUSTER: u32 = 10;
/// directory 1 cluster分のrecord数。
const DIR_RECORDS: usize = SECTOR / 32;

/// `DOCS/CHILD.ELF`のfile長。guestの`spawn`検査が起動する最小ELF64で、
/// ELF header + program header + code + messageをfile offset 0から
/// mapする単一segmentへ詰めている。
const CHILD_ELF_LEN: usize = 0xcc;

/// guestの`spawn`検査用の最小ELF64 executable。entry (0x0010_0080) から
/// `write(1, "spawn-child\n", 12)` → `getpid` → `exit(pid + 41)` = 42を
/// 行う。segmentはfile offset 0をそのままvaddr `0x0010_0000`へmapし、
/// header自身もcode pageへ載るが実行はentry以降だけなので問題ない。
fn child_elf() -> [u8; CHILD_ELF_LEN] {
    const CODE: [u32; 11] = [
        0x0010_0513, // addi a0, x0, 1     ; fd = STDOUT
        0x0010_05b7, // lui  a1, 0x100     ; a1 = 0x0010_0000
        0x0c05_8593, // addi a1, a1, 0xc0  ; a1 = message
        0x00c0_0613, // addi a2, x0, 12    ; len
        0x0010_0893, // addi a7, x0, 1     ; Write
        0x0000_0073, // ecall
        0x00f0_0893, // addi a7, x0, 15    ; Getpid
        0x0000_0073, // ecall              ; a0 = pid (=1)
        0x0295_0513, // addi a0, a0, 41    ; a0 = 42
        0x0020_0893, // addi a7, x0, 2     ; Exit
        0x0000_0073, // ecall
    ];
    let mut bytes = [0u8; CHILD_ELF_LEN];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2; // ELFCLASS64
    bytes[5] = 1; // little-endian
    bytes[6] = 1; // ident version
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    bytes[18..20].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes()); // version
    bytes[24..32].copy_from_slice(&0x0010_0080u64.to_le_bytes()); // entry
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes()); // phoff
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes()); // ehsize
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes()); // phentsize
    bytes[56..58].copy_from_slice(&1u16.to_le_bytes()); // phnum

    // program header: PT_LOAD, R+X, file offset 0 → vaddr 0x0010_0000。
    bytes[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    bytes[68..72].copy_from_slice(&5u32.to_le_bytes()); // PF_R|PF_X
    // offset=0, paddr=0はzeroのまま。
    bytes[80..88].copy_from_slice(&0x0010_0000u64.to_le_bytes()); // vaddr
    bytes[96..104].copy_from_slice(&(CHILD_ELF_LEN as u64).to_le_bytes()); // filesz
    bytes[104..112].copy_from_slice(&(CHILD_ELF_LEN as u64).to_le_bytes()); // memsz
    bytes[112..120].copy_from_slice(&0x1000u64.to_le_bytes()); // align

    for (index, instruction) in CODE.iter().enumerate() {
        let start = 0x80 + index * 4;
        bytes[start..start + 4].copy_from_slice(&instruction.to_le_bytes());
    }
    bytes[0xc0..0xcc].copy_from_slice(b"spawn-child\n");
    bytes
}

/// `DOCS/FDCHILD.ELF`のfile長。guestのfd継承検査が起動する最小ELF64。
const FDCHILD_ELF_LEN: usize = 0xc8;

/// guestのfd継承検査用の最小ELF64 executable。entry (0x0010_0080) から
/// `read(3, sp-64, 13)` → 13 byte読めたら`write(1, sp-64, 13)` → `exit(42)`
/// を行い、読み取り失敗なら`exit(70)`で落ちる。parentが`lseek`で進めた
/// offsetをsnapshotで引き継ぐため、継承が効いていればfd 3から
/// `" inside docs\n"`（offset 4以降の13 byte）が読める。
/// bufferはR+X segmentでは書けないためuser stack上に取る。
fn fdchild_elf() -> [u8; FDCHILD_ELF_LEN] {
    const CODE: [u32; 18] = [
        0x0030_0513, // addi a0, x0, 3     ; fd = 3 (inherited)
        0xfc01_0593, // addi a1, sp, -64   ; buf = sp - 64
        0x00d0_0613, // addi a2, x0, 13    ; len
        0x0030_0893, // addi a7, x0, 3     ; Read
        0x0000_0073, // ecall
        0x00d0_0293, // addi t0, x0, 13    ; expect 13 bytes
        0x0255_1263, // bne  a0, t0, fail  ; → exit(70)
        0x0010_0513, // addi a0, x0, 1     ; fd = STDOUT
        0xfc01_0593, // addi a1, sp, -64   ; buf
        0x00d0_0613, // addi a2, x0, 13    ; len
        0x0010_0893, // addi a7, x0, 1     ; Write
        0x0000_0073, // ecall
        0x02a0_0513, // addi a0, x0, 42
        0x0020_0893, // addi a7, x0, 2     ; Exit
        0x0000_0073, // ecall
        0x0460_0513, // fail: addi a0, x0, 70
        0x0020_0893, // addi a7, x0, 2     ; Exit
        0x0000_0073, // ecall
    ];
    let mut bytes = [0u8; FDCHILD_ELF_LEN];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2; // ELFCLASS64
    bytes[5] = 1; // little-endian
    bytes[6] = 1; // ident version
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    bytes[18..20].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes()); // version
    bytes[24..32].copy_from_slice(&0x0010_0080u64.to_le_bytes()); // entry
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes()); // phoff
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes()); // ehsize
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes()); // phentsize
    bytes[56..58].copy_from_slice(&1u16.to_le_bytes()); // phnum

    // program header: PT_LOAD, R+X, file offset 0 → vaddr 0x0010_0000。
    bytes[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    bytes[68..72].copy_from_slice(&5u32.to_le_bytes()); // PF_R|PF_X
    // offset=0, paddr=0はzeroのまま。
    bytes[80..88].copy_from_slice(&0x0010_0000u64.to_le_bytes()); // vaddr
    bytes[96..104].copy_from_slice(&(FDCHILD_ELF_LEN as u64).to_le_bytes()); // filesz
    bytes[104..112].copy_from_slice(&(FDCHILD_ELF_LEN as u64).to_le_bytes()); // memsz
    bytes[112..120].copy_from_slice(&0x1000u64.to_le_bytes()); // align

    for (index, instruction) in CODE.iter().enumerate() {
        let start = 0x80 + index * 4;
        bytes[start..start + 4].copy_from_slice(&instruction.to_le_bytes());
    }
    bytes
}

/// `DOCS/PIPECH.ELF`のfile長。guestのpipe検査が起動する最小ELF64。
const PIPECH_ELF_LEN: usize = 0xc8;

/// guestのpipe検査用の最小ELF64 executable。entry (0x0010_0080) から
/// `read(3, sp-64, 64)`を行い、pipeはpartial readで`"pipe-bytes\n"`の
/// 11 byteを返すため、読めたら`write(1, sp-64, 11)` → `exit(42)`、
/// 失敗なら`exit(70)`で落ちる。parentがcloseするまでbuffer内のbyteは
/// 読み切れる限り返る（pipeはEOFまでpartialを返す）。
/// bufferはR+X segmentでは書けないためuser stack上に取る。
fn pipech_elf() -> [u8; PIPECH_ELF_LEN] {
    const CODE: [u32; 18] = [
        0x0030_0513, // addi a0, x0, 3     ; fd = 3 (inherited read end)
        0xfc01_0593, // addi a1, sp, -64   ; buf = sp - 64
        0x0400_0613, // addi a2, x0, 64    ; len
        0x0030_0893, // addi a7, x0, 3     ; Read
        0x0000_0073, // ecall
        0x00b0_0293, // addi t0, x0, 11    ; expect 11 bytes
        0x0255_1263, // bne  a0, t0, fail  ; → exit(70)
        0x0010_0513, // addi a0, x0, 1     ; fd = STDOUT
        0xfc01_0593, // addi a1, sp, -64   ; buf
        0x00b0_0613, // addi a2, x0, 11    ; len
        0x0010_0893, // addi a7, x0, 1     ; Write
        0x0000_0073, // ecall
        0x02a0_0513, // addi a0, x0, 42
        0x0020_0893, // addi a7, x0, 2     ; Exit
        0x0000_0073, // ecall
        0x0460_0513, // fail: addi a0, x0, 70
        0x0020_0893, // addi a7, x0, 2     ; Exit
        0x0000_0073, // ecall
    ];
    let mut bytes = [0u8; PIPECH_ELF_LEN];
    bytes[0..4].copy_from_slice(b"\x7fELF");
    bytes[4] = 2; // ELFCLASS64
    bytes[5] = 1; // little-endian
    bytes[6] = 1; // ident version
    bytes[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    bytes[18..20].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    bytes[20..24].copy_from_slice(&1u32.to_le_bytes()); // version
    bytes[24..32].copy_from_slice(&0x0010_0080u64.to_le_bytes()); // entry
    bytes[32..40].copy_from_slice(&64u64.to_le_bytes()); // phoff
    bytes[52..54].copy_from_slice(&64u16.to_le_bytes()); // ehsize
    bytes[54..56].copy_from_slice(&56u16.to_le_bytes()); // phentsize
    bytes[56..58].copy_from_slice(&1u16.to_le_bytes()); // phnum

    // program header: PT_LOAD, R+X, file offset 0 → vaddr 0x0010_0000。
    bytes[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    bytes[68..72].copy_from_slice(&5u32.to_le_bytes()); // PF_R|PF_X
    // offset=0, paddr=0はzeroのまま。
    bytes[80..88].copy_from_slice(&0x0010_0000u64.to_le_bytes()); // vaddr
    bytes[96..104].copy_from_slice(&(PIPECH_ELF_LEN as u64).to_le_bytes()); // filesz
    bytes[104..112].copy_from_slice(&(PIPECH_ELF_LEN as u64).to_le_bytes()); // memsz
    bytes[112..120].copy_from_slice(&0x1000u64.to_le_bytes()); // align

    for (index, instruction) in CODE.iter().enumerate() {
        let start = 0x80 + index * 4;
        bytes[start..start + 4].copy_from_slice(&instruction.to_le_bytes());
    }
    bytes
}

/// `data_cluster_count >= 65_525` (FAT32の最小cluster数) を余裕を持って
/// 満たすvolume sector数。fat_sectorsは下記で固定点反復して求める。
const VOLUME_SECTORS: u32 = 70_000;

/// FAT領域に必要なsector数。cluster数がFAT容量を左右するため、
/// `data_sectors / spc`が必要entry数を下回らない点へ反復収束させる。
fn fat_sectors() -> u32 {
    // 必要sector数はfatの非増加関数なので、上方からの反復で整合点へ
    // 近づけた後、条件を満たす最小値まで縮める。
    let needed_for = |fat: u32| {
        let clusters = (VOLUME_SECTORS - u32::from(RESERVED_SECTORS) - FAT_COUNT as u32 * fat)
            / u32::from(SECTORS_PER_CLUSTER);
        ((u64::from(clusters) + 2) * 4).div_ceil(SECTOR as u64) as u32
    };
    let mut fat = 1u32;
    loop {
        let needed = needed_for(fat);
        if needed > fat {
            fat = needed;
            continue;
        }
        if fat > 1 && needed_for(fat - 1) < fat {
            fat -= 1;
            continue;
        }
        return fat;
    }
}

/// `lba`番目のsectorへ`bytes` (512 byteちょうど) を書き込む。
fn write_sector(file: &mut std::fs::File, lba: u32, bytes: &[u8]) -> Result<(), std::io::Error> {
    debug_assert_eq!(bytes.len(), SECTOR);
    file.seek(SeekFrom::Start(u64::from(lba) * SECTOR as u64))?;
    file.write_all(bytes)
}

/// raw 8.3名に対するLFN checksum。kernel側`storage::fat32`の同名関数と
/// 同じ式で、`0x40`flag付き末尾chunkへ書き込む値を求める。
fn lfn_checksum(short_name: &[u8; 11]) -> u8 {
    let mut sum = 0u8;
    for &byte in short_name {
        sum = ((sum & 1) << 7).wrapping_add(sum >> 1).wrapping_add(byte);
    }
    sum
}

/// `name`を表すLFN record列を`dir`の`index`以降へ書く。disk上は
/// `0x40`flag付きの末尾chunkから順に並び、seq `s`はnameの
/// `(s-1)*13`文字目からの13文字を保持する。
fn write_lfn_entries(dir: &mut [u8], index: usize, name: &str, short_name: &[u8; 11]) {
    const CHAR_OFFSETS: [usize; 13] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    let chars: Vec<u16> = name.encode_utf16().collect();
    let chunks = chars.len().div_ceil(13);
    let checksum = lfn_checksum(short_name);
    for chunk in 0..chunks {
        let seq = (chunks - chunk) as u8;
        let record = &mut dir[(index + chunk) * 32..(index + chunk) * 32 + 32];
        record[0] = if chunk == 0 { seq | 0x40 } else { seq };
        record[11] = 0x0f;
        record[13] = checksum;
        for (position, &offset) in CHAR_OFFSETS.iter().enumerate() {
            let ch_index = (seq as usize - 1) * 13 + position;
            let ch = if ch_index == chars.len() {
                0x0000
            } else {
                chars.get(ch_index).copied().unwrap_or(0xffff)
            };
            record[offset..offset + 2].copy_from_slice(&ch.to_le_bytes());
        }
    }
}

/// `build_fat32_image`が生成したimageの検査で使うメモリ上のreader。
/// kernelの`SectorReader`を満たすので`Fat32`にそのまま渡せる。
#[cfg(test)]
pub struct SliceReader<'a> {
    bytes: &'a [u8],
}

#[cfg(test)]
impl minios_kernel::storage::SectorReader for SliceReader<'_> {
    type Error = &'static str;

    fn read_sector(&mut self, lba: u32, destination: &mut [u8; 512]) -> Result<(), &'static str> {
        let start = lba as usize * SECTOR;
        let end = start + SECTOR;
        let slice = self.bytes.get(start..end).ok_or("short read")?;
        destination.copy_from_slice(slice);
        Ok(())
    }
}

/// `NAME.EXT`を空白詰めのraw 8.3名へ変える。fixture用なので、8.3に
/// 収まらない名前はpanicで止める。
fn short_name(name: &str) -> [u8; 11] {
    let (stem, extension) = name.split_once('.').unwrap_or((name, ""));
    assert!(
        (1..=8).contains(&stem.len()) && extension.len() <= 3,
        "fixture name {name} must be 8.3"
    );
    let mut raw = [b' '; 11];
    raw[..stem.len()].copy_from_slice(stem.as_bytes());
    raw[8..8 + extension.len()].copy_from_slice(extension.as_bytes());
    raw
}

/// 完全なdisk imageを`Vec`として組み立てる。テストでparserと直接照合する
/// ため、sparse書き出しとは別に全byteを返す経路も用意する。
/// 固定の配置はcluster 2=root、3=`HELLO.TXT`、4=`DOCS`、5=`DOCS/NOTE.TXT`、
/// 6=`Long File Name.txt`、7〜9=`DOCS`のELF fixture（`CHILD.ELF`・
/// `FDCHILD.ELF`・`PIPECH.ELF`）で、いずれも1 clusterに収まる。
/// `files`の各`(path, bytes)`はcluster 10以降の連続clusterへ置く。pathは
/// `DOCS/NAME.EXT`か`BIN/NAME.EXT`で、`BIN`のfileが1個でもあればrootに
/// `BIN` directoryを作り、そのclusterを追加fileより先に取る。
/// spawn-args検査は`DOCS/ECHO.ELF`、user-shell検査は`BIN`配下のtoolを渡す。
fn image_bytes(files: &[(&str, &[u8])]) -> Vec<u8> {
    let fat_sectors = fat_sectors();
    let data_start = u32::from(RESERVED_SECTORS) + FAT_COUNT as u32 * fat_sectors;
    let mut image = std::vec![0u8; VOLUME_SECTORS as usize * SECTOR];

    // --- boot sector (BPB) ---
    let boot = &mut image[..SECTOR];
    boot[0..3].copy_from_slice(&[0xeb, 0x58, 0x90]); // jump
    boot[3..11].copy_from_slice(b"MSWIN4.1");
    boot[11..13].copy_from_slice(&(SECTOR as u16).to_le_bytes());
    boot[13] = SECTORS_PER_CLUSTER;
    boot[14..16].copy_from_slice(&RESERVED_SECTORS.to_le_bytes());
    boot[16] = FAT_COUNT;
    boot[17..19].copy_from_slice(&0u16.to_le_bytes()); // root entries (FAT32)
    boot[19..21].copy_from_slice(&0u16.to_le_bytes()); // volume sectors 16
    boot[21] = 0xf8; // media
    boot[22..24].copy_from_slice(&0u16.to_le_bytes()); // fat size 16
    boot[32..36].copy_from_slice(&VOLUME_SECTORS.to_le_bytes());
    boot[36..40].copy_from_slice(&fat_sectors.to_le_bytes());
    boot[44..48].copy_from_slice(&ROOT_CLUSTER.to_le_bytes());
    boot[48..50].copy_from_slice(&1u16.to_le_bytes()); // fsinfo sector
    boot[50..52].copy_from_slice(&6u16.to_le_bytes()); // backup boot sector
    // FAT32の拡張BPB。label未設定は規定の"NO NAME"で表す（host側のfsckが
    // 空白以外の不正なlabelとして報告しないように）。
    boot[64] = 0x80; // drive number
    boot[66] = 0x29; // 拡張boot signature: volume ID/label/type が有効
    boot[67..71].copy_from_slice(&0x4d69_4f53u32.to_le_bytes()); // volume ID
    boot[71..82].copy_from_slice(b"NO NAME    ");
    boot[82..90].copy_from_slice(b"FAT32   ");
    boot[510..512].copy_from_slice(&[0x55, 0xaa]);
    // BPBが宣言したsector 6へbackup boot sectorを置く。
    let backup = boot.to_vec();
    image[6 * SECTOR..7 * SECTOR].copy_from_slice(&backup);

    // --- FSInfo (BPBが宣言したsector 1) ---
    // free cluster数と次の空きclusterの手がかりは、規定の「不明」値にする。
    // kernelはFSInfoを読まず、最初のFAT更新で同じ「不明」へ揃えるため、
    // 実数を数えて書いても使われない。signatureの無いsectorは、host側の
    // `fsck.fat`がFSInfoの破損として報告する。
    let fsinfo = &mut image[SECTOR..2 * SECTOR];
    fsinfo[0..4].copy_from_slice(b"RRaA"); // lead signature
    fsinfo[484..488].copy_from_slice(b"rrAa"); // struct signature
    fsinfo[488..492].copy_from_slice(&u32::MAX.to_le_bytes()); // free cluster数
    fsinfo[492..496].copy_from_slice(&u32::MAX.to_le_bytes()); // 次の空きcluster
    fsinfo[508..512].copy_from_slice(&[0x00, 0x00, 0x55, 0xaa]); // trail signature

    // --- FAT (2面同一): [0]=media, [1]=EOC, [2]〜[9]=固定entryのEOC ---
    let mut fat = std::vec![0u8; fat_sectors as usize * SECTOR];
    let set = |fat: &mut [u8], index: u32, value: u32| {
        let offset = index as usize * 4;
        fat[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    };
    set(&mut fat, 0, 0x0fff_fff8);
    set(&mut fat, 1, 0x0fff_ffff);
    set(&mut fat, ROOT_CLUSTER, 0x0fff_ffff);
    set(&mut fat, FILE_CLUSTER, 0x0fff_ffff);
    set(&mut fat, DOCS_CLUSTER, 0x0fff_ffff);
    set(&mut fat, NOTE_CLUSTER, 0x0fff_ffff);
    set(&mut fat, LFN_CLUSTER, 0x0fff_ffff);
    set(&mut fat, CHILD_CLUSTER, 0x0fff_ffff);
    set(&mut fat, FDCHILD_CLUSTER, 0x0fff_ffff);
    set(&mut fat, PIPECH_CLUSTER, 0x0fff_ffff);
    // `first`から連続する`clusters`個のclusterを1本のchainとしてつなぐ。
    let set_chain = |fat: &mut [u8], first: u32, clusters: u32| {
        for cluster in first..first + clusters {
            let last = cluster + 1 == first + clusters;
            set(fat, cluster, if last { 0x0fff_ffff } else { cluster + 1 });
        }
    };
    // 追加fileのcluster割り当て。`BIN` directoryを先に、fileを順に置く。
    // `BIN`のchainは、`.`と`..`に全fileのrecordを足した数が入る長さにする。
    let mut next_cluster = EXTRA_FIRST_CLUSTER;
    let bin_files = files
        .iter()
        .filter(|(path, _)| path.starts_with("BIN/"))
        .count();
    let bin_cluster = (bin_files > 0).then(|| {
        let clusters = (2 + bin_files).div_ceil(DIR_RECORDS) as u32;
        set_chain(&mut fat, next_cluster, clusters);
        next_cluster += clusters;
        next_cluster - clusters
    });
    let mut placed = Vec::new();
    for (path, bytes) in files {
        let (parent, name) = path.split_once('/').expect("fixture path needs a parent");
        assert!(
            matches!(parent, "DOCS" | "BIN"),
            "fixture parent {parent} is not supported"
        );
        let clusters = bytes.len().div_ceil(SECTOR).max(1) as u32;
        set_chain(&mut fat, next_cluster, clusters);
        placed.push((parent, short_name(name), next_cluster, *bytes));
        next_cluster += clusters;
    }
    for copy in 0..FAT_COUNT {
        let start = (u32::from(RESERVED_SECTORS) + u32::from(copy) * fat_sectors) as usize * SECTOR;
        image[start..start + fat.len()].copy_from_slice(&fat);
    }

    // --- root directory (cluster 2): HELLO.TXT + DOCS + LFN file (+ BIN) ---
    let root_start = data_start as usize * SECTOR;
    let dir_entry =
        |image: &mut [u8], index: usize, name: &[u8; 11], attr: u8, cluster: u32, size: u32| {
            let record = &mut image[index * 32..index * 32 + 32];
            record[..11].copy_from_slice(name);
            record[11] = attr;
            record[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
            record[26..28].copy_from_slice(&((cluster & 0xffff) as u16).to_le_bytes());
            record[28..32].copy_from_slice(&size.to_le_bytes());
            // 作成日・最終アクセス日・更新日。imageを再現できるよう日時は固定し、
            // FATが表せる最初の日（1980-01-01 00:00:00）にする。0のままでは
            // 月と日が0の不正な日付になる。
            for offset in [16, 18, 24] {
                record[offset..offset + 2].copy_from_slice(&FIXTURE_FAT_DATE.to_le_bytes());
            }
        };
    {
        let root = &mut image[root_start..root_start + SECTOR];
        dir_entry(
            root,
            0,
            b"HELLO   TXT",
            0x20,
            FILE_CLUSTER,
            HELLO_TXT.len() as u32,
        );
        dir_entry(root, 1, b"DOCS       ", 0x10, DOCS_CLUSTER, 0);
        write_lfn_entries(root, 2, "Long File Name.txt", b"LONGFI~1TXT");
        dir_entry(
            root,
            4,
            b"LONGFI~1TXT",
            0x20,
            LFN_CLUSTER,
            LFN_TXT.len() as u32,
        );
        if let Some(cluster) = bin_cluster {
            dir_entry(root, 5, b"BIN        ", 0x10, cluster, 0);
        }
    }

    // --- DOCS directory (cluster 4): `.`/`..` + NOTE.TXT + ELF fixtures ---
    {
        let docs_start = (data_start + (DOCS_CLUSTER - 2)) as usize * SECTOR;
        let docs = &mut image[docs_start..docs_start + SECTOR];
        dir_entry(docs, 0, b".          ", 0x10, DOCS_CLUSTER, 0);
        // FAT32の規約では親がrootの`..`はcluster 0を指す。
        dir_entry(docs, 1, b"..         ", 0x10, 0, 0);
        dir_entry(
            docs,
            2,
            b"NOTE    TXT",
            0x20,
            NOTE_CLUSTER,
            NOTE_TXT.len() as u32,
        );
        dir_entry(
            docs,
            3,
            b"CHILD   ELF",
            0x20,
            CHILD_CLUSTER,
            CHILD_ELF_LEN as u32,
        );
        dir_entry(
            docs,
            4,
            b"FDCHILD ELF",
            0x20,
            FDCHILD_CLUSTER,
            FDCHILD_ELF_LEN as u32,
        );
        dir_entry(
            docs,
            5,
            b"PIPECH  ELF",
            0x20,
            PIPECH_CLUSTER,
            PIPECH_ELF_LEN as u32,
        );
        let files = placed.iter().filter(|file| file.0 == "DOCS");
        for (index, (_, name, cluster, bytes)) in (6..).zip(files) {
            assert!(index < DIR_RECORDS, "DOCS fixture directory is full");
            dir_entry(docs, index, name, 0x20, *cluster, bytes.len() as u32);
        }
    }

    // --- BIN directory: `.`/`..` + 追加file。recordはchainのclusterを順に埋める ---
    if let Some(bin_cluster) = bin_cluster {
        let dots = [
            (b".          ", 0x10, bin_cluster, 0),
            (b"..         ", 0x10, 0, 0),
        ];
        let files = placed
            .iter()
            .filter(|file| file.0 == "BIN")
            .map(|(_, name, cluster, bytes)| (name, 0x20, *cluster, bytes.len() as u32));
        for (index, (name, attr, cluster, size)) in dots.into_iter().chain(files).enumerate() {
            let record_cluster = bin_cluster + (index / DIR_RECORDS) as u32;
            let start = (data_start + (record_cluster - 2)) as usize * SECTOR;
            let records = &mut image[start..start + SECTOR];
            dir_entry(records, index % DIR_RECORDS, name, attr, cluster, size);
        }
    }

    // --- file data (cluster 3 = HELLO.TXT, 5 = NOTE.TXT, 6 = LFN file,
    // 7〜9 = ELF fixture、10以降 = 追加file) ---
    let file_start = (data_start + (FILE_CLUSTER - 2)) as usize * SECTOR;
    image[file_start..file_start + HELLO_TXT.len()].copy_from_slice(HELLO_TXT);
    let note_start = (data_start + (NOTE_CLUSTER - 2)) as usize * SECTOR;
    image[note_start..note_start + NOTE_TXT.len()].copy_from_slice(NOTE_TXT);
    let lfn_start = (data_start + (LFN_CLUSTER - 2)) as usize * SECTOR;
    image[lfn_start..lfn_start + LFN_TXT.len()].copy_from_slice(LFN_TXT);
    let child_start = (data_start + (CHILD_CLUSTER - 2)) as usize * SECTOR;
    image[child_start..child_start + CHILD_ELF_LEN].copy_from_slice(&child_elf());
    let fdchild_start = (data_start + (FDCHILD_CLUSTER - 2)) as usize * SECTOR;
    image[fdchild_start..fdchild_start + FDCHILD_ELF_LEN].copy_from_slice(&fdchild_elf());
    let pipech_start = (data_start + (PIPECH_CLUSTER - 2)) as usize * SECTOR;
    image[pipech_start..pipech_start + PIPECH_ELF_LEN].copy_from_slice(&pipech_elf());
    for (_, _, cluster, bytes) in &placed {
        let start = (data_start + (cluster - 2)) as usize * SECTOR;
        image[start..start + bytes.len()].copy_from_slice(bytes);
    }

    image
}

/// 使用中のimage pathと実バイト列の受け渡し用。QEMU起動時だけfileへ
/// materializeし、終了後は呼び出し側が削除する。`keep`のimageは
/// （`cargo xtask sh --disk`が指定したpathのもの）削除しない。
pub struct DiskImage {
    path: PathBuf,
    keep: bool,
}

impl DiskImage {
    /// FAT32 imageを組み立て、使用sectorだけを書いたsparse fileとして
    /// temp dirへ配置する。
    pub fn create() -> Result<Self, String> {
        Self::create_with_files(&[])
    }

    /// `create`に加えて`echo`を`DOCS/ECHO.ELF`として置く。
    pub fn create_with_echo(echo: &[u8]) -> Result<Self, String> {
        Self::create_with_files(&[("DOCS/ECHO.ELF", echo)])
    }

    /// `create`に加えて`files`の各`(path, bytes)`を置く。pathは
    /// `DOCS/NAME.EXT`か`BIN/NAME.EXT`（8.3名）である。
    pub fn create_with_files(files: &[(&str, &[u8])]) -> Result<Self, String> {
        let path = temp_image_path();
        write_image(&path, files)?;
        Ok(Self { path, keep: false })
    }

    /// `sectors`の各`(LBA, 内容)`を置いた`total_sectors`個のsectorのimageを、
    /// 0以外を含むsectorだけを書いたsparse fileとしてtemp dirへ作る。
    /// fat32-write fuzzが、操作の前後のvolumeを`fsck.fat`へ渡すために使う。
    pub fn from_sectors<'a>(
        total_sectors: u64,
        sectors: impl IntoIterator<Item = (u64, &'a [u8; SECTOR])>,
    ) -> Result<Self, String> {
        let image = Self {
            path: temp_image_path(),
            keep: false,
        };
        let mut file = std::fs::File::create(&image.path)
            .map_err(|error| format!("could not create {}: {error}", image.path.display()))?;
        for (lba, sector) in sectors {
            if lba >= total_sectors || sector.iter().all(|byte| *byte == 0) {
                continue;
            }
            file.seek(SeekFrom::Start(lba * SECTOR as u64))
                .and_then(|_| file.write_all(sector))
                .map_err(|error| format!("could not write sector {lba}: {error}"))?;
        }
        file.set_len(total_sectors * SECTOR as u64)
            .map_err(|error| format!("could not size {}: {error}", image.path.display()))?;
        Ok(image)
    }

    /// `path`のimageを使う。無ければ`files`を置いた新しいimageを作る。
    /// どちらの場合も終了後に削除しない。既存fileの大きさがMiniOSのimageと
    /// 違えば、別のfileを壊さないよう使わずにerrorを返す。戻り値の`bool`は
    /// 新しく作ったかどうかである。
    pub fn open_or_create(path: &Path, files: &[(&str, &[u8])]) -> Result<(Self, bool), String> {
        let expected = u64::from(VOLUME_SECTORS) * SECTOR as u64;
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.len() == expected => Ok((
                Self {
                    path: path.to_owned(),
                    keep: true,
                },
                false,
            )),
            Ok(metadata) => Err(format!(
                "{} is {} bytes, not a MiniOS disk image ({expected} bytes)",
                path.display(),
                metadata.len()
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                write_image(path, files)?;
                Ok((
                    Self {
                        path: path.to_owned(),
                        keep: true,
                    },
                    true,
                ))
            }
            Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn remove(&self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// imageを消さずに残し、そのpathを返す。検査が失敗したimageを後から
    /// 調べられるようにする。
    pub fn keep(mut self) -> PathBuf {
        self.keep = true;
        self.path.clone()
    }
}

/// temp dirに置くimageのpath。processのIDと時刻に加え、process内の通し番号を
/// 含める。時計の分解能が粗いhostでも、続けて作るimageの名前が重ならない。
fn temp_image_path() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "minios-disk-{}-{}-{}.img",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock must be after Unix epoch")
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

/// FAT32 imageを確かめるdosfstoolsのprogram。
pub const FSCK_PROGRAM: &str = "fsck.fat";

/// `fsck.fat`を`PATH`の各directory、`/usr/sbin`、`/sbin`の順に探す。dosfstools
/// は`fsck.fat`を`sbin`へ置くが、Debianの一般userの`PATH`には`sbin`が無い。
pub fn find_fsck() -> Option<PathBuf> {
    find_program(FSCK_PROGRAM, std::env::var_os("PATH").as_deref())
}

fn find_program(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    path.into_iter()
        .flat_map(std::env::split_paths)
        .chain([PathBuf::from("/usr/sbin"), PathBuf::from("/sbin")])
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

/// `image`を`fsck.fat -n`で確かめる。`-n`はimageを読むだけで直さない。
/// `fsck.fat`が問題を報告するか、起動できなければ、その出力か理由を返す。
pub fn fsck(image: &Path) -> Result<(), String> {
    let program = find_fsck().ok_or_else(|| crate::tools::missing_fsck_message().to_owned())?;
    fsck_with(&program, image)
}

/// [`fsck`]と同じだが、`fsck.fat`を探さずに`program`を使う。
///
/// 終了codeが0でも、自動では直さない問題を報告していれば失敗にする
/// （[`reports_uncorrected_problem`]）。
pub fn fsck_with(program: &Path, image: &Path) -> Result<(), String> {
    let output = Command::new(program)
        .arg("-n")
        .arg(image)
        .output()
        .map_err(|error| format!("could not run {}: {error}", program.display()))?;
    let mut report = String::from_utf8_lossy(&output.stdout).into_owned();
    report.push_str(&String::from_utf8_lossy(&output.stderr));
    if output.status.success() && !reports_uncorrected_problem(&report) {
        return Ok(());
    }
    let verdict = match output.status.code() {
        Some(0) => "reported problems it does not correct automatically".to_owned(),
        Some(code) => format!("exited with status {code}"),
        None => "exited with status unknown".to_owned(),
    };
    Err(format!(
        "{} -n {} {verdict}:\n{}",
        program.display(),
        image.display(),
        report.trim_end()
    ))
}

/// `fsck.fat`が自動では直さない問題を告げる行。
///
/// `-n`の`fsck.fat`は、自動で直す問題を見つけると、直さずに終えたことを
/// 終了code 1で示す。ところが自動では直さない問題（LFNのchecksumの不一致、
/// 列から外れたLFN record、壊れたentryの多いdirectory）は、報告の次の行で
/// 直さないと告げるだけで、終了codeは0のままである。boot sectorとbackupの
/// 食い違い（`Not automatically fixing this.`）は含めない。kernelはboot
/// sectorを書かず、fuzzが変異させたBPBはほとんどbackupと食い違うためである。
const UNCORRECTED_PROBLEMS: [&str; 3] = [
    "  Not auto-correcting this.",
    "  Not dropping it in auto-mode.",
    "  Not dropping root directory.",
];

/// `fsck.fat`の報告が、自動では直さない問題を含むか。
fn reports_uncorrected_problem(report: &str) -> bool {
    report
        .lines()
        .any(|line| UNCORRECTED_PROBLEMS.contains(&line))
}

/// `files`を置いたimageのうち、0以外のbyteを含むsectorを`(LBA, 内容)`の
/// LBA順で返す。ここに無いsectorはすべて0である。sparse fileの書き出しと、
/// `cargo xtask fuzz --target fat32-write`の組み込みseedが使う。
pub(crate) fn used_sectors(files: &[(&str, &[u8])]) -> Vec<(u32, [u8; SECTOR])> {
    let image = image_bytes(files);
    let (sectors, rest) = image.as_chunks::<SECTOR>();
    debug_assert!(rest.is_empty(), "the image is a whole number of sectors");
    sectors
        .iter()
        .zip(0u32..)
        .filter(|(sector, _)| sector.iter().any(|byte| *byte != 0))
        .map(|(sector, lba)| (lba, *sector))
        .collect()
}

/// `files`を置いたFAT32 imageを、使用sectorだけを書いたsparse fileとして
/// `path`へ書く。
fn write_image(path: &Path, files: &[(&str, &[u8])]) -> Result<(), String> {
    let mut file = std::fs::File::create(path)
        .map_err(|error| format!("could not create {}: {error}", path.display()))?;
    // 非0 byteを含む領域だけをseek+writeし、残りはholeのままにする。
    for (lba, sector) in used_sectors(files) {
        write_sector(&mut file, lba, &sector)
            .map_err(|error| format!("could not write sector {lba}: {error}"))?;
    }
    // 末尾を宣言して読み出し側がshort readしないようにする。
    file.set_len(u64::from(VOLUME_SECTORS) * SECTOR as u64)
        .map_err(|error| format!("could not size {}: {error}", path.display()))?;
    Ok(())
}

impl Drop for DiskImage {
    fn drop(&mut self) {
        self.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DIR_RECORDS, FAT_COUNT, HELLO_TXT, LFN_TXT, NOTE_TXT, RESERVED_SECTORS, SECTOR,
        SliceReader, fat_sectors, find_program, image_bytes, reports_uncorrected_problem,
    };
    use minios_kernel::storage::fat32::Fat32;
    use minios_kernel::storage::{SectorReader, SectorWriter};
    use std::vec::Vec;

    /// write pathの検査用に、image bytesを書き換え可能なdiskとして渡す。
    struct ImageDisk<'a> {
        bytes: &'a mut [u8],
    }

    impl SectorReader for ImageDisk<'_> {
        type Error = &'static str;

        fn read_sector(
            &mut self,
            lba: u32,
            destination: &mut [u8; 512],
        ) -> Result<(), Self::Error> {
            SliceReader { bytes: self.bytes }.read_sector(lba, destination)
        }
    }

    impl SectorWriter for ImageDisk<'_> {
        fn write_sector(&mut self, lba: u32, source: &[u8; 512]) -> Result<(), Self::Error> {
            let start = lba as usize * SECTOR;
            let slice = self
                .bytes
                .get_mut(start..start + SECTOR)
                .ok_or("short write")?;
            slice.copy_from_slice(source);
            Ok(())
        }
    }

    // Catches the kernel write path updating only the first FAT of the real
    // two-copy test image: after create/write/mkdir/rename/unlink both FAT
    // regions must stay byte-identical.
    #[test]
    fn write_paths_keep_both_fat_copies_identical() {
        assert_eq!(FAT_COUNT, 2);
        let mut image = image_bytes(&[]);
        let pristine = image.clone();
        {
            let mut fs = Fat32::mount(ImageDisk { bytes: &mut image }).expect("image must mount");
            let mut desc = fs.create_file("NEW.TXT").unwrap();
            assert_eq!(fs.write_range(&mut desc, 0, &[0xab; 1300]).unwrap(), 1300);
            fs.create_dir("DOCS/SUB").unwrap();
            fs.rename("NEW.TXT", "HELLO.TXT").unwrap();
            fs.unlink_file("HELLO.TXT").unwrap();
        }
        let fat_len = fat_sectors() as usize * SECTOR;
        let first = usize::from(RESERVED_SECTORS) * SECTOR;
        let (fat1, fat2) = (
            &image[first..first + fat_len],
            &image[first + fat_len..first + 2 * fat_len],
        );
        assert_ne!(fat1, &pristine[first..first + fat_len]);
        assert!(fat1 == fat2, "FAT copies diverged");
    }

    // Catches BPB fields the parser rejects, FAT links it flags as corrupt,
    // or a directory record it cannot match.
    #[test]
    fn generated_image_mounts_and_reads_hello_txt() {
        let image = image_bytes(&[]);
        let reader = SliceReader { bytes: &image };
        let mut fs = Fat32::mount(reader).expect("generated image must mount");

        let mut names = Vec::new();
        fs.for_each_root_entry(|entry| names.push(entry.name().to_owned()))
            .expect("root listing must succeed");
        assert_eq!(names, ["HELLO.TXT", "DOCS", "Long File Name.txt"]);

        let mut content = Vec::new();
        fs.read_root_file("HELLO.TXT", |chunk| content.extend_from_slice(chunk))
            .expect("HELLO.TXT must be readable");
        assert_eq!(content, HELLO_TXT);

        // subdirectoryは`.`/`..`を列挙せず、path経由でNOTE.TXTを読める。
        let mut docs = Vec::new();
        fs.for_each_entry("DOCS", |entry| docs.push(entry.name().to_owned()))
            .expect("DOCS listing must succeed");
        assert_eq!(docs, ["NOTE.TXT", "CHILD.ELF", "FDCHILD.ELF", "PIPECH.ELF"]);
        let mut note = Vec::new();
        fs.read_file("DOCS/NOTE.TXT", |chunk| note.extend_from_slice(chunk))
            .expect("DOCS/NOTE.TXT must be readable");
        assert_eq!(note, NOTE_TXT);

        // LFN名でも8.3 aliasでも同じfileを読める。
        for name in ["Long File Name.txt", "LONGFI~1.TXT"] {
            let mut lfn = Vec::new();
            fs.read_file(name, |chunk| lfn.extend_from_slice(chunk))
                .expect("LFN file must be readable");
            assert_eq!(lfn, LFN_TXT);
        }
    }

    // Catches the ECHO.ELF fixture losing bytes across its cluster chain:
    // a multi-cluster file must read back byte for byte through the parser.
    #[test]
    fn echo_fixture_reads_back_across_clusters() {
        let elf: Vec<u8> = (0..1300u32).map(|index| index as u8).collect();
        let image = image_bytes(&[("DOCS/ECHO.ELF", &elf)]);
        let mut fs = Fat32::mount(SliceReader { bytes: &image }).expect("image must mount");
        let mut content = Vec::new();
        fs.read_file("DOCS/ECHO.ELF", |chunk| content.extend_from_slice(chunk))
            .expect("DOCS/ECHO.ELF must be readable");
        assert_eq!(content, elf);
    }

    // Catches BIN files overlapping each other or the BIN directory cluster:
    // several multi-cluster files must each read back byte for byte, and the
    // BIN directory must list them in order next to an existing DOCS file.
    #[test]
    fn bin_files_read_back_across_clusters() {
        let first: Vec<u8> = (0..1300u32).map(|index| index as u8).collect();
        let second: Vec<u8> = (0..700u32).map(|index| (index * 7) as u8).collect();
        let third = b"short".to_vec();
        let image = image_bytes(&[
            ("BIN/SH.ELF", &first),
            ("DOCS/ECHO.ELF", &third),
            ("BIN/CAT.ELF", &second),
            ("BIN/WC.ELF", &third),
        ]);
        let mut fs = Fat32::mount(SliceReader { bytes: &image }).expect("image must mount");

        let mut root = Vec::new();
        fs.for_each_root_entry(|entry| root.push(entry.name().to_owned()))
            .expect("root listing must succeed");
        assert_eq!(root, ["HELLO.TXT", "DOCS", "Long File Name.txt", "BIN"]);
        let mut bin = Vec::new();
        fs.for_each_entry("BIN", |entry| bin.push(entry.name().to_owned()))
            .expect("BIN listing must succeed");
        assert_eq!(bin, ["SH.ELF", "CAT.ELF", "WC.ELF"]);

        for (path, expected) in [
            ("BIN/SH.ELF", &first),
            ("BIN/CAT.ELF", &second),
            ("BIN/WC.ELF", &third),
            ("DOCS/ECHO.ELF", &third),
            ("HELLO.TXT", &HELLO_TXT.to_vec()),
        ] {
            let mut content = Vec::new();
            fs.read_file(path, |chunk| content.extend_from_slice(chunk))
                .unwrap_or_else(|error| panic!("{path} must be readable: {error:?}"));
            assert_eq!(&content, expected, "{path}");
        }
    }

    // Catches a BIN directory that keeps only one cluster of records: with more
    // tools than fit in one cluster, the records must continue on a chained
    // cluster so every tool is listed in order and reads back.
    #[test]
    fn bin_directory_continues_on_a_chained_cluster_when_full() {
        let paths: Vec<String> = (0..DIR_RECORDS + 3)
            .map(|index| format!("BIN/T{index:02}.ELF"))
            .collect();
        let contents: Vec<Vec<u8>> = (0..paths.len())
            .map(|index| vec![index as u8; 3 + index * 40])
            .collect();
        let files: Vec<(&str, &[u8])> = paths
            .iter()
            .map(String::as_str)
            .zip(contents.iter().map(Vec::as_slice))
            .collect();
        let image = image_bytes(&files);
        let mut fs = Fat32::mount(SliceReader { bytes: &image }).expect("image must mount");

        let mut bin = Vec::new();
        fs.for_each_entry("BIN", |entry| bin.push(entry.name().to_owned()))
            .expect("BIN listing must succeed");
        let expected: Vec<&str> = paths.iter().map(|path| &path["BIN/".len()..]).collect();
        assert_eq!(bin, expected);
        for (path, content) in paths.iter().zip(&contents) {
            let mut read = Vec::new();
            fs.read_file(path, |chunk| read.extend_from_slice(chunk))
                .unwrap_or_else(|error| panic!("{path} must be readable: {error:?}"));
            assert_eq!(&read, content, "{path}");
        }
    }

    // Catches the FSInfo sector the BPB names being left blank: fsck.fat
    // reports a sector without the signatures as a damaged FSInfo.
    #[test]
    fn the_fsinfo_sector_carries_its_signatures_and_unknown_counts() {
        let image = image_bytes(&[]);
        assert_eq!(u16::from_le_bytes([image[48], image[49]]), 1);
        let fsinfo = &image[SECTOR..2 * SECTOR];
        assert_eq!(&fsinfo[..4], b"RRaA");
        assert_eq!(&fsinfo[484..488], b"rrAa");
        assert_eq!(fsinfo[488..496], [0xff; 8]);
        assert_eq!(fsinfo[508..], [0x00, 0x00, 0x55, 0xaa]);
        assert!(fsinfo[4..484].iter().all(|byte| *byte == 0));
    }

    // Catches fsck.fat's uncorrected reports passing as clean: with -n it
    // exits 0 after a long-name checksum mismatch and only says that it does
    // not correct it. A boot sector that differs from its backup stays
    // accepted, because the fuzz's mutated BPBs nearly always differ.
    #[test]
    fn problems_fsck_does_not_correct_count_as_reported() {
        let clean = "fsck.fat 4.2 (2021-01-31)\n\
            Free cluster summary uninitialized (should be 68874)\n\
            image: 4 files, 15/68876 clusters\n";
        assert!(!reports_uncorrected_problem(clean));
        let lfn = "fsck.fat 4.2 (2021-01-31)\n\
            Checksum in long filename part wrong (02 vs. expected 57).\n  \
            Not auto-correcting this.\n\
            image: 1 files, 2/78736 clusters\n";
        assert!(reports_uncorrected_problem(lfn));
        let directory = "/DOCS\n  Has a large number of bad entries. (9/12)\n  \
            Not dropping it in auto-mode.\n";
        assert!(reports_uncorrected_problem(directory));
        let backup = "There are differences between boot sector and its backup.\n\
            This is mostly harmless. Differences: (offset:original/backup)\n  \
            65:01/00\n  Not automatically fixing this.\n";
        assert!(!reports_uncorrected_problem(backup));
    }

    // Catches the search skipping PATH order or missing the sbin fallback
    // that Debian users need for dosfstools.
    #[test]
    fn find_program_searches_path_in_order() {
        let root = std::env::temp_dir().join(format!("minios-find-program-{}", std::process::id()));
        let (first, second) = (root.join("first"), root.join("second"));
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("tool"), b"").unwrap();
        // directoryは同じ名前でもprogramとして扱わない。
        std::fs::create_dir_all(first.join("tool")).unwrap();

        let path = std::env::join_paths([&first, &second]).unwrap();
        assert_eq!(find_program("tool", Some(&path)), Some(second.join("tool")));
        std::fs::write(root.join("tool"), b"").unwrap();
        let path = std::env::join_paths([&root, &second]).unwrap();
        assert_eq!(find_program("tool", Some(&path)), Some(root.join("tool")));
        assert_eq!(find_program("minios-no-such-tool", Some(&path)), None);
        assert_eq!(find_program("minios-no-such-tool", None), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    // Catches a fat_sectors estimate that leaves data_cluster_count under the
    // parser's FAT32 minimum or wastes space on an oversized FAT.
    #[test]
    fn fat_sectors_converges_to_a_tight_cover() {
        let fat = fat_sectors();
        let data = 70_000 - 32 - 2 * fat;
        let clusters = data;
        assert!(clusters >= 65_525);
        assert!(fat * 512 >= (clusters + 2) * 4);
        // 1 sector少ないFATではentryが収まらないことを確認する。
        assert!((fat - 1) * 512 < (clusters + 2) * 4);
    }

    // Catches `cargo xtask sh --disk` losing the user's files or clobbering
    // an unrelated file: a missing path is created and survives the drop, an
    // existing image is reused as is, and a file of the wrong size is refused
    // without being modified.
    #[test]
    fn open_or_create_keeps_and_reuses_images_and_refuses_foreign_files() {
        use super::DiskImage;

        let dir = std::env::temp_dir().join(format!("minios-disk-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("persist.img");
        let _ = std::fs::remove_file(&path);

        let (disk, created) = DiskImage::open_or_create(&path, &[]).unwrap();
        assert!(created);
        drop(disk);
        assert!(path.exists());

        // 中身に印を付け、再利用で上書きされないことを確かめる。
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[SECTOR * 40] = 0x5a;
        std::fs::write(&path, &bytes).unwrap();
        let (disk, created) = DiskImage::open_or_create(&path, &[]).unwrap();
        assert!(!created);
        drop(disk);
        assert_eq!(std::fs::read(&path).unwrap()[SECTOR * 40], 0x5a);

        let foreign = dir.join("notes.txt");
        std::fs::write(&foreign, b"not a disk").unwrap();
        assert!(DiskImage::open_or_create(&foreign, &[]).is_err());
        assert_eq!(std::fs::read(&foreign).unwrap(), b"not a disk");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
