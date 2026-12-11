//! FAT32の読み出し経路のfuzz harness。
//!
//! 入力をそのままvolume imageとして読ませ、mountから読み出しまでを試す。
//! mountできたvolumeはdirectoryをたどり、一覧に出た名前をpathとして引き
//! 直せることと、二つの読み出し経路が同じ中身を返すことを照合する
//! （[`check_dir`]）。volumeを書き換える経路は`fat32_write`が受け持つ。

use minios_kernel::storage::SectorReader;
use minios_kernel::storage::fat32::{Fat32, FatError};

/// fuzz入力をそのままvolume imageとして読ませるsector backend。
/// 512 byteに満たない末尾や入力の外のLBAは、読めないsectorとしてerrorを返す。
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
/// 重ねるより深い経路を検査できる。続けてpath経路で木をたどり、
/// [`check_dir`]の照合を行う。
pub(super) fn execute(bytes: &[u8]) {
    let mut fs = match Fat32::mount(SliceReader { bytes }) {
        Ok(fs) => fs,
        Err(_) => return,
    };
    let mut names = Vec::new();
    let _ = fs.for_each_root_entry(|entry| {
        if names.len() < 16 {
            names.push(entry.name().to_owned());
        }
    });
    for name in names {
        let _ = fs.read_root_file(&name, |_| {});
    }
    let mut budget = ENTRY_LIMIT;
    check_dir(&mut fs, "", 0, &mut budget);
}

/// 1入力で照合するentryの総数。`entry_at`は先頭から数え直す
/// ため、directoryごとに集めるentryの上限も兼ねる。
const ENTRY_LIMIT: usize = 32;
/// たどるdirectoryの深さの上限。祖先を指すentryの循環を断つ。
const DEPTH_LIMIT: usize = 4;
/// 二つの読み出し経路の中身を比べるfileのsizeの上限。自分を指すcluster
/// chainは同じclusterを何度でも読めるため、大きなsizeを比べると時間と
/// memoryを浪費する。
const COMPARE_LIMIT: u32 = 64 * 1024;
/// `read_range`で読む単位。sectorとclusterの境界を中途半端な位置でまたぐよう、
/// 512の倍数を避ける。
const RANGE_CHUNK: usize = 300;

/// `dir`の一覧に出たentryを照合する。違えばpanicしてfindingにする。
///
/// - `entry_at`が返すentryは、`for_each_entry`が同じ位置で渡したentryと同じ。
/// - 一覧に出た名前は、`dir`と`/`で連結したpathとして`stat`で引ける。
///   同じ名前のentryが前にあればそちらを引くが、見つからないことはない。
///   一覧に出た名前を開けなければ、`ls`に出たfileを`cat`できない。
/// - fileは、`read_file`のstreamと`open_file`＋`read_range`が同じ中身を返し、
///   成功すればその長さはsizeと等しい。片方だけが失敗することもない。
fn check_dir(fs: &mut Fat32<SliceReader<'_>>, dir: &str, depth: usize, budget: &mut usize) {
    let mut entries = Vec::new();
    let _ = fs.for_each_entry(dir, |entry| {
        if entries.len() < ENTRY_LIMIT {
            entries.push(*entry);
        }
    });
    for (index, entry) in entries.iter().enumerate() {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        match fs.entry_at(dir, index) {
            Ok(Some(found)) if found == *entry => {}
            other => panic!(
                "entry {index} of {dir:?} is {:?} by for_each_entry but {other:?} by entry_at",
                entry.name()
            ),
        }
        let path = if dir.is_empty() {
            entry.name().to_owned()
        } else {
            format!("{dir}/{}", entry.name())
        };
        let stat = fs
            .stat(&path)
            .unwrap_or_else(|error| panic!("listed entry {path:?} does not resolve: {error:?}"));
        if stat.directory {
            if depth + 1 < DEPTH_LIMIT {
                check_dir(fs, &path, depth + 1, budget);
            }
        } else if stat.size <= COMPARE_LIMIT {
            compare_reads(fs, &path, stat.size);
        }
    }
}

/// `path`のfileを`read_file`と`read_range`の両方で読み、結果を比べる。
fn compare_reads(fs: &mut Fat32<SliceReader<'_>>, path: &str, size: u32) {
    let mut streamed = Vec::new();
    let stream = fs.read_file(path, |bytes| streamed.extend_from_slice(bytes));
    let ranged = read_by_ranges(fs, path);
    match (stream, ranged) {
        (Ok(()), Ok(ranged)) => {
            assert_eq!(
                streamed.len(),
                size as usize,
                "read_file streamed a size other than the entry's for {path:?}"
            );
            assert!(
                ranged == streamed,
                "read_range and read_file return different bytes for {path:?}"
            );
        }
        (Err(_), Err(_)) => {}
        (stream, ranged) => panic!(
            "read_file and read_range disagree on {path:?}: {stream:?} vs {:?}",
            ranged.map(|bytes| bytes.len())
        ),
    }
}

/// `open_file`で開き、`RANGE_CHUNK`ずつ`read_range`でEOFまで読む。
fn read_by_ranges(fs: &mut Fat32<SliceReader<'_>>, path: &str) -> Result<Vec<u8>, FatError<()>> {
    let file = fs.open_file(path)?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; RANGE_CHUNK];
    loop {
        let read = fs.read_range(&file, bytes.len() as u64, &mut chunk)?;
        if read == 0 {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
}

/// `fat32` targetの組み込みseed。
pub(super) fn builtin_seeds() -> Vec<Vec<u8>> {
    vec![image_seed(), tree_seed()]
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

/// `image_seed`と同じBPBの上に、小さな木を置いたimage。
///
/// rootには`Long File Name.txt`（LFN、alias `LONGFI~1.TXT`）、`HELLO.TXT`、
/// 小文字の印を持つ8.3名`notes.txt`、2 clusterにまたがる`BIG.BIN`、
/// `NOTE.TXT`を持つdirectory `DOCS`がある。1 clusterは1 sectorで、
/// cluster `n`はsector `31 + n`にある。変異がLFNの文字、名前の印、size、
/// cluster chainを書き換えて、[`check_dir`]の照合を踏む。
fn tree_seed() -> Vec<u8> {
    fn record(name: &[u8; 11], attributes: u8, case: u8, cluster: u32, size: u32) -> [u8; 32] {
        let mut record = [0u8; 32];
        record[..11].copy_from_slice(name);
        record[11] = attributes;
        record[12] = case;
        record[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        record[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        record[28..32].copy_from_slice(&size.to_le_bytes());
        record
    }

    fn lfn_records(name: &str, alias: &[u8; 11]) -> Vec<[u8; 32]> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let chunks = units.len().div_ceil(13);
        let checksum = alias.iter().fold(0u8, |sum, &byte| {
            ((sum & 1) << 7).wrapping_add(sum >> 1).wrapping_add(byte)
        });
        (0..chunks)
            .map(|chunk| {
                // disk上は最後のchunk（`0x40`付き）から並ぶ。
                let seq = chunks - chunk;
                let mut record = [0u8; 32];
                record[0] = seq as u8 | if chunk == 0 { 0x40 } else { 0 };
                record[11] = 0x0f;
                record[13] = checksum;
                for (position, offset) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                    .into_iter()
                    .enumerate()
                {
                    let index = (seq - 1) * 13 + position;
                    let unit = match index.cmp(&units.len()) {
                        std::cmp::Ordering::Less => units[index],
                        std::cmp::Ordering::Equal => 0x0000,
                        std::cmp::Ordering::Greater => 0xffff,
                    };
                    record[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
                }
                record
            })
            .collect()
    }

    const LFN_TEXT: &[u8] = b"long file contents\n";
    const HELLO_TEXT: &[u8] = b"hello from virtio\n";
    const NOTES_TEXT: &[u8] = b"notes\n";
    const NOTE_TEXT: &[u8] = b"note inside docs\n";
    // 2 clusterにまたがる中身。sector境界で同じ値が続かないよう、位置で変える。
    let big: Vec<u8> = (0..700u32).map(|index| (index % 251) as u8).collect();

    let mut root = lfn_records("Long File Name.txt", b"LONGFI~1TXT");
    root.push(record(b"LONGFI~1TXT", 0x20, 0, 3, LFN_TEXT.len() as u32));
    root.push(record(b"HELLO   TXT", 0x20, 0, 4, HELLO_TEXT.len() as u32));
    root.push(record(b"DOCS       ", 0x10, 0, 5, 0));
    // 0x08と0x10は、basenameと拡張子を小文字で表示する印。
    root.push(record(
        b"NOTES   TXT",
        0x20,
        0x18,
        6,
        NOTES_TEXT.len() as u32,
    ));
    root.push(record(b"BIG     BIN", 0x20, 0, 8, big.len() as u32));
    let docs = [
        record(b".          ", 0x10, 0, 5, 0),
        record(b"..         ", 0x10, 0, 0, 0),
        record(b"NOTE    TXT", 0x20, 0, 7, NOTE_TEXT.len() as u32),
    ];

    let mut image = image_seed();
    image.resize(512 * 41, 0);
    // FAT（sector 32）：cluster 2から9まで。BIG.BINだけが8→9とつながる。
    for cluster in 2..=9u32 {
        let next: u32 = if cluster == 8 { 9 } else { 0x0fff_ffff };
        let offset = 512 * 32 + cluster as usize * 4;
        image[offset..offset + 4].copy_from_slice(&next.to_le_bytes());
    }
    let mut put = |cluster: usize, bytes: &[u8]| {
        let start = 512 * (31 + cluster);
        image[start..start + bytes.len()].copy_from_slice(bytes);
    };
    put(2, &root.concat());
    put(3, LFN_TEXT);
    put(4, HELLO_TEXT);
    put(5, &docs.concat());
    put(6, NOTES_TEXT);
    put(7, NOTE_TEXT);
    put(8, &big);
    image
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::fuzz::{DEFAULT_ALLOC_CAP, FuzzTarget, InputOutcome, run_input};

    fn names(fs: &mut Fat32<SliceReader<'_>>, path: &str) -> Vec<String> {
        let mut names = Vec::new();
        fs.for_each_entry(path, |entry| names.push(entry.name().to_owned()))
            .expect("tree seed directory must list");
        names
    }

    #[test]
    fn tree_seed_holds_its_tree_and_passes_the_checks() {
        let seed = tree_seed();
        let mut fs = Fat32::mount(SliceReader { bytes: &seed }).expect("tree seed must mount");
        assert_eq!(
            names(&mut fs, ""),
            [
                "Long File Name.txt",
                "HELLO.TXT",
                "DOCS",
                "notes.txt",
                "BIG.BIN"
            ]
        );
        assert_eq!(names(&mut fs, "DOCS"), ["NOTE.TXT"]);
        let mut note = Vec::new();
        fs.read_file("docs/note.txt", |bytes| note.extend_from_slice(bytes))
            .unwrap();
        assert_eq!(note, b"note inside docs\n");
        let big = read_by_ranges(&mut fs, "BIG.BIN").unwrap();
        assert_eq!(big.len(), 700);
        assert!(
            big.iter()
                .enumerate()
                .all(|(index, &byte)| byte == (index % 251) as u8)
        );
        let outcome = run_input(
            FuzzTarget::Fat32,
            &seed,
            Duration::from_secs(5),
            DEFAULT_ALLOC_CAP,
        );
        assert!(matches!(outcome, InputOutcome::Pass { .. }), "{outcome:?}");
    }

    /// LFNに`/`を含むentryは、一覧に出た名前でpathを引けないとして
    /// [`check_dir`]がpanicしていた。kernelが8.3 aliasで見せるため通る。
    #[test]
    fn an_lfn_with_a_separator_is_listed_by_a_resolvable_alias() {
        let mut image = tree_seed();
        let at = image
            .windows(4)
            .position(|window| window == [b'L', 0, b'o', 0])
            .expect("tree seed must hold the LFN record")
            + 2;
        image[at] = b'/';
        let mut fs = Fat32::mount(SliceReader { bytes: &image }).expect("variant must mount");
        assert_eq!(names(&mut fs, "")[0], "LONGFI~1.TXT");
        let outcome = run_input(
            FuzzTarget::Fat32,
            &image,
            Duration::from_secs(5),
            DEFAULT_ALLOC_CAP,
        );
        assert!(matches!(outcome, InputOutcome::Pass { .. }), "{outcome:?}");
    }
}
