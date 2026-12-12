//! FAT32の書き込み経路のfuzz harness。
//!
//! `fat32` targetはmountと読み出しまでを試す。こちらは入力から復元したvolumeへ
//! fileとdirectoryの作成、書き込み、rename、削除を順に流し、kernelがvolumeを
//! 書き換える経路を検査する。作る名前には、LFN名の上限である255 byteのものも
//! 含める。1 cluster 1 sectorのvolumeでは、その二つ目を置くためにdirectoryへ
//! 新しいclusterを二つつなぐ。
//!
//! 入力は「little-endianの4 byte LBAと512 byteのsector」の繰り返しで、recordに
//! 無いsectorは0として読む。FAT32はdata cluster数が65,525以上でなければならず、
//! 1 cluster 1 sectorでもvolumeは約32 MiBになる。使っているsectorだけを入力に
//! 載せれば、既定の128 KiBの入力上限の中で、boot sector、FSInfo、2面のFAT、
//! directory、file dataのどこへでも変異が届く。
//!
//! 同じLBAのrecordが複数あれば最初のものを使い、516 byteに満たない末尾の断片は
//! 捨てる。挿入や削除の変異は、そこから後ろのrecordの境界をずらす。ずれたrecordは
//! sectorの中身（多くは0）をLBAとして読む。後のrecordを優先すると、それがLBA 0の
//! boot sectorを上書きし、ほとんどの入力がmountで止まってしまう。
//!
//! 書き込んだsectorはmemory上のmapへすべて残す。小さな操作が大量のsectorを書く
//! 増幅は、allocation上限（`--alloc-cap`）の超過としてfindingになる。
//!
//! 操作列の後で、kernelが書いたsectorが、mountしたboot sectorのBPBから求めた
//! 領域に収まるかを確かめる。書いてよいのは、FSInfo（BPBが予約領域内を指し、
//! 元の中身がFSInfoか0だけのsector）、全面のFAT、data clusterだけである。
//! boot sector、backup boot sector、MBR、volumeの外、volume末尾のcluster一つに
//! 満たない端数への書き込みは、panicとしてfindingになる。kernelが書いたFAT
//! sectorの位置で面の中身が食い違う場合（一面だけへの書き込みや、一面の範囲を
//! 越えたentryの書き込み）もfindingになる。
//!
//! 操作の前にdosfstoolsの`fsck.fat -n`が受け入れたvolumeは、操作の後にもう一度
//! `fsck.fat`で調べ、問題が報告されればfindingになる。kernelとは別の実装で、
//! clusterの漏れやdirectory entryの破損を見つけるためである。終了codeが0でも、
//! 自動では直さない問題（LFNのchecksumの不一致など）の報告は問題として扱う。
//! ただし、終端印（先頭byteが0のrecord）より後ろに生きたrecordを持つdirectoryが
//! あるvolumeは比べない。FATの仕様とkernelは終端印より後ろを空きとして読むが、
//! `fsck.fat`はそこにあるentryも生きたentryとして読むためである。大きすぎる
//! volume（[`FSCK_MAX_SECTORS`]超）も比べない。
//!
//! `fsck.fat`が操作の前に受け入れたvolumeでは、操作の途中も確かめる。harnessが
//! 作ったfileとdirectoryは最後にすべて消すため、操作の後の`fsck.fat`は、
//! 作られたentryの中身（sizeとcluster chainの長さ、`.`と`..`、LFN）を見られない。
//! そこでentryを作ってrenameし終えた時点のvolumeも`fsck.fat`で調べる。同じ時点で、
//! harnessのentryへの操作がすべて成功したことと、書いた中身をkernelがそのとおりに
//! 読み直せることも求める。正しいvolumeでは失敗する理由が無いためである。
//! harnessが使う名前（[`HARNESS_NAMES`]）が元からあるvolumeでは、この二つを
//! 求めない。元からあるfileも、上書きと追記の後にkernelへ読み直させ、元の中身へ
//! 同じ書き込みをした結果と比べる。

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use minios_kernel::storage::fat32::{Fat32, FatError};
use minios_kernel::storage::{SectorReader, SectorWriter};

/// sectorの大きさ。kernelのFAT32は512 byte sectorだけを扱う。
const SECTOR: usize = 512;
/// 入力1 recordの大きさ（LBAとsector）。
const RECORD: usize = 4 + SECTOR;
/// volumeに元からあるentryのうち、読み書きと削除を試す数の上限。
const DISCOVER_MAX: usize = 16;
/// harnessが`FUZZDIR`に作るfileの数。`.`と`..`を合わせると1 sectorの16 recordを
/// 超え、directoryは次のsector（1 cluster 1 sectorのvolumeでは次のcluster）へ伸びる。
const FUZZDIR_FILES: usize = 20;
/// harnessが書くfileの中身の長さ。512 byte sectorを三つにまたがる。
const PAYLOAD_LEN: usize = 1300;
/// 既存のfileへ書く長さ。sectorの境界をまたぐ。
const PATCH_LEN: usize = 700;
/// harnessが`FUZZDIR`に作る、255 byteの名前を持つfile。名前の書き出しと中身の
/// 組で、名前は[`very_long_name`]で伸ばす。
const VERY_LONG_FILES: [(&str, &[u8]); 2] = [("First", b"first"), ("Second", b"second")];
/// harnessが作るentryのうち、rootへ置く名前。どれかが元からあるvolumeでは、
/// harnessのentryへの操作が失敗しても、書いた中身を読み直せなくても、
/// findingにしない。
const HARNESS_NAMES: [&str; 6] = [
    "NEW.TXT",
    "A long file name.txt",
    "FUZZDIR",
    "RENAMED",
    "Another long name.txt",
    "Moved Sub Dir",
];
/// 元からあるfileのうち、書き込みの前後で中身を比べる大きさの上限(bytes)。
/// 比べるにはfileを丸ごとmemoryへ読む。変異したBPBは1 clusterを64 KiBにも
/// できるため、少ないFAT entryでも大きなfileになり得る。
const VERIFY_MAX_FILE: u32 = 64 * 1024;
/// 操作の前後を`fsck.fat`で比べるvolumeの大きさの上限（sector数、512 MiB）。
/// BPBを変異させた入力は大きなvolumeを宣言でき、`fsck.fat`はFATを丸ごと読む。
/// 組み込みseedは70,000 sector、corpusのpartitionは278,528 sectorである。
const FSCK_MAX_SECTORS: u64 = 1 << 20;

/// 入力のrecord列から復元したvolume。
#[derive(Debug, Default)]
pub(super) struct SparseVolume {
    sectors: BTreeMap<u32, [u8; SECTOR]>,
    /// kernelが書いたsectorのLBA。
    written: BTreeSet<u32>,
    /// kernelが最後に読んだsectorのLBA。
    last_read: Option<u32>,
}

impl SparseVolume {
    /// record列を読む。同じLBAは最初のrecordを使い、末尾の断片は捨てる。
    pub(super) fn from_records(bytes: &[u8]) -> Self {
        let mut sectors = BTreeMap::new();
        for record in bytes.as_chunks::<RECORD>().0 {
            let (lba, sector) = record.split_at(4);
            let lba = u32::from_le_bytes(lba.try_into().expect("4-byte LBA"));
            sectors
                .entry(lba)
                .or_insert_with(|| sector.try_into().expect("512-byte sector"));
        }
        Self {
            sectors,
            ..Self::default()
        }
    }

    /// `lba`の今の中身。recordに無いsectorは0である。
    fn sector(&self, lba: u32) -> [u8; SECTOR] {
        self.sectors.get(&lba).copied().unwrap_or([0; SECTOR])
    }
}

/// mountしたvolumeのうち、kernelが書いてよいsector。
#[derive(Debug)]
struct Layout {
    /// BPBが予約領域内のsectorをFSInfoとして指し、その元の中身がFSInfoか
    /// 0だけの未初期化sectorであれば、そのLBA。
    fsinfo: Option<u64>,
    /// 全面のFAT。
    fat: Range<u64>,
    /// FAT一面のsector数。
    fat_sectors: u64,
    /// data cluster。volumeの末尾にcluster一つに満たないsectorが余れば、
    /// それは含まない。
    data: Range<u64>,
    /// boot sectorのLBA。partitionがあればその先頭である。
    boot: u64,
    /// volumeの最後のsectorの次のLBA（BPBのsector数で決まる）。
    end: u64,
    /// root directoryの先頭cluster。
    root_cluster: u32,
    /// 1 clusterのsector数。
    sectors_per_cluster: u64,
}

impl Layout {
    /// `volume`をmountし、kernelが読んだboot sectorのBPBから領域を求める。
    /// mountが最後に読むsectorがboot sectorである（LBA 0がMBRなら、次に
    /// partitionの先頭を読む）。mountできなければ`None`を返す。
    ///
    /// kernelの計算を借りず、BPBのfieldから直接求める。mountが受理したBPB
    /// なので、値の範囲はkernelが検査済みである。
    fn of_mount(volume: &mut SparseVolume) -> Option<Self> {
        Fat32::mount(&mut *volume).ok()?;
        let boot = volume.last_read?;
        let bpb = volume.sector(boot);
        let u16_at = |offset: usize| u64::from(u16::from_le_bytes([bpb[offset], bpb[offset + 1]]));
        let u32_at = |offset: usize| {
            u64::from(u32::from_le_bytes(
                bpb[offset..offset + 4].try_into().expect("4 bytes"),
            ))
        };
        let start = u64::from(boot);
        let sectors_per_cluster = u64::from(bpb[13]);
        let reserved = u16_at(14);
        let volume_sectors = match u16_at(19) {
            0 => u32_at(32),
            sectors => sectors,
        };
        let fat_start = start + reserved;
        let fat_sectors = u32_at(36);
        let data_start = fat_start + u64::from(bpb[16]) * fat_sectors;
        let clusters = (start + volume_sectors - data_start) / sectors_per_cluster;
        let fsinfo = u16_at(48);
        let fsinfo = (fsinfo != 0 && fsinfo < reserved)
            .then_some(start + fsinfo)
            .filter(|lba| {
                u32::try_from(*lba).is_ok_and(|lba| {
                    let sector = volume.sector(lba);
                    sector[..4] == *b"RRaA" || sector.iter().all(|byte| *byte == 0)
                })
            });
        Some(Self {
            fsinfo,
            fat: fat_start..data_start,
            fat_sectors,
            data: data_start..data_start + clusters * sectors_per_cluster,
            boot: start,
            end: start + volume_sectors,
            root_cluster: u32::from_le_bytes(bpb[44..48].try_into().expect("4 bytes")),
            sectors_per_cluster,
        })
    }

    /// 操作の前後のvolumeを`fsck.fat`で比べられるか。volumeが
    /// [`FSCK_MAX_SECTORS`]以下で、終端印より後ろに生きたrecordを持つ
    /// directoryが無いことを求める。
    fn fsck_comparable(&self, volume: &SparseVolume) -> bool {
        self.end - self.boot <= FSCK_MAX_SECTORS && !self.has_records_past_an_end_marker(volume)
    }

    /// rootから辿れるdirectoryのどれかが、終端印（先頭byteが0のrecord）より
    /// 後ろに、先頭byteが0でないrecordを持つか。FATの仕様とkernelは終端印より
    /// 後ろを空きとして読み、新しいentryで上書きする。`fsck.fat`はそこにある
    /// entryも生きたentryとして読むため、上書きされたentryのclusterを漏れと
    /// して報告してしまう。
    ///
    /// 各clusterは一度だけ読む。dataの全clusterを1 bitずつの表で覚えるので、
    /// 変異したFATがどう繋がっていても、手間と確保はcluster数で抑えられる。
    fn has_records_past_an_end_marker(&self, volume: &SparseVolume) -> bool {
        let clusters = (self.data.end - self.data.start) / self.sectors_per_cluster;
        let mut seen = vec![0u64; clusters.div_ceil(64) as usize];
        let mut mark = |cluster: u32| {
            let index = u64::from(cluster) - 2;
            let (word, bit) = ((index / 64) as usize, 1 << (index % 64));
            let fresh = seen[word] & bit == 0;
            seen[word] |= bit;
            fresh
        };
        if !self.is_data_cluster(self.root_cluster) {
            return false;
        }
        mark(self.root_cluster);
        let mut directories = vec![self.root_cluster];
        while let Some(first) = directories.pop() {
            let mut ended = false;
            let mut cluster = first;
            loop {
                let start = self.data.start + u64::from(cluster - 2) * self.sectors_per_cluster;
                for lba in start..start + self.sectors_per_cluster {
                    let sector =
                        volume.sector(u32::try_from(lba).expect("the data is inside the volume"));
                    for record in sector.as_chunks::<32>().0 {
                        if record[0] == 0 {
                            ended = true;
                        } else if ended {
                            return true;
                        } else if record[0] != 0xe5
                            && record[0] != b'.'
                            && record[11] != 0x0f
                            && record[11] & 0x10 != 0
                        {
                            let child = u32::from(u16::from_le_bytes([record[20], record[21]]))
                                << 16
                                | u32::from(u16::from_le_bytes([record[26], record[27]]));
                            if self.is_data_cluster(child) && mark(child) {
                                directories.push(child);
                            }
                        }
                    }
                }
                match self.next_cluster(volume, cluster) {
                    Some(next) if mark(next) => cluster = next,
                    _ => break,
                }
            }
        }
        false
    }

    /// `cluster`がdata clusterの番号か。
    fn is_data_cluster(&self, cluster: u32) -> bool {
        let clusters = (self.data.end - self.data.start) / self.sectors_per_cluster;
        cluster >= 2 && u64::from(cluster - 2) < clusters
    }

    /// 第1 FATが`cluster`の次として記すcluster。chainの終わりや、data clusterで
    /// ない値なら`None`を返す。
    fn next_cluster(&self, volume: &SparseVolume, cluster: u32) -> Option<u32> {
        let offset = u64::from(cluster) * 4;
        let lba = u32::try_from(self.fat.start + offset / SECTOR as u64).ok()?;
        let at = (offset % SECTOR as u64) as usize;
        let entry = u32::from_le_bytes(volume.sector(lba)[at..at + 4].try_into().expect("4 bytes"));
        let next = entry & 0x0fff_ffff;
        self.is_data_cluster(next).then_some(next)
    }

    /// kernelが書いたsectorのうち、書いてよい領域の外にある最初のLBA。
    fn first_stray_write(&self, written: &BTreeSet<u32>) -> Option<u32> {
        written.iter().copied().find(|lba| {
            let lba = u64::from(*lba);
            self.fsinfo != Some(lba) && !self.fat.contains(&lba) && !self.data.contains(&lba)
        })
    }

    /// kernelが書いたFAT sectorのうち、同じ位置の中身が面によって違う最初の
    /// LBA。kernelはFATの1 sectorを書き換えるたびに、全面の同じ位置へ同じ
    /// 内容を書く。一面だけへの書き込みや、FAT一面の範囲を越えて隣の面へ
    /// はみ出した書き込みは、ここで食い違う。
    fn first_unmirrored_fat_write(&self, volume: &SparseVolume) -> Option<u32> {
        let sector =
            |lba: u64| volume.sector(u32::try_from(lba).expect("the FAT is inside the volume"));
        volume.written.iter().copied().find(|lba| {
            let lba = u64::from(*lba);
            if !self.fat.contains(&lba) {
                return false;
            }
            let first = self.fat.start + (lba - self.fat.start) % self.fat_sectors;
            let content = sector(first);
            (first..self.fat.end)
                .step_by(self.fat_sectors as usize)
                .any(|copy| sector(copy) != content)
        })
    }
}

/// `Fat32`はbackendを所有するため、可変参照へtraitを実装する。testは操作列の
/// 後でvolumeの中身を直接読める。
impl SectorReader for &mut SparseVolume {
    type Error = Infallible;

    fn read_sector(&mut self, lba: u32, destination: &mut [u8; 512]) -> Result<(), Infallible> {
        *destination = self.sector(lba);
        self.last_read = Some(lba);
        Ok(())
    }
}

impl SectorWriter for &mut SparseVolume {
    fn write_sector(&mut self, lba: u32, source: &[u8; 512]) -> Result<(), Infallible> {
        self.sectors.insert(lba, *source);
        self.written.insert(lba);
        Ok(())
    }
}

/// `(LBA, 内容)`の列を入力のrecord列へ直す。0だけのsectorは、載せなくても
/// 同じ値に読めるため省く。
fn encode_records<'a>(sectors: impl IntoIterator<Item = (u32, &'a [u8; SECTOR])>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (lba, sector) in sectors {
        if sector.iter().any(|byte| *byte != 0) {
            bytes.extend_from_slice(&lba.to_le_bytes());
            bytes.extend_from_slice(sector);
        }
    }
    bytes
}

/// 組み込みseed。QEMU検査がkernelへ渡すdisk imageで、partitionを持たず、
/// 1 clusterが1 sectorである。`DOCS`のsubdirectory、LFN名のfile、2面のFATを持つ。
pub(super) fn builtin_seed() -> Vec<u8> {
    let sectors = crate::disk::used_sectors(&[]);
    encode_records(sectors.iter().map(|(lba, sector)| (*lba, sector)))
}

/// fuzz入力から復元したvolumeへ操作列を流す。操作が返すerrorは無視する。
/// kernelがFSInfo、FAT、data cluster以外のsectorを書くか、書いたFAT sectorの
/// 位置で面の中身が食い違えばpanicする。操作の前に`fsck.fat`が受け入れた
/// volumeを、harnessのentryがそろった途中か操作の後の`fsck.fat`が拒んでも、
/// 書いた中身をkernelが読み直せなくてもpanicする。
pub(super) fn execute(bytes: &[u8]) {
    let mut volume = SparseVolume::from_records(bytes);
    let Some(layout) = Layout::of_mount(&mut volume) else {
        return;
    };
    let verify = layout.fsck_comparable(&volume) && fsck_volume(&volume, &layout).is_ok();
    let _ = run_script(&mut volume, verify, |volume| {
        if verify && let Err(report) = fsck_volume(volume, &layout) {
            panic!(
                "fsck.fat accepted the volume before the operations but not while the harness's entries exist:\n{report}"
            );
        }
    });
    if let Some(lba) = layout.first_stray_write(&volume.written) {
        panic!(
            "the kernel wrote sector {lba}, outside the FSInfo, FAT and data regions: {layout:?}"
        );
    }
    if let Some(lba) = layout.first_unmirrored_fat_write(&volume) {
        panic!("the kernel wrote FAT sector {lba}, but the FAT copies differ there: {layout:?}");
    }
    if verify && let Err(report) = fsck_volume(&volume, &layout) {
        panic!("fsck.fat accepted the volume before the operations but not after them:\n{report}");
    }
}

/// `fsck.fat`のpath。見つからなければpanicする。fuzzのrunnerは始める前に
/// 見つかることを確かめるので、このpanicはtestが直接呼んだときにだけ起きる。
fn fsck_program() -> &'static Path {
    static PROGRAM: OnceLock<Option<PathBuf>> = OnceLock::new();
    PROGRAM
        .get_or_init(crate::disk::find_fsck)
        .as_deref()
        .unwrap_or_else(|| panic!("{}", crate::tools::missing_fsck_message()))
}

/// volumeをboot sectorから始まるimageとしてtemp dirへ書き、`fsck.fat -n`で
/// 調べる。問題があれば`fsck.fat`の報告を返す。imageは調べ終えたら消す。
fn fsck_volume(volume: &SparseVolume, layout: &Layout) -> Result<(), String> {
    let first = u32::try_from(layout.boot).expect("the boot sector was read by its LBA");
    let sectors = volume
        .sectors
        .range(first..)
        .map(|(lba, sector)| (u64::from(*lba) - layout.boot, sector));
    let image = crate::disk::DiskImage::from_sectors(layout.end - layout.boot, sectors)
        .unwrap_or_else(|error| panic!("could not write the volume for fsck.fat: {error}"));
    crate::disk::fsck_with(fsck_program(), image.path())
}

type Volume<'a> = Fat32<&'a mut SparseVolume>;

/// 作成と更新の日時を書く経路も通すための固定の時計（2023-11-14T22:13:20Z）。
fn fixed_clock() -> Option<u64> {
    Some(1_700_000_000_000)
}

/// harness自身が作るentryへの操作のうち、失敗したものを記録する。
#[derive(Debug, Default)]
struct Steps(Vec<&'static str>);

impl Steps {
    fn expect(&mut self, step: &'static str, succeeded: bool) {
        if !succeeded {
            self.0.push(step);
        }
    }
}

/// mountしたvolumeへ一連の操作を流し、harness自身のentryへの操作のうち
/// 失敗したものの名前を返す。mountできなければ`None`を返す。
///
/// volumeに元からあるentryへの操作（読み書き、renameして戻す、削除）は、壊れた
/// volumeでは失敗するのが正しいため、結果を見ない。harnessが作るentryへの
/// 操作は、正しいvolumeなら成功するはずである。testはseedでこの一覧が空に
/// なることを確かめ、変異がその先の経路まで届く起点になっていることを保証する。
///
/// `verify`は、操作の前に`fsck.fat`がvolumeを受け入れたことを示す。立っていれば
/// 元からあるfileを書き込みの後に読み直して比べる。harnessのentryを作って
/// renameし終えた時点では、harnessの名前が元のvolumeに無ければ、そこまでの
/// 操作の成功と、harnessのfileの読み直しも求める。食い違えばpanicする。
/// `midpoint`は、その時点のvolumeを受け取る。harnessのentryは最後に消える
/// ため、entryがそろったvolumeを調べられるのはここだけである。
fn run_script(
    volume: &mut SparseVolume,
    verify: bool,
    midpoint: impl FnOnce(&SparseVolume),
) -> Option<Vec<&'static str>> {
    let payload = script_payload();
    let mut steps = Steps::default();
    let (files, dirs) = {
        let mut fs = Fat32::mount(&mut *volume).ok()?.with_clock(fixed_clock);
        let fresh = HARNESS_NAMES
            .iter()
            .all(|name| matches!(fs.stat(name), Err(FatError::NotFound)));
        let (files, dirs) = discover(&mut fs);
        exercise_existing(&mut fs, &files, &dirs, &payload, verify);
        create_own_entries(&mut fs, &mut steps, &payload);
        rename_own_entries(&mut fs, &mut steps);
        if verify && fresh {
            if !steps.0.is_empty() {
                panic!(
                    "the kernel failed these steps on a volume fsck.fat accepted: {:?}",
                    steps.0
                );
            }
            if let Some(path) = first_misread_own_file(&mut fs, &payload) {
                panic!("the kernel read back {path} differently from what the harness wrote");
            }
        }
        (files, dirs)
    };
    midpoint(volume);
    let mut fs = Fat32::mount(&mut *volume).ok()?.with_clock(fixed_clock);
    rename_existing_and_back(&mut fs, &files, &dirs);
    remove_all(&mut fs, &mut steps, &files, &dirs);
    let _ = fs.for_each_entry("", |_| {});
    Some(steps.0)
}

/// rootと、rootの直下のdirectoryにあるentryを最大`DISCOVER_MAX`個集め、fileと
/// directoryのpathに分ける。directoryは親が子より先に並ぶ。
fn discover(fs: &mut Volume<'_>) -> (Vec<String>, Vec<String>) {
    let mut found: Vec<(String, bool)> = Vec::new();
    let _ = fs.for_each_entry("", |entry| {
        if found.len() < DISCOVER_MAX {
            found.push((entry.name().to_owned(), entry.is_directory()));
        }
    });
    let roots: Vec<String> = found
        .iter()
        .filter(|(_, directory)| *directory)
        .map(|(path, _)| path.clone())
        .collect();
    for root in roots {
        let _ = fs.for_each_entry(&root, |entry| {
            if found.len() < DISCOVER_MAX {
                found.push((format!("{root}/{}", entry.name()), entry.is_directory()));
            }
        });
    }
    let (dirs, files): (Vec<_>, Vec<_>) = found.into_iter().partition(|(_, directory)| *directory);
    (
        files.into_iter().map(|(path, _)| path).collect(),
        dirs.into_iter().map(|(path, _)| path).collect(),
    )
}

/// 既存のfileを読み、途中を上書きし、末尾へ追記する。directoryは属性とentryを
/// 読み、最初のdirectoryには8.3名とLFN名のfileを作って消す。
///
/// `verify`が立っていれば、[`VERIFY_MAX_FILE`]以下のfileは書き込みの後に
/// 読み直し、元の中身へ同じ上書きと追記をした結果と違えばpanicする。
fn exercise_existing(
    fs: &mut Volume<'_>,
    files: &[String],
    dirs: &[String],
    payload: &[u8],
    verify: bool,
) {
    let patch = &payload[..PATCH_LEN];
    let mut buffer = [0u8; 1024];
    for path in files {
        let _ = fs.stat(path);
        let original = if verify {
            read_whole(fs, path, VERIFY_MAX_FILE)
        } else {
            let _ = fs.read_file(path, |_| {});
            None
        };
        let Ok(mut file) = fs.open_file(path) else {
            continue;
        };
        let _ = fs.modified_of(&file);
        let middle = file.size() / 2;
        let _ = fs.read_range(&file, u64::from(middle), &mut buffer);
        let patched = fs.write_range(&mut file, u64::from(middle), patch);
        let end = u64::from(file.size());
        let appended = fs.write_range(&mut file, end, patch);
        if let Some(original) = original
            && matches!(patched, Ok(PATCH_LEN))
            && matches!(appended, Ok(PATCH_LEN))
        {
            let expected = patch_and_append(original, middle as usize, patch);
            if read_whole(fs, path, expected.len() as u32).as_ref() != Some(&expected) {
                panic!("the kernel read back {path} differently from what the harness wrote");
            }
        }
    }
    for path in dirs {
        let _ = fs.stat(path);
        let _ = fs.entry_at(path, 1);
    }
    if let Some(dir) = dirs.first() {
        for name in ["IN.TXT", "Fuzz long name.txt"] {
            let path = format!("{dir}/{name}");
            if let Ok(mut file) = fs.create_file(&path) {
                let _ = fs.write_range(&mut file, 0, &payload[..PATCH_LEN]);
            }
            let _ = fs.unlink_file(&path);
        }
    }
}

/// `path`のfileを先頭から最後まで読み、`max` byte以下なら中身を返す。読めない
/// か、`max`を超えれば`None`を返す。大きなfileも最後まで読むが、memoryへは
/// `max` byteまでしか溜めない。
fn read_whole(fs: &mut Volume<'_>, path: &str, max: u32) -> Option<Vec<u8>> {
    let mut content = Vec::new();
    let mut fits = true;
    fs.read_file(path, |chunk| {
        fits &= content.len() + chunk.len() <= max as usize;
        if fits {
            content.extend_from_slice(chunk);
        }
    })
    .ok()?;
    fits.then_some(content)
}

/// `content`の`middle` byte目からを`patch`で上書きし、末尾へ`patch`を足した
/// 中身。上書きが末尾を越えれば、その分だけ伸びる。
fn patch_and_append(mut content: Vec<u8>, middle: usize, patch: &[u8]) -> Vec<u8> {
    let end = middle + patch.len();
    if content.len() < end {
        content.resize(end, 0);
    }
    content[middle..end].copy_from_slice(patch);
    content.extend_from_slice(patch);
    content
}

/// harnessが書くdata。sectorの大きさ（512）で割り切れない長さと、251周期の
/// 値で、sectorやclusterのずれを中身の違いとして表す。
fn script_payload() -> Vec<u8> {
    (0..PAYLOAD_LEN).map(|index| (index % 251) as u8).collect()
}

/// `lead`で始まる255 byte（LFN名の上限）の名前。LFN recordを20個使い、8.3名の
/// recordと合わせて21 slotを占めるため、1 cluster 1 sectorのvolumeでは
/// 1 cluster（16 slot）に収まらない。
fn very_long_name(lead: &str) -> String {
    let mut name = format!("{lead} very long name ");
    while name.len() < 251 {
        name.push(char::from(b'0' + (name.len() % 10) as u8));
    }
    name.push_str(".txt");
    name
}

/// harnessのentryを作ってrenameし終えた時点で残るfileと、その中身。
fn own_file_contents(payload: &[u8]) -> Vec<(String, Vec<u8>)> {
    // `NEW.TXT`はpayloadを書いた後、2番目のsectorを先頭の512 byteで上書きした。
    let mut moved = payload.to_vec();
    moved[512..1024].copy_from_slice(&payload[..512]);
    let mut files = vec![
        ("RENAMED/MOVED.TXT".to_owned(), moved),
        ("Another long name.txt".to_owned(), b"long".to_vec()),
        // `F0.TXT`はrenameで`F1.TXT`を置き換えた。
        ("RENAMED/F1.TXT".to_owned(), vec![0]),
        (
            format!("RENAMED/{}", very_long_name("First")),
            b"first".to_vec(),
        ),
        // `Second`で始まる名前は`Third`で始まる名前へrenameした。
        (
            format!("RENAMED/{}", very_long_name("Third")),
            b"second".to_vec(),
        ),
    ];
    files.extend(
        (2..FUZZDIR_FILES).map(|index| (format!("RENAMED/F{index}.TXT"), vec![index as u8])),
    );
    files
}

/// harnessのfileのうち、書いた中身をkernelがそのとおりに読み直せない最初の
/// path。
fn first_misread_own_file(fs: &mut Volume<'_>, payload: &[u8]) -> Option<String> {
    own_file_contents(payload)
        .into_iter()
        .find(|(path, expected)| {
            read_whole(fs, path, expected.len() as u32).as_ref() != Some(expected)
        })
        .map(|(path, _)| path)
}

/// harness自身のfileとdirectoryを作って書く。
fn create_own_entries(fs: &mut Volume<'_>, steps: &mut Steps, payload: &[u8]) {
    let created = fs.create_file("NEW.TXT");
    steps.expect("create NEW.TXT", created.is_ok());
    if let Ok(mut file) = created {
        steps.expect(
            "write NEW.TXT",
            fs.write_range(&mut file, 0, payload).is_ok(),
        );
        // sector全体を覆う上書きは、read-modify-writeを省く別の経路を通る。
        steps.expect(
            "overwrite a whole sector of NEW.TXT",
            fs.write_range(&mut file, 512, &payload[..512]).is_ok(),
        );
    }
    // 8.3名は大文字と小文字を区別しないため、既存のfileを開き直す。
    // `create`は既存fileを長さ0へ切り詰めてchainを解放するので、同じ
    // payloadを書き直す。解放を漏らせばfsck.fatが未参照のclusterを見つける。
    let reopened = fs.create_file("new.txt");
    steps.expect(
        "truncate new.txt",
        reopened.as_ref().is_ok_and(|file| file.size() == 0),
    );
    if let Ok(mut file) = reopened {
        steps.expect(
            "rewrite NEW.TXT",
            fs.write_range(&mut file, 0, payload).is_ok(),
        );
        steps.expect(
            "overwrite a whole sector of the rewritten NEW.TXT",
            fs.write_range(&mut file, 512, &payload[..512]).is_ok(),
        );
    }
    let long = fs.create_file("A long file name.txt");
    steps.expect("create a long name", long.is_ok());
    if let Ok(mut file) = long {
        steps.expect(
            "write a long name",
            fs.write_range(&mut file, 0, b"long").is_ok(),
        );
    }
    steps.expect("create FUZZDIR", fs.create_dir("FUZZDIR").is_ok());
    steps.expect(
        "refuse FUZZDIR twice",
        matches!(fs.create_dir("FUZZDIR"), Err(FatError::Exists)),
    );
    for index in 0..FUZZDIR_FILES {
        let made = fs.create_file(&format!("FUZZDIR/F{index}.TXT"));
        steps.expect("create a file in FUZZDIR", made.is_ok());
        if let Ok(mut file) = made {
            steps.expect(
                "write a file in FUZZDIR",
                fs.write_range(&mut file, 0, &[index as u8]).is_ok(),
            );
        }
    }
    steps.expect(
        "create a long directory name",
        fs.create_dir("FUZZDIR/Sub Dir").is_ok(),
    );
    // 255 byteの名前は21 slotを使う。1 cluster 1 sectorのvolumeでは、二つ目を
    // 作るときdirectoryの末尾に3 slotしか残っておらず、新しいclusterを二つ
    // つなぐ。
    for (lead, content) in VERY_LONG_FILES {
        let made = fs.create_file(&format!("FUZZDIR/{}", very_long_name(lead)));
        steps.expect("create a very long name", made.is_ok());
        if let Ok(mut file) = made {
            steps.expect(
                "write a very long name",
                fs.write_range(&mut file, 0, content).is_ok(),
            );
        }
    }
}

/// harness自身のentryを、同じdirectory内と別directoryへrenameする。
fn rename_own_entries(fs: &mut Volume<'_>, steps: &mut Steps) {
    steps.expect(
        "move NEW.TXT into FUZZDIR",
        fs.rename("NEW.TXT", "FUZZDIR/MOVED.TXT").is_ok(),
    );
    steps.expect(
        "rename a long name",
        fs.rename("A long file name.txt", "Another long name.txt")
            .is_ok(),
    );
    steps.expect(
        "replace a file by rename",
        fs.rename("FUZZDIR/F0.TXT", "FUZZDIR/F1.TXT")
            .is_ok_and(|outcome| outcome.replaced.is_some()),
    );
    steps.expect("rename FUZZDIR", fs.rename("FUZZDIR", "RENAMED").is_ok());
    // 別のdirectoryへ移したdirectoryは`..`を新しい親（rootなら0）へ書き換える。
    steps.expect(
        "move a directory to the root",
        fs.rename("RENAMED/Sub Dir", "Moved Sub Dir").is_ok(),
    );
    steps.expect(
        "rename a very long name",
        fs.rename(
            &format!("RENAMED/{}", very_long_name("Second")),
            &format!("RENAMED/{}", very_long_name("Third")),
        )
        .is_ok(),
    );
    steps.expect(
        "refuse to move a directory into itself",
        matches!(
            fs.rename("RENAMED", "RENAMED/INNER"),
            Err(FatError::MoveIntoItself)
        ),
    );
}

/// 既存の最初のfileとdirectoryをrenameし、元の名前へ戻す。directoryは
/// harnessのdirectoryの中へ移すため、`..`の検証と書き換えを通る。
fn rename_existing_and_back(fs: &mut Volume<'_>, files: &[String], dirs: &[String]) {
    if let Some(file) = files.first() {
        let _ = fs.rename(file, "FIRST.BAK");
        let _ = fs.rename("FIRST.BAK", file);
    }
    if let Some(dir) = dirs.first() {
        let _ = fs.rename(dir, "RENAMED/DIR.BAK");
        let _ = fs.rename("RENAMED/DIR.BAK", dir);
    }
}

/// 既存のfileとdirectory（子から先に）、harness自身のentryを消す。
fn remove_all(fs: &mut Volume<'_>, steps: &mut Steps, files: &[String], dirs: &[String]) {
    steps.expect(
        "refuse to unlink a directory",
        matches!(fs.unlink_file("RENAMED"), Err(FatError::IsDirectory)),
    );
    steps.expect(
        "refuse to remove a file as a directory",
        matches!(
            fs.remove_dir("Another long name.txt"),
            Err(FatError::NotDirectory)
        ),
    );
    steps.expect(
        "refuse to remove a non-empty directory",
        matches!(fs.remove_dir("RENAMED"), Err(FatError::NotEmpty)),
    );
    for path in files {
        let _ = fs.unlink_file(path);
    }
    for path in dirs.iter().rev() {
        let _ = fs.remove_dir(path);
    }
    // `F0.TXT`はrenameで`F1.TXT`を置き換えたため、残りは`F1`からである。
    for index in 1..FUZZDIR_FILES {
        steps.expect(
            "unlink a file in RENAMED",
            fs.unlink_file(&format!("RENAMED/F{index}.TXT")).is_ok(),
        );
    }
    steps.expect(
        "unlink the moved file",
        fs.unlink_file("RENAMED/MOVED.TXT").is_ok(),
    );
    for lead in ["First", "Third"] {
        steps.expect(
            "unlink a very long name",
            fs.unlink_file(&format!("RENAMED/{}", very_long_name(lead)))
                .is_ok(),
        );
    }
    steps.expect("remove RENAMED", fs.remove_dir("RENAMED").is_ok());
    steps.expect(
        "remove the moved directory",
        fs.remove_dir("Moved Sub Dir").is_ok(),
    );
    steps.expect(
        "unlink the renamed long name",
        fs.unlink_file("Another long name.txt").is_ok(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// corpusにあるmkfs.fatのimage。MBRのpartition（LBA 2048から）の中にあり、
    /// 1 clusterが4 sectorである。組み込みseedと違うmountの経路とcluster内の
    /// sector送りを通す。
    fn corpus_seed() -> Vec<u8> {
        let path = crate::workspace_root().join("xtask/corpus/fat32-write/mbr-partition-spc4.bin");
        std::fs::read(&path).expect("the corpus holds the partitioned volume")
    }

    /// FATが4 sectorずつ2面、1 clusterが4 sectorで、volume（LBA 102まで）の
    /// 末尾に2 sectorの端数が余るlayout。FSInfoは持たない。
    fn small_layout() -> Layout {
        Layout {
            fsinfo: None,
            fat: 32..40,
            fat_sectors: 4,
            data: 40..100,
            boot: 0,
            end: 102,
            root_cluster: 2,
            sectors_per_cluster: 4,
        }
    }

    /// 組み込みseedの`DOCS`（cluster 4、LBA 1112）のslot `index`にある
    /// recordを`edit`で書き換えた入力。
    fn builtin_seed_with_docs_record(index: usize, edit: impl FnOnce(&mut [u8])) -> Vec<u8> {
        let mut volume = SparseVolume::from_records(&builtin_seed());
        let mut docs = volume.sector(1112);
        assert_eq!(&docs[..11], b".          ");
        edit(&mut docs[index * 32..(index + 1) * 32]);
        volume.sectors.insert(1112, docs);
        encode_records(volume.sectors.iter().map(|(lba, sector)| (*lba, sector)))
    }

    /// volumeのFATを一面分、上位4 bitを除いたentryの列として読む。
    fn fat_entries(volume: &mut SparseVolume, partition_start: u32, copy: u32) -> Vec<u32> {
        let mut sector = [0u8; SECTOR];
        let mut disk = &mut *volume;
        disk.read_sector(partition_start, &mut sector).unwrap();
        let reserved = u32::from(u16::from_le_bytes([sector[14], sector[15]]));
        let fat_sectors = u32::from_le_bytes(sector[36..40].try_into().unwrap());
        let start = partition_start + reserved + copy * fat_sectors;
        let mut entries = Vec::new();
        for lba in start..start + fat_sectors {
            disk.read_sector(lba, &mut sector).unwrap();
            entries.extend(
                sector
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|entry| u32::from_le_bytes(*entry) & 0x0fff_ffff),
            );
        }
        entries
    }

    #[test]
    fn records_keep_the_first_sector_for_each_lba_and_drop_a_partial_tail() {
        let mut bytes = encode_records([(7, &[1u8; SECTOR]), (9, &[0u8; SECTOR])]);
        // 0だけのsectorは載らない。
        assert_eq!(bytes.len(), RECORD);
        bytes.extend_from_slice(&encode_records([(7, &[2u8; SECTOR])]));
        bytes.extend_from_slice(&[0xff; RECORD - 1]);
        let mut volume = SparseVolume::from_records(&bytes);
        assert_eq!(volume.sectors.len(), 1);
        let mut disk = &mut volume;
        let mut sector = [0xaa; SECTOR];
        disk.read_sector(7, &mut sector).unwrap();
        assert_eq!(sector, [1; SECTOR]);
        disk.read_sector(9, &mut sector).unwrap();
        assert_eq!(sector, [0; SECTOR]);
    }

    #[test]
    fn the_partitioned_volume_in_the_corpus_mounts_with_its_tree() {
        let mut volume = SparseVolume::from_records(&corpus_seed());
        let mut fs = Fat32::mount(&mut volume).expect("mkfs.fat's volume mounts");
        let mut root = Vec::new();
        fs.for_each_entry("", |entry| root.push(entry.name().to_owned()))
            .unwrap();
        // volume labelと削除跡（mtoolsで消した`DELETED.TXT`）は並ばない。
        assert_eq!(
            root,
            [
                "DIR1",
                "Long name with spaces.txt",
                "BIG.BIN",
                "EMPTY.TXT",
                "Readme.txt",
                "日本語.txt"
            ]
        );
        let mut children = 0;
        fs.for_each_entry("DIR1", |_| children += 1).unwrap();
        assert_eq!(children, 21);
        let mut deep = Vec::new();
        fs.read_file("DIR1/Nested Dir/deep.txt", |bytes| {
            deep.extend_from_slice(bytes)
        })
        .unwrap();
        assert_eq!(deep, b"deep inside\n");
        let big = fs.stat("BIG.BIN").unwrap();
        assert_eq!(big.size, 5000);
    }

    /// seed（組み込みとcorpus）では、harness自身のentryへの操作がすべて成功し、
    /// 2面のFATは同じ内容のまま残る。失敗する操作があれば、変異はその先の経路へ
    /// 届かない。
    #[test]
    fn every_scripted_step_succeeds_on_the_seeds() {
        for (seed, partition_start) in [(builtin_seed(), 0), (corpus_seed(), 2048)] {
            let mut volume = SparseVolume::from_records(&seed);
            let layout = Layout::of_mount(&mut volume).expect("the seed mounts");
            let failed = run_script(&mut volume, false, |_| {}).expect("the seed mounts");
            assert!(failed.is_empty(), "failed steps: {failed:?}");
            assert_eq!(
                fat_entries(&mut volume, partition_start, 0),
                fat_entries(&mut volume, partition_start, 1)
            );
            assert_eq!(layout.first_stray_write(&volume.written), None);
            assert_eq!(layout.first_unmirrored_fat_write(&volume), None);
            // FSInfoは最初のFAT更新でfreeとnextを「不明」へ揃える。
            let fsinfo = volume.sector(layout.fsinfo.expect("the seed has FSInfo") as u32);
            assert_eq!(&fsinfo[..4], b"RRaA");
            assert_eq!(fsinfo[488..496], [0xff; 8]);
        }
    }

    /// 書き込み先の検査は、mountしたboot sectorのBPBから領域を求める。
    /// partitionの無い組み込みseedはLBA 0、corpusのimageはLBA 2048のboot
    /// sectorを使う。FSInfoは、組み込みseedでは0だけの未初期化sector、corpusの
    /// imageではmkfs.fatが書いたFSInfoである。
    #[test]
    fn the_layout_comes_from_the_mounted_boot_sector() {
        let layout = Layout::of_mount(&mut SparseVolume::from_records(&builtin_seed()))
            .expect("the builtin seed mounts");
        assert_eq!(layout.fsinfo, Some(1));
        assert_eq!(layout.fat, 32..1110);
        assert_eq!(layout.fat_sectors, 539);
        assert_eq!(layout.data, 1110..70_000);
        assert_eq!((layout.boot, layout.end), (0, 70_000));
        assert_eq!((layout.root_cluster, layout.sectors_per_cluster), (2, 1));

        let layout = Layout::of_mount(&mut SparseVolume::from_records(&corpus_seed()))
            .expect("the corpus image mounts");
        assert_eq!(layout.fsinfo, Some(2049));
        assert_eq!(layout.fat, 2080..3168);
        assert_eq!(layout.fat_sectors, 544);
        assert_eq!(layout.data, 3168..280_576);
        assert_eq!((layout.boot, layout.end), (2048, 280_576));
        assert_eq!((layout.root_cluster, layout.sectors_per_cluster), (2, 4));
    }

    /// FSInfoとして書いてよいのは、元の中身がFSInfoか0だけのsectorだけである。
    #[test]
    fn only_a_recognizable_or_blank_sector_counts_as_fsinfo() {
        let fsinfo_with = |content: Option<[u8; SECTOR]>| {
            let mut volume = SparseVolume::from_records(&builtin_seed());
            if let Some(content) = content {
                volume.sectors.insert(1, content);
            }
            Layout::of_mount(&mut volume)
                .expect("the seed mounts")
                .fsinfo
        };
        let mut recognizable = [0u8; SECTOR];
        recognizable[..4].copy_from_slice(b"RRaA");
        assert_eq!(fsinfo_with(None), Some(1));
        assert_eq!(fsinfo_with(Some(recognizable)), Some(1));
        assert_eq!(fsinfo_with(Some([0x20; SECTOR])), None);
    }

    #[test]
    fn writes_outside_the_layout_are_stray() {
        let layout = Layout {
            fsinfo: Some(1),
            ..small_layout()
        };
        let stray = |lbas: &[u32]| layout.first_stray_write(&lbas.iter().copied().collect());
        assert_eq!(stray(&[1, 32, 39, 40, 99]), None);
        for lba in [0, 2, 6, 31, 100, 101, 2048] {
            assert_eq!(stray(&[32, lba]), Some(lba));
        }
        let without_fsinfo = Layout {
            fsinfo: None,
            ..layout
        };
        assert_eq!(
            without_fsinfo.first_stray_write(&[1].into_iter().collect()),
            Some(1)
        );
    }

    #[test]
    fn a_fat_sector_written_to_one_copy_only_is_unmirrored() {
        let mut volume = SparseVolume::default();
        let layout = small_layout();
        // 二面へ同じ内容を書いた位置は揃っている。
        let mut disk = &mut volume;
        disk.write_sector(33, &[1; SECTOR]).unwrap();
        disk.write_sector(37, &[1; SECTOR]).unwrap();
        assert_eq!(layout.first_unmirrored_fat_write(&volume), None);
        // 二面目だけへ書いた位置は、一面目の同じ位置と食い違う。
        let mut disk = &mut volume;
        disk.write_sector(38, &[2; SECTOR]).unwrap();
        assert_eq!(layout.first_unmirrored_fat_write(&volume), Some(38));
    }

    /// BPBのFSInfo欄がbackup boot sector（sector 6）を指すvolume。FSInfoでも
    /// 0だけでもないsectorなので、kernelはそこへ触れずに書き込みを続ける。
    #[test]
    fn a_bpb_naming_the_backup_boot_sector_as_fsinfo_keeps_the_backup() {
        let mut volume = SparseVolume::from_records(&builtin_seed());
        let mut boot = volume.sector(0);
        boot[48..50].copy_from_slice(&6u16.to_le_bytes());
        volume.sectors.insert(0, boot);
        let backup = volume.sector(6);
        assert_eq!(backup[510..], [0x55, 0xaa]);

        let layout = Layout::of_mount(&mut volume).expect("the volume mounts");
        assert_eq!(layout.fsinfo, None);
        let failed = run_script(&mut volume, false, |_| {}).expect("the volume mounts");
        assert!(failed.is_empty(), "failed steps: {failed:?}");
        assert_eq!(volume.sector(6), backup);
        assert_eq!(layout.first_stray_write(&volume.written), None);
        assert_eq!(layout.first_unmirrored_fat_write(&volume), None);
    }

    /// 組み込みseedでは元のfileとdirectoryも含めてすべて消え、rootは空になり、
    /// FATにはroot directoryのchainだけが残る。どこかの操作がclusterを解放し
    /// 忘れると、ここで食い違う。
    #[test]
    fn the_script_releases_every_cluster_on_the_builtin_seed() {
        let mut volume = SparseVolume::from_records(&builtin_seed());
        run_script(&mut volume, false, |_| {}).expect("the seed mounts");

        let mut root = Vec::new();
        Fat32::mount(&mut volume)
            .unwrap()
            .for_each_entry("", |entry| root.push(entry.name().to_owned()))
            .unwrap();
        assert!(root.is_empty(), "{root:?}");

        let fat = fat_entries(&mut volume, 0, 0);
        let mut chain = vec![2usize];
        while fat[*chain.last().unwrap()] < 0x0fff_fff8 {
            chain.push(fat[*chain.last().unwrap()] as usize);
            assert!(chain.len() <= 4, "the root chain does not end: {chain:?}");
        }
        chain.sort_unstable();
        let allocated: Vec<usize> = (2..fat.len())
            .filter(|cluster| fat[*cluster] != 0)
            .collect();
        assert_eq!(allocated, chain);
    }
    /// 二つのseedは、操作の前にも、harnessのentryがそろった途中にも、後にも
    /// `fsck.fat`を通り、kernelは書いた中身をそのとおりに読み直す。通らなければ、
    /// 照合する検査はseedの近くで働かない。
    #[test]
    fn the_seeds_pass_every_check_before_during_and_after_the_script() {
        for seed in [builtin_seed(), corpus_seed()] {
            let mut volume = SparseVolume::from_records(&seed);
            let layout = Layout::of_mount(&mut volume).expect("the seed mounts");
            assert!(layout.fsck_comparable(&volume));
            fsck_volume(&volume, &layout).expect("fsck.fat accepts the seed");
            let mut midpoints = 0;
            let failed = run_script(&mut volume, true, |volume| {
                fsck_volume(volume, &layout)
                    .expect("fsck.fat accepts the seed while the harness's entries exist");
                midpoints += 1;
            })
            .expect("the seed mounts");
            assert!(failed.is_empty(), "failed steps: {failed:?}");
            assert_eq!(midpoints, 1);
            fsck_volume(&volume, &layout).expect("fsck.fat accepts the seed after the script");
            execute(&seed);
        }
    }

    /// 組み込みseed（1 cluster 1 sector、clusterのLBAは1108 + cluster番号）で、
    /// `first`から始まるdirectoryのcluster数と、chainの順に並べた全record。
    fn builtin_dir_records(volume: &mut SparseVolume, first: usize) -> (usize, Vec<[u8; 32]>) {
        let fat = fat_entries(volume, 0, 0);
        let mut chain = vec![first];
        while fat[*chain.last().unwrap()] < 0x0fff_fff8 {
            chain.push(fat[*chain.last().unwrap()] as usize);
        }
        let records = chain
            .iter()
            .flat_map(|&cluster| {
                volume
                    .sector(1108 + cluster as u32)
                    .as_chunks::<32>()
                    .0
                    .to_vec()
            })
            .collect();
        (chain.len(), records)
    }

    /// 組み込みseedでは、255 byteの名前の一つ目が`FUZZDIR`のslot 24..=44を
    /// 使い、3つ目のclusterに3 slotが残る。21 slotの二つ目はslot 45..=65を
    /// 使い、新しいclusterを二つつなぐ。harnessの操作を変えてこの経路から
    /// 外れれば、ここで食い違う。
    #[test]
    fn the_second_very_long_name_links_two_new_clusters_on_the_builtin_seed() {
        let mut volume = SparseVolume::from_records(&builtin_seed());
        let mut steps = Steps::default();
        {
            let mut fs = Fat32::mount(&mut volume).unwrap().with_clock(fixed_clock);
            create_own_entries(&mut fs, &mut steps, &script_payload());
        }
        assert!(steps.0.is_empty(), "failed steps: {:?}", steps.0);

        let (_, root) = builtin_dir_records(&mut volume, 2);
        let fuzzdir = root
            .iter()
            .find(|record| &record[..11] == b"FUZZDIR    ")
            .expect("the root holds FUZZDIR");
        let high = u16::from_le_bytes([fuzzdir[20], fuzzdir[21]]);
        let low = u16::from_le_bytes([fuzzdir[26], fuzzdir[27]]);
        let first = (usize::from(high) << 16) | usize::from(low);
        let (clusters, records) = builtin_dir_records(&mut volume, first);
        let slot = |short: &[u8; 11]| records.iter().position(|record| &record[..11] == short);
        assert_eq!(slot(b"FIRSTV~1TXT"), Some(44));
        assert_eq!(slot(b"SECOND~1TXT"), Some(65));
        assert_eq!(clusters, 5);
    }

    /// 途中の検査が受け取るvolumeには、harnessのentryがそろい、書いた中身が
    /// 読み直せる。中身を一byte変えれば、読み直しの比較で見つかる。
    #[test]
    fn the_midpoint_holds_the_harness_entries_and_their_contents() {
        let mut volume = SparseVolume::from_records(&builtin_seed());
        let mut midpoints = 0;
        run_script(&mut volume, false, |volume| {
            let mut copy = SparseVolume {
                sectors: volume.sectors.clone(),
                ..SparseVolume::default()
            };
            let mut fs = Fat32::mount(&mut copy).expect("the volume mounts");
            let payload = script_payload();
            assert_eq!(first_misread_own_file(&mut fs, &payload), None);
            assert!(
                fs.stat("Moved Sub Dir")
                    .expect("the moved directory")
                    .directory
            );
            let mut moved = fs.open_file("RENAMED/MOVED.TXT").expect("the moved file");
            fs.write_range(&mut moved, 1000, b"x").unwrap();
            assert_eq!(
                first_misread_own_file(&mut fs, &payload).as_deref(),
                Some("RENAMED/MOVED.TXT")
            );
            midpoints += 1;
        })
        .expect("the seed mounts");
        assert_eq!(midpoints, 1);
    }

    /// 元のvolumeにharnessの名前があれば、harnessのentryへの操作が失敗しても
    /// 検査は求めない。`DOCS`を`FUZZDIR`へ変えると`create FUZZDIR`が失敗する。
    #[test]
    fn a_volume_holding_a_harness_name_does_not_require_the_steps() {
        let mut volume = SparseVolume::from_records(&builtin_seed());
        let mut root = volume.sector(1110);
        let docs = root
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .find(|record| &record[..11] == b"DOCS       ")
            .expect("the root holds DOCS");
        docs[..11].copy_from_slice(b"FUZZDIR    ");
        volume.sectors.insert(1110, root);
        let failed = run_script(&mut volume, true, |_| {}).expect("the volume mounts");
        assert!(
            failed.contains(&"create FUZZDIR"),
            "failed steps: {failed:?}"
        );
    }

    /// harnessの名前が無いvolumeでは、harnessのentryへの操作の失敗をpanicにする。
    /// FATの空きをすべてbad clusterの印で埋めると、`write NEW.TXT`から失敗する。
    #[test]
    #[should_panic(expected = "the kernel failed these steps on a volume fsck.fat accepted")]
    fn a_failed_step_panics_when_the_volume_is_verified() {
        let mut volume = SparseVolume::from_records(&builtin_seed());
        let layout = Layout::of_mount(&mut volume).expect("the seed mounts");
        for lba in layout.fat.clone() {
            let lba = lba as u32;
            let mut sector = volume.sector(lba);
            for entry in sector.as_chunks_mut::<4>().0 {
                if u32::from_le_bytes(*entry) == 0 {
                    *entry = 0x0fff_fff7u32.to_le_bytes();
                }
            }
            volume.sectors.insert(lba, sector);
        }
        let _ = run_script(&mut volume, true, |_| {});
    }

    #[test]
    fn patch_and_append_overwrites_the_middle_and_extends_the_end() {
        assert_eq!(
            patch_and_append(vec![1, 2, 3, 4, 5, 6], 3, &[9, 8]),
            [1, 2, 3, 9, 8, 6, 9, 8]
        );
        // 上書きが末尾を越えると、その分だけ伸びてから追記する。
        assert_eq!(
            patch_and_append(vec![1, 2, 3], 1, &[9, 8, 7]),
            [1, 9, 8, 7, 9, 8, 7]
        );
        assert_eq!(patch_and_append(Vec::new(), 0, &[9]), [9, 9]);
    }

    /// `fsck.fat -n`は、LFNのchecksumが8.3名と合わなくても終了code 0で
    /// 終わり、直さないと報告するだけである。その報告も問題として扱う。
    #[test]
    fn fsck_reports_a_long_name_whose_checksum_does_not_match() {
        let mut volume = SparseVolume::from_records(&builtin_seed());
        let layout = Layout::of_mount(&mut volume).expect("the seed mounts");
        let mut root = volume.sector(1110);
        for record in root.as_chunks_mut::<32>().0 {
            if record[11] == 0x0f {
                record[13] ^= 0xff;
            }
        }
        volume.sectors.insert(1110, root);
        let report = fsck_volume(&volume, &layout).expect_err("the checksum is wrong");
        assert!(report.contains("Not auto-correcting"), "{report}");
    }

    /// FATで確保済みなのに、どのentryからも辿れないclusterを`fsck.fat`は
    /// 報告する。partitionの中のvolumeも、imageの先頭へboot sectorを置いて
    /// 渡せていることを、corpusのimageで確かめる。
    #[test]
    fn fsck_reports_a_cluster_no_entry_points_at() {
        for seed in [builtin_seed(), corpus_seed()] {
            let mut volume = SparseVolume::from_records(&seed);
            let layout = Layout::of_mount(&mut volume).expect("the seed mounts");
            // cluster 100を、両面のFATで確保済み（chainの終わり）にする。
            for copy in 0..2 {
                let lba = (layout.fat.start + copy * layout.fat_sectors) as u32;
                let mut fat = volume.sector(lba);
                fat[400..404].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
                volume.sectors.insert(lba, fat);
            }
            assert!(fsck_volume(&volume, &layout).is_err());
        }
    }

    /// kernelが名前として扱えないentry（OEM文字を含む8.3名、volume labelの
    /// 印を持つfile）だけを持つdirectoryを、kernelは空とみなして消していた。
    /// entryのclusterは確保済みのまま残り、`fsck.fat`が操作の後にだけ漏れを
    /// 報告する。`fsck.fat`は操作の前のvolumeを受け入れるので、この検査が働く。
    #[test]
    fn entries_the_kernel_cannot_name_keep_their_directory() {
        // `PIPECH.ELF`の拡張子の先頭をOEM文字（0xdc）にする。
        let oem = builtin_seed_with_docs_record(5, |record| record[8] = 0xdc);
        // `PIPECH.ELF`のattributeへvolume labelの印（0x08）を足す。
        let label = builtin_seed_with_docs_record(5, |record| record[11] |= 0x08);
        for input in [oem, label] {
            let mut volume = SparseVolume::from_records(&input);
            let layout = Layout::of_mount(&mut volume).expect("the volume mounts");
            assert!(layout.fsck_comparable(&volume));
            fsck_volume(&volume, &layout).expect("fsck.fat accepts the volume");
            execute(&input);
        }
    }

    /// 終端印より後ろに生きたrecordが残るvolumeは、`fsck.fat`と比べない。
    /// `DOCS`のslot 2を終端印にすると、`NOTE.TXT`から後ろのentryは仕様と
    /// kernelには空きだが、`fsck.fat`には生きたentryである。
    #[test]
    fn records_past_an_end_marker_are_not_compared_with_fsck() {
        for seed in [builtin_seed(), corpus_seed()] {
            let mut volume = SparseVolume::from_records(&seed);
            let layout = Layout::of_mount(&mut volume).expect("the seed mounts");
            assert!(!layout.has_records_past_an_end_marker(&volume));
        }
        let input = builtin_seed_with_docs_record(2, |record| record[0] = 0);
        let mut volume = SparseVolume::from_records(&input);
        let layout = Layout::of_mount(&mut volume).expect("the volume mounts");
        assert!(layout.has_records_past_an_end_marker(&volume));
        assert!(!layout.fsck_comparable(&volume));
        execute(&input);
    }

    /// [`FSCK_MAX_SECTORS`]を超えるvolumeは`fsck.fat`へ渡さない。
    #[test]
    fn a_volume_over_the_fsck_limit_is_not_compared() {
        let volume = SparseVolume::default();
        let layout = small_layout();
        assert!(layout.fsck_comparable(&volume));
        let huge = Layout {
            end: FSCK_MAX_SECTORS + 1,
            ..small_layout()
        };
        assert!(!huge.fsck_comparable(&volume));
    }
}
