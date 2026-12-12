//! 65 536番以降（上位16 bitが0でない番号）のclusterを使うvolumeのtest。
//! dir entryはfirst_clusterを上位と下位の16 bitに分けて持つ。65 536番
//! 未満のclusterしか確保しないfixtureでは、上位halfを書き落としても
//! 読み戻す値が変わらない。

use super::*;

/// cluster 2..=65 535をFATで使用中とするvolume。新しいclusterは65 536番
/// から順に確保され、cluster `n`はlba `1 056 + n - 2`にある。rootは
/// cluster 2の空のdirectoryである。
fn mounted_high_cluster_volume() -> Fat32<SyntheticDisk> {
    Fat32::mount(SyntheticDisk::new(
        synthetic_boot_sector(1024, 70_000),
        |cluster| {
            if cluster < 65_536 { 0x0fff_ffff } else { 0 }
        },
    ))
    .unwrap()
}

fn cluster_sector(fs: &Fat32<SyntheticDisk>, cluster: u32) -> &[u8; 512] {
    &fs.reader.written[&(1056 + cluster - 2)]
}

// Catches create_dir storing only the low 16 bits of a cluster number: the
// entry of a new directory, its `.` record, and a subdirectory's `..`
// record all name clusters past 65 535.
#[test]
fn directories_on_high_clusters_record_the_whole_cluster_number() {
    let mut fs = mounted_high_cluster_volume();
    fs.create_dir("A").unwrap();
    fs.create_dir("A/B").unwrap();
    let mut scratch = [0; 512];
    let (a, _) = fs.resolve_path("A", &mut scratch).unwrap();
    let (b, _) = fs.resolve_path("A/B", &mut scratch).unwrap();
    assert_eq!((a.first_cluster, b.first_cluster), (65_536, 65_537));
    // `.`は自身、`..`は親を指す。親がrootなら0。
    let a_dir = cluster_sector(&fs, 65_536);
    assert_eq!(
        (record_cluster(a_dir, 0), record_cluster(a_dir, 1)),
        (65_536, 0)
    );
    let b_dir = cluster_sector(&fs, 65_537);
    assert_eq!(
        (record_cluster(b_dir, 0), record_cluster(b_dir, 1)),
        (65_537, 65_536)
    );
}

// Catches a write storing only the low 16 bits of a new file's first
// cluster in its entry: data written to cluster 65 536 reads back.
#[test]
fn a_file_written_to_a_high_cluster_reads_back() {
    let mut fs = mounted_high_cluster_volume();
    let mut file = fs.create_file("F.TXT").unwrap();
    fs.write_range(&mut file, 0, b"high").unwrap();
    assert_eq!(file.first_cluster, 65_536);
    let reopened = fs.open_file("F.TXT").unwrap();
    assert_eq!(reopened.first_cluster, 65_536);
    let mut output = [0; 4];
    assert_eq!(fs.read_range(&reopened, 0, &mut output), Ok(4));
    assert_eq!(&output, b"high");
}

// Catches a moved directory's `..` record losing the high half of its new
// parent, and the ancestry check reading `..` records without it: moving a
// directory under its own descendant is still refused.
#[test]
fn moving_directories_between_high_clusters_keeps_their_parent_links() {
    let mut fs = mounted_high_cluster_volume();
    fs.create_dir("A").unwrap();
    fs.create_dir("B").unwrap();
    fs.create_dir("A/C").unwrap();
    fs.rename("A/C", "B/C").unwrap();
    // C（65 538）の`..`は新しい親B（65 537）を指す。
    assert_eq!(record_cluster(cluster_sector(&fs, 65_538), 1), 65_537);
    assert!(matches!(
        fs.rename("B", "B/C/D"),
        Err(FatError::MoveIntoItself)
    ));
}
