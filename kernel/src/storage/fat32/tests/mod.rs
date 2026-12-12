extern crate std;

use super::parse::{lfn_checksum, read_u16, read_u32, to_short_name};
use super::{DirEntry, Fat32, FatError};
use crate::storage::{SectorReader, SectorWriter};
use std::{collections::BTreeMap, string::String, vec::Vec};

mod case;
mod dir;
mod high;
mod lfn;
mod parse;
mod read;
mod rename;
mod stamp;
mod write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadError {
    MissingSector(u32),
}

struct MemoryReader<const N: usize> {
    sectors: [(u32, [u8; 512]); N],
    /// `read_sector`が読んだLBAの履歴。FAT cacheの検査がdisk readを数える。
    reads: Vec<u32>,
}

impl<const N: usize> MemoryReader<N> {
    fn with_sectors(sectors: [(u32, [u8; 512]); N]) -> Self {
        Self {
            sectors,
            reads: Vec::new(),
        }
    }
}

impl MemoryReader<1> {
    fn with_sector(lba: u32, sector: [u8; 512]) -> Self {
        Self::with_sectors([(lba, sector)])
    }
}

impl MemoryReader<2> {
    fn with_mbr_volume(start: u32, length: u32, boot: [u8; 512]) -> Self {
        let mut mbr = [0; 512];
        write_partition(&mut mbr, 0, 0x0c, start, length);
        mbr[510..512].copy_from_slice(&[0x55, 0xaa]);
        Self::with_sectors([(0, mbr), (start, boot)])
    }
}

impl<const N: usize> SectorReader for MemoryReader<N> {
    type Error = ReadError;

    fn read_sector(&mut self, lba: u32, destination: &mut [u8; 512]) -> Result<(), Self::Error> {
        self.reads.push(lba);
        for &(sector_lba, ref sector) in &self.sectors {
            if sector_lba == lba {
                destination.copy_from_slice(sector);
                return Ok(());
            }
        }
        Err(ReadError::MissingSector(lba))
    }
}

/// fixtureに無いlbaへのwriteは`MissingSector`で失敗させ、volume外の
/// 書き込みをテストで検出できるようにする。
impl<const N: usize> SectorWriter for MemoryReader<N> {
    fn write_sector(&mut self, lba: u32, source: &[u8; 512]) -> Result<(), Self::Error> {
        for &mut (sector_lba, ref mut sector) in &mut self.sectors {
            if sector_lba == lba {
                sector.copy_from_slice(source);
                return Ok(());
            }
        }
        Err(ReadError::MissingSector(lba))
    }
}

/// 配列に載らない大きさのvolume。boot sectorはLBA 0に置き、書かれて
/// いない第1 FATのentryは`fat_entry`が返す値として読ませる。それ以外の
/// 書かれていないsectorは0として読め、書き込みはvolume内ならどこでも
/// 受け付ける。上位clusterの確保やFAT全体を使うchainの検査に使う。
struct SyntheticDisk {
    boot: [u8; 512],
    fat_start: u32,
    fat_sectors: u32,
    volume_sectors: u32,
    fat_entry: fn(u32) -> u32,
    written: BTreeMap<u32, [u8; 512]>,
    /// `read_sector`が読んだLBAの履歴。
    reads: Vec<u32>,
}

impl SyntheticDisk {
    fn new(boot: [u8; 512], fat_entry: fn(u32) -> u32) -> Self {
        Self {
            boot,
            fat_start: u32::from(read_u16(&boot, 14)),
            fat_sectors: read_u32(&boot, 36),
            volume_sectors: read_u32(&boot, 32),
            fat_entry,
            written: BTreeMap::new(),
            reads: Vec::new(),
        }
    }
}

impl SectorReader for SyntheticDisk {
    type Error = ReadError;

    fn read_sector(&mut self, lba: u32, destination: &mut [u8; 512]) -> Result<(), Self::Error> {
        self.reads.push(lba);
        if lba >= self.volume_sectors {
            return Err(ReadError::MissingSector(lba));
        }
        if let Some(sector) = self.written.get(&lba) {
            destination.copy_from_slice(sector);
        } else if lba == 0 {
            destination.copy_from_slice(&self.boot);
        } else if (self.fat_start..self.fat_start + self.fat_sectors).contains(&lba) {
            let first = (lba - self.fat_start) * 128;
            for index in 0..128 {
                write_u32(
                    destination,
                    index as usize * 4,
                    (self.fat_entry)(first + index),
                );
            }
        } else {
            destination.fill(0);
        }
        Ok(())
    }
}

impl SectorWriter for SyntheticDisk {
    fn write_sector(&mut self, lba: u32, source: &[u8; 512]) -> Result<(), Self::Error> {
        if lba >= self.volume_sectors {
            return Err(ReadError::MissingSector(lba));
        }
        self.written.insert(lba, *source);
        Ok(())
    }
}

/// `SyntheticDisk`用のboot sector。1面のFATは`fat_sectors` sectorで、
/// data領域（cluster 2）はLBA `32 + fat_sectors`から始まり、data
/// clusterは`data_clusters`個ある。cluster sizeは1 sector。
fn synthetic_boot_sector(fat_sectors: u32, data_clusters: u32) -> [u8; 512] {
    let mut boot = valid_boot_sector();
    boot[16] = 1;
    write_u32(&mut boot, 36, fat_sectors);
    write_u32(&mut boot, 32, 32 + fat_sectors + data_clusters);
    boot
}

fn write_u16(sector: &mut [u8; 512], offset: usize, value: u16) {
    sector[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn write_u32(sector: &mut [u8; 512], offset: usize, value: u32) {
    sector[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_partition(mbr: &mut [u8; 512], index: usize, partition_type: u8, start: u32, length: u32) {
    let offset = 446 + 16 * index;
    mbr[offset + 4] = partition_type;
    write_u32(mbr, offset + 8, start);
    write_u32(mbr, offset + 12, length);
}

fn valid_boot_sector() -> [u8; 512] {
    let mut boot = [0; 512];
    write_u16(&mut boot, 11, 512);
    boot[13] = 1;
    write_u16(&mut boot, 14, 32);
    boot[16] = 2;
    write_u16(&mut boot, 17, 0);
    write_u16(&mut boot, 19, 0);
    write_u16(&mut boot, 22, 0);
    write_u32(&mut boot, 32, 70_000);
    write_u32(&mut boot, 36, 128);
    write_u32(&mut boot, 44, 2);
    boot[510..512].copy_from_slice(&[0x55, 0xaa]);
    boot
}

fn write_fat_entry(sector: &mut [u8; 512], cluster: u32, value: u32) {
    write_u32(sector, (cluster * 4) as usize, value);
}

fn write_directory_entry(
    sector: &mut [u8; 512],
    index: usize,
    name: &[u8; 11],
    attributes: u8,
    first_cluster: u32,
    size: u32,
) {
    let offset = index * 32;
    sector[offset..offset + 11].copy_from_slice(name);
    sector[offset + 11] = attributes;
    write_u16(sector, offset + 20, (first_cluster >> 16) as u16);
    write_u16(sector, offset + 26, first_cluster as u16);
    write_u32(sector, offset + 28, size);
}

fn directory_fat() -> [u8; 512] {
    let mut fat = [0; 512];
    write_fat_entry(&mut fat, 2, 3);
    write_fat_entry(&mut fat, 3, 0x0fff_ffff);
    fat
}

/// write検証用の最小volume。`fat_count=1`、`fat_sectors=1`なので
/// data領域はlba 33から始まり、cluster `n`はlba `31 + n`。
/// fatはentry 0..=127だけを記述し、2(root)/4(HELLO)/5(SUBDIR)を
/// 使用済みとしてマークする。
fn writable_boot_sector() -> [u8; 512] {
    let mut boot = valid_boot_sector();
    write_u16(&mut boot, 14, 32);
    boot[16] = 1;
    write_u32(&mut boot, 36, 1);
    write_u32(&mut boot, 32, 66_000);
    boot
}

fn writable_fat() -> [u8; 512] {
    let mut fat = [0; 512];
    write_fat_entry(&mut fat, 2, 0x0fff_ffff);
    write_fat_entry(&mut fat, 4, 0x0fff_ffff);
    write_fat_entry(&mut fat, 5, 0x0fff_ffff);
    fat
}

/// root: [0]=HELLO.TXT(cluster 4, 11B), [1]=SUBDIR(cluster 5),
/// [2]=終端。cluster 3と6以降はfree。
fn writable_sectors() -> [(u32, [u8; 512]); 10] {
    let mut root = [0; 512];
    write_directory_entry(&mut root, 0, b"HELLO   TXT", 0x20, 4, 11);
    write_directory_entry(&mut root, 1, b"SUBDIR     ", 0x10, 5, 0);

    let mut hello = [0; 512];
    hello[..11].copy_from_slice(b"hello world");

    let mut subdir = [0; 512];
    write_directory_entry(&mut subdir, 0, b".          ", 0x10, 5, 0);
    write_directory_entry(&mut subdir, 1, b"..         ", 0x10, 2, 0);

    [
        (0, writable_boot_sector()),
        (32, writable_fat()),
        (33, root),
        (34, [0; 512]),
        (35, hello),
        (36, subdir),
        (37, [0; 512]),
        (38, [0; 512]),
        (39, [0; 512]),
        (40, [0; 512]),
    ]
}

fn mounted_writable_fixture() -> Fat32<MemoryReader<10>> {
    Fat32::mount(MemoryReader::with_sectors(writable_sectors())).unwrap()
}

/// FSInfo sector。`unknown`ならfree/nextを規定の「不明」値、違えば
/// 正しい形だが内容の古い値を持たせる。
fn fsinfo_sector(unknown: bool) -> [u8; 512] {
    let mut sector = [0; 512];
    write_u32(&mut sector, 0, 0x4161_5252);
    write_u32(&mut sector, 484, 0x6141_7272);
    write_u32(&mut sector, 488, if unknown { 0xffff_ffff } else { 61 });
    write_u32(&mut sector, 492, if unknown { 0xffff_ffff } else { 3 });
    write_u32(&mut sector, 508, 0xaa55_0000);
    sector
}

/// BPBがsector 1をFSInfoとして指すwritable fixture。
fn mounted_fsinfo_fixture(fsinfo: [u8; 512]) -> Fat32<MemoryReader<11>> {
    let base = writable_sectors();
    let mut boot = base[0].1;
    write_u16(&mut boot, 48, 1);
    let mut sectors = [(0, [0; 512]); 11];
    sectors[0] = (0, boot);
    sectors[1] = (1, fsinfo);
    sectors[2..].copy_from_slice(&base[1..]);
    Fat32::mount(MemoryReader::with_sectors(sectors)).unwrap()
}

fn sector_of<const N: usize>(fs: &Fat32<MemoryReader<N>>, lba: u32) -> &[u8; 512] {
    &fs.reader
        .sectors
        .iter()
        .find(|(sector_lba, _)| *sector_lba == lba)
        .unwrap()
        .1
}

/// rootに`SUBDIR`（cluster 5）を持ち、その中に`NOTE.TXT`（cluster 6）を
/// 持つfixture。`.`と`..`は列挙から除外されることを確認するために入れる。
fn mounted_nested_fixture() -> Fat32<MemoryReader<5>> {
    let mut fat = [0; 512];
    write_fat_entry(&mut fat, 2, 0x0fff_ffff);
    write_fat_entry(&mut fat, 5, 0x0fff_ffff);
    write_fat_entry(&mut fat, 6, 0x0fff_ffff);

    let mut root_cluster = [0; 512];
    write_directory_entry(&mut root_cluster, 0, b"SUBDIR     ", 0x10, 5, 0);
    write_directory_entry(&mut root_cluster, 1, b"HELLO   TXT", 0x20, 4, 0);

    let mut subdir = [0; 512];
    write_directory_entry(&mut subdir, 0, b".          ", 0x10, 5, 0);
    write_directory_entry(&mut subdir, 1, b"..         ", 0x10, 2, 0);
    write_directory_entry(&mut subdir, 2, b"NOTE    TXT", 0x20, 6, 11);

    let mut data = [0; 512];
    data[..11].copy_from_slice(b"nested note");

    Fat32::mount(MemoryReader::with_sectors([
        (0, valid_boot_sector()),
        (32, fat),
        (288, root_cluster),
        (291, subdir),
        (292, data),
    ]))
    .unwrap()
}

/// 1 clusterが2 sector（32 slot）のvolume。`fat_count=1`、`fat_sectors=1`で
/// data領域はlba 33から始まり、cluster `n`はlba `33 + 2 * (n - 2)`からの
/// 2 sectorである。rootはcluster 2（lba 33と34）の1 clusterだけを持つ。
/// cluster 3（lba 35と36）はfreeで、最初に確保される。
fn mounted_two_sector_cluster_fixture(
    first: [u8; 512],
    second: [u8; 512],
) -> Fat32<MemoryReader<6>> {
    let mut boot = valid_boot_sector();
    boot[13] = 2;
    boot[16] = 1;
    write_u32(&mut boot, 36, 1);
    write_u32(&mut boot, 32, 33 + 2 * 65_600);
    let mut fat = [0; 512];
    write_fat_entry(&mut fat, 2, 0x0fff_ffff);
    Fat32::mount(MemoryReader::with_sectors([
        (0, boot),
        (32, fat),
        (33, first),
        (34, second),
        (35, [0; 512]),
        (36, [0; 512]),
    ]))
    .unwrap()
}

/// `count`個の8.3名（`E00.TXT`から）を`sector`のslot 0から並べる。
fn short_entries(count: usize) -> [u8; 512] {
    let mut sector = [0; 512];
    for index in 0..count {
        let mut name = *b"E00     TXT";
        name[1] = b'0' + (index / 10) as u8;
        name[2] = b'0' + (index % 10) as u8;
        write_directory_entry(&mut sector, index, &name, 0x20, 0, 0);
    }
    sector
}

/// rootのcluster 2が次のclusterとして自分自身を指し、16個のrecordが
/// すべて使われたvolume。終端印も空きslotも無いため、chainを歩くloopは
/// volumeのcluster数の上限まで回る。
fn mounted_cyclic_directory_fixture() -> Fat32<MemoryReader<3>> {
    let mut fat = [0; 512];
    write_fat_entry(&mut fat, 2, 2);
    Fat32::mount(MemoryReader::with_sectors([
        (0, valid_boot_sector()),
        (32, fat),
        (288, short_entries(16)),
    ]))
    .unwrap()
}

/// directory recordの`index`番目が持つfirst_cluster（上位と下位の16 bit）。
fn record_cluster(sector: &[u8; 512], index: usize) -> u32 {
    let offset = index * 32;
    (u32::from(read_u16(sector, offset + 20)) << 16) | u32::from(read_u16(sector, offset + 26))
}

/// `short_name`に対するLFN checksum record列を`sector`の`index`以降へ
/// 書く。disk上は最終chunkから順に並ぶ。
fn write_lfn_records(sector: &mut [u8; 512], index: usize, name: &str, short_name: &[u8; 11]) {
    let chars: Vec<u16> = name.encode_utf16().collect();
    let chunks = chars.len().div_ceil(13);
    let checksum = lfn_checksum(short_name);
    for chunk in 0..chunks {
        // disk上は末尾chunk（seq=N, `0x40`flag付き）から並ぶ。seq `s`の
        // recordはnameの`(s-1)*13`文字目からの13文字を保持する。
        let seq = (chunks - chunk) as u8;
        let record = &mut sector[(index + chunk) * 32..(index + chunk) * 32 + 32];
        record[0] = if chunk == 0 { seq | 0x40 } else { seq };
        record[11] = 0x0f;
        record[13] = checksum;
        for position in 0..13 {
            let ch_index = (seq as usize - 1) * 13 + position;
            // name直後の`0x0000`終端、その後は`0xffff`で埋める。
            let ch = if ch_index == chars.len() {
                0x0000
            } else {
                chars.get(ch_index).copied().unwrap_or(0xffff)
            };
            let offset = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30][position];
            record[offset..offset + 2].copy_from_slice(&ch.to_le_bytes());
        }
    }
}

/// rootに`Long File Name.txt`（chain 4→5）を持つwritable fixture。
/// LFN record 2個とshort entryがindex 0..=2に並び、index 3は終端。
/// cluster 6以降はfree。
fn mounted_unlink_lfn_fixture() -> Fat32<MemoryReader<7>> {
    let mut fat = writable_fat();
    write_fat_entry(&mut fat, 4, 5);

    let mut root = [0; 512];
    write_lfn_records(&mut root, 0, "Long File Name.txt", b"LONGFI~1TXT");
    write_directory_entry(&mut root, 2, b"LONGFI~1TXT", 0x20, 4, 13);

    let mut data_a = [0; 512];
    data_a[..7].copy_from_slice(b"long da");
    let mut data_b = [0; 512];
    data_b[..6].copy_from_slice(b"ta end");

    Fat32::mount(MemoryReader::with_sectors([
        (0, writable_boot_sector()),
        (32, fat),
        (33, root),
        (34, [0; 512]),
        (35, data_a),
        (36, data_b),
        (37, [0; 512]),
    ]))
    .unwrap()
}
