use super::*;
use crate::storage::fat32::lfn::{alias_candidate, lfn_records};

fn names<const N: usize>(fs: &mut Fat32<MemoryReader<N>>, path: &str) -> Vec<String> {
    let mut names = Vec::new();
    fs.for_each_entry(path, |entry| names.push(String::from(entry.name())))
        .unwrap();
    names
}

// Catches alias generation producing invalid or colliding 8.3 names: the
// basis must drop spaces and dots, map non-8.3 bytes to `_`, keep the last
// extension, and shorten the base so a longer numeric tail still fits.
#[test]
fn alias_candidates_follow_the_basis_and_tail_rules() {
    assert_eq!(&alias_candidate("long file.txt", 1), b"LONGFI~1TXT");
    assert_eq!(&alias_candidate("long file.txt", 10), b"LONGF~10TXT");
    assert_eq!(&alias_candidate(".hidden", 1), b"HIDDEN~1   ");
    assert_eq!(&alias_candidate("a+b.tar.gz", 1), b"A_BTAR~1GZ ");
    assert_eq!(&alias_candidate("x y", 3), b"XY~3       ");
}

// Catches LFN records that readers would reject: the last fragment comes
// first with the 0x40 flag, each record carries the checksum, a name that
// ends inside a record gets one NUL and 0xffff padding, and a name that
// fills its last record exactly gets neither.
#[test]
fn lfn_records_order_fragments_and_pad_the_tail() {
    let records = lfn_records("abcdefghijklmn", 0x5a);
    assert_eq!(records.len(), 2);
    assert_eq!((records[0][0], records[1][0]), (0x42, 0x01));
    assert!(records.iter().all(|r| r[11] == 0x0f && r[13] == 0x5a));
    // 2個目の断片は"n"、NUL、0xffffの順。
    assert_eq!(&records[0][1..7], &[b'n', 0, 0, 0, 0xff, 0xff]);
    assert_eq!(&records[1][1..3], &[b'a', 0]);

    let exact = lfn_records("abcdefghijklm", 0);
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0][0], 0x41);
    assert_eq!(&exact[0][30..32], &[b'm', 0]);
}

// Catches LFN creation writing records the read path cannot pair with the
// alias, or create_file losing its reopen semantics: the long name must be
// listed and resolvable (also case-insensitively and via its alias), and a
// second create must return the same entry instead of a duplicate.
#[test]
fn create_file_with_a_long_name_round_trips() {
    let mut fs = mounted_writable_fixture();
    let mut desc = fs.create_file("long file.txt").unwrap();
    assert_eq!((desc.dir_cluster, desc.dir_index), (2, 3));
    assert_eq!(fs.write_range(&mut desc, 0, b"lfn data"), Ok(8));

    assert_eq!(names(&mut fs, ""), ["HELLO.TXT", "SUBDIR", "long file.txt"]);
    for path in ["long file.txt", "LONG FILE.TXT", "LONGFI~1.TXT"] {
        let found = fs.open_file(path).unwrap();
        assert_eq!((found.dir_cluster, found.dir_index, found.size), (2, 3, 8));
    }
    let again = fs.create_file("Long File.TXT").unwrap();
    assert_eq!((again.dir_cluster, again.dir_index), (2, 3));

    // 同じbasisの別名は次の数字tailを使う。
    let second = fs.create_file("long filez.txt").unwrap();
    assert_eq!(second.dir_index, 6);
    let root = sector_of(&fs, 33);
    assert_eq!(&root[6 * 32..6 * 32 + 11], b"LONGFI~2TXT");
    // 最後のentryの次slotは終端印のままである。
    assert_eq!(root[7 * 32], 0x00);
}

// Catches names that FAT forbids in an LFN being written anyway: the
// reserved characters and trailing space or dot must be rejected before
// the directory changes.
#[test]
fn long_names_with_reserved_characters_are_rejected() {
    let mut fs = mounted_writable_fixture();
    let before = *sector_of(&fs, 33);
    for name in [
        "a:b.txt",
        "what?",
        "star*",
        "pipe|x",
        "quote\"x",
        "long name.",
        "space ",
    ] {
        assert!(
            matches!(fs.create_file(name), Err(FatError::InvalidName)),
            "{name}"
        );
    }
    assert_eq!(sector_of(&fs, 33), &before);
}

// Catches a long directory name breaking path resolution below it: files
// created inside an LFN directory must resolve through the long name.
#[test]
fn create_dir_with_a_long_name_holds_long_children() {
    let mut fs = mounted_writable_fixture();
    fs.create_dir("my documents").unwrap();
    assert!(matches!(
        fs.create_dir("MY DOCUMENTS"),
        Err(FatError::Exists)
    ));
    let mut inner = fs.create_file("my documents/inner note.txt").unwrap();
    assert_eq!(fs.write_range(&mut inner, 0, b"nested"), Ok(6));
    assert_eq!(names(&mut fs, "my documents"), ["inner note.txt"]);
    let found = fs.open_file("My Documents/INNER NOTE.TXT").unwrap();
    assert_eq!(found.size, 6);
}

// Catches LFN renames losing the entry or leaving the old name behind:
// renaming within a directory and across directories must move the whole
// record run, report the new location, and keep the file contents.
#[test]
fn rename_to_a_long_name_moves_the_record_run() {
    let mut fs = mounted_writable_fixture();
    let outcome = fs.rename("HELLO.TXT", "hello world.txt").unwrap();
    assert_eq!(outcome.moved, Some(((2, 0), (2, 4))));
    assert_eq!(outcome.replaced, None);
    assert_eq!(names(&mut fs, ""), ["SUBDIR", "hello world.txt"]);
    let desc = fs.open_file("hello world.txt").unwrap();
    let mut out = [0u8; 11];
    assert_eq!(fs.read_range(&desc, 0, &mut out), Ok(11));
    assert_eq!(&out, b"hello world");

    // 別directoryへLFN名のまま移し、さらに8.3名へ戻す。
    let outcome = fs
        .rename("hello world.txt", "SUBDIR/moved greeting.txt")
        .unwrap();
    assert!(outcome.moved.is_some());
    assert_eq!(names(&mut fs, ""), ["SUBDIR"]);
    assert_eq!(names(&mut fs, "SUBDIR"), ["moved greeting.txt"]);
    fs.rename("SUBDIR/moved greeting.txt", "SUBDIR/SHORT.TXT")
        .unwrap();
    assert_eq!(names(&mut fs, "SUBDIR"), ["SHORT.TXT"]);
}

// Catches unlink leaving orphaned LFN records that would attach to a later
// entry: deleting a long-named file must mark its whole run deleted.
#[test]
fn unlink_marks_the_long_record_run_deleted() {
    let mut fs = mounted_writable_fixture();
    fs.create_file("to be removed.txt").unwrap();
    fs.unlink_file("to be removed.txt").unwrap();
    let root = sector_of(&fs, 33);
    // LFN 2個とalias entryの3 slotがすべて削除跡になる。
    assert!((2..5).all(|index| root[index * 32] == 0xe5));
    assert_eq!(names(&mut fs, ""), ["HELLO.TXT", "SUBDIR"]);
}

// Catches the append path failing to grow the directory: once the
// one-sector root fills up, the next long entry must continue into a newly
// linked cluster and every name must stay listed.
#[test]
fn long_entries_spill_into_a_new_directory_cluster() {
    let mut fs = mounted_writable_fixture();
    // 1 file = LFN 1個 + alias entryの2 slot。rootの残り14 slotを7個で
    // 埋め、8個目が新clusterへ溢れる。
    let created: Vec<String> = (0..8).map(|n| std::format!("long name {n}")).collect();
    for name in &created {
        fs.create_file(name).unwrap();
    }
    let listed = names(&mut fs, "");
    assert_eq!(listed.len(), 10);
    assert!(created.iter().all(|name| listed.contains(name)));
    let last = fs.open_file("long name 7").unwrap();
    assert_ne!(last.dir_cluster, 2);
}

// Catches a cross-directory move leaving the source alias behind: when a
// long-named file moves to another directory under an 8.3 name, both its
// LFN records and its alias entry must disappear from the old directory.
#[test]
fn moving_a_long_named_file_under_a_short_name_removes_the_alias() {
    let mut fs = mounted_writable_fixture();
    fs.create_file("long file.txt").unwrap();
    let outcome = fs.rename("long file.txt", "SUBDIR/X.TXT").unwrap();
    assert!(outcome.moved.is_some());
    assert_eq!(names(&mut fs, ""), ["HELLO.TXT", "SUBDIR"]);
    assert_eq!(names(&mut fs, "SUBDIR"), ["X.TXT"]);
    let root = sector_of(&fs, 33);
    assert_eq!((root[2 * 32], root[3 * 32]), (0xe5, 0xe5));
}

// Catches non-ASCII names being mangled on the way to or from disk: a
// Japanese name must be written as UCS-2 LFN records, listed back as the
// same UTF-8, resolve by that name, and get an alias of one `_` per char.
#[test]
fn japanese_names_round_trip_through_lfn_records() {
    let mut fs = mounted_writable_fixture();
    let mut desc = fs.create_file("メモ.txt").unwrap();
    assert_eq!(fs.write_range(&mut desc, 0, b"hi"), Ok(2));
    fs.create_dir("日本語のフォルダ").unwrap();
    fs.create_file("日本語のフォルダ/中身.md").unwrap();

    assert_eq!(
        names(&mut fs, ""),
        ["HELLO.TXT", "SUBDIR", "メモ.txt", "日本語のフォルダ"]
    );
    assert_eq!(names(&mut fs, "日本語のフォルダ"), ["中身.md"]);
    assert_eq!(fs.open_file("メモ.txt").unwrap().size, 2);
    // aliasは非ASCIIの1文字を`_`1個にした8.3名で、そのpathでも開ける。
    assert_eq!(&alias_candidate("メモ.txt", 1), b"__~1    TXT");
    assert_eq!(fs.open_file("__~1.TXT").unwrap().size, 2);
    // LFN recordはUTF-16の文字単位で、2文字+`.txt`の6文字は1 recordに収まる。
    let records = lfn_records("メモ.txt", 0);
    assert_eq!(records.len(), 1);
    // 「メ」はU+30E1、「モ」はU+30E2で、little endianのUCS-2として並ぶ。
    assert_eq!(&records[0][1..5], &[0xe1, 0x30, 0xe2, 0x30]);
}

// Catches the 20-record LFN limit being cut short: a 255-character name
// needs all 20 records, and must be listed back whole.
#[test]
fn a_255_character_name_uses_all_twenty_records() {
    let mut fs = mounted_writable_fixture();
    let name = "n".repeat(255);
    assert_eq!(lfn_records(&name, 0).len(), 20);
    fs.create_file(&name).unwrap();
    assert!(names(&mut fs, "").contains(&name));
    assert!(fs.open_file(&name).is_ok());
}

// Catches names the LFN encoding cannot carry being accepted: characters
// outside the BMP and control characters are rejected before any write.
#[test]
fn non_bmp_and_control_characters_are_rejected() {
    let mut fs = mounted_writable_fixture();
    let before = *sector_of(&fs, 33);
    for name in ["絵文字😀.txt", "tab\there", "bell\u{7}", "del\u{7f}"] {
        assert!(
            matches!(fs.create_file(name), Err(FatError::InvalidName)),
            "{name:?}"
        );
    }
    assert_eq!(sector_of(&fs, 33), &before);
}

// Catches a foreign LFN whose UTF-8 form exceeds the 255-byte name field
// overflowing the buffer: such an entry must fall back to its 8.3 alias.
#[test]
fn lfn_names_too_long_for_utf8_fall_back_to_the_alias() {
    let mut fs = mounted_writable_fixture();
    // 漢字100文字はUTF-16では100 unitだが、UTF-8では300 byteになる。
    let name = "字".repeat(100);
    let mut scratch = [0u8; 512];
    let slot = fs.reserve_long_entry(2, &name, None, &mut scratch).unwrap();
    fs.write_long_entry(&slot, &name, &mut scratch, |record| {
        record[11] = 0x20;
    })
    .unwrap();
    let listed = names(&mut fs, "");
    // basisは`_`8文字で、tailの分だけ切り詰めたaliasになる。
    assert!(listed.contains(&String::from("______~1")), "{listed:?}");
}

// Catches a foreign LFN that path resolution cannot take back being listed
// as is: a name with `/` or `\`, or exactly `.` or `..`, would show up in
// `ls` yet fail to open (or open another entry), so such an entry must be
// listed by its 8.3 alias, and that alias must resolve to the same entry.
#[test]
fn lfn_names_that_are_not_path_components_fall_back_to_the_alias() {
    let mut fs = mounted_writable_fixture();
    let mut scratch = [0u8; 512];
    let foreign = ["a/b", "x\\y", ".", ".."];
    for (size, name) in (1u32..).zip(foreign) {
        let slot = fs.reserve_long_entry(2, name, None, &mut scratch).unwrap();
        fs.write_long_entry(&slot, name, &mut scratch, |record| {
            record[11] = 0x20;
            record[28..32].copy_from_slice(&size.to_le_bytes());
        })
        .unwrap();
    }
    let listed = names(&mut fs, "");
    for name in foreign {
        assert!(!listed.iter().any(|entry| entry == name), "{listed:?}");
    }
    for (size, alias) in (1u32..).zip(["A_B~1", "X_Y~1", "_~1", "_~2"]) {
        assert!(listed.contains(&String::from(alias)), "{listed:?}");
        assert_eq!(fs.stat(alias).unwrap().size, size, "{alias}");
    }
}

/// rootの残りを2 slotにする。HELLO.TXTとSUBDIRの後へ8.3名のfileを12個
/// 置き、index 14と15だけを空ける。
fn leave_two_root_slots<const N: usize>(fs: &mut Fat32<MemoryReader<N>>, skip: &str) {
    for name in ["A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L"] {
        let name = std::format!("{name}.TXT");
        if name != skip {
            fs.create_file(&name).unwrap();
        }
    }
}

// Catches the directory tail being reserved one cluster short when a long
// name needs two new clusters: a newly linked cluster was counted twice, so
// the write ran off the chain with CorruptChain after leaving orphan LFN
// records. 21 slots must fit 2 in root, 16 in cluster 3 and 3 in cluster 6.
#[test]
fn a_long_name_that_needs_two_new_clusters_is_written_whole() {
    let mut fs = mounted_writable_fixture();
    leave_two_root_slots(&mut fs, "");
    let name = "n".repeat(255);
    let desc = fs.create_file(&name).unwrap();
    assert_eq!((desc.dir_cluster, desc.dir_index), (6, 2));
    assert_eq!(sector_of(&fs, 37)[3 * 32], 0x00);
    let listed = names(&mut fs, "");
    assert_eq!(listed.len(), 15);
    assert_eq!(listed.last(), Some(&name));
    assert_eq!(fs.open_file(&name).unwrap().dir_cluster, 6);
}

// Catches a rename losing the file when the destination needs two new
// directory clusters: the source entry is removed only after the space is
// reserved, so the renamed file must keep its data under the new name.
#[test]
fn renaming_to_a_long_name_that_needs_two_new_clusters_keeps_the_file() {
    let mut fs = mounted_writable_fixture();
    let mut desc = fs.create_file("A.TXT").unwrap();
    assert_eq!(fs.write_range(&mut desc, 0, b"keep me"), Ok(7));
    leave_two_root_slots(&mut fs, "A.TXT");
    let name = "n".repeat(255);
    fs.rename("A.TXT", &name).unwrap();
    assert!(matches!(fs.open_file("A.TXT"), Err(FatError::NotFound)));
    let renamed = fs.open_file(&name).unwrap();
    assert_eq!(renamed.size, 7);
    let mut data = [0; 7];
    assert_eq!(fs.read_range(&renamed, 0, &mut data), Ok(7));
    assert_eq!(&data, b"keep me");
}

// Catches the reservation counting one slot too many: a name of two LFN
// records and its alias need three slots, so with two left in root the
// alias must go to the start of a newly linked cluster.
#[test]
fn a_long_entry_one_slot_larger_than_the_free_tail_links_a_cluster() {
    let mut fs = mounted_writable_fixture();
    leave_two_root_slots(&mut fs, "");
    let desc = fs.create_file("long name twenty").unwrap();
    assert_eq!((desc.dir_cluster, desc.dir_index), (3, 0));
    let listed = names(&mut fs, "");
    assert_eq!(listed.len(), 15);
    assert_eq!(listed.last().map(String::as_str), Some("long name twenty"));
}

// Catches the end marker not following an append: a record left behind
// after the old end marker must stay hidden, so the slot right after the
// new records is cleared.
#[test]
fn an_append_clears_the_slot_after_its_records() {
    let mut sectors = writable_sectors();
    // rootの終端印はslot 2。2 slotの名前はslot 2と3へ入り、slot 4が次の終端になる。
    write_directory_entry(&mut sectors[2].1, 4, b"STALE   TXT", 0x20, 0, 0);
    let mut fs = Fat32::mount(MemoryReader::with_sectors(sectors)).unwrap();
    fs.create_file("long name").unwrap();
    assert_eq!(names(&mut fs, ""), ["HELLO.TXT", "SUBDIR", "long name"]);
    assert_eq!(sector_of(&fs, 33)[4 * 32], 0x00);
}

// Catches stale records in the directory's next cluster surfacing when an
// append ends exactly at a cluster boundary: the next cluster of the chain
// becomes the end of the directory and is cleared.
#[test]
fn an_append_that_fills_a_cluster_clears_the_next_cluster() {
    let mut sectors = writable_sectors();
    // rootをcluster 2 → 3のchainにし、cluster 3（lba 34）へ古いrecordを残す。
    write_fat_entry(&mut sectors[1].1, 2, 3);
    write_fat_entry(&mut sectors[1].1, 3, 0x0fff_ffff);
    write_directory_entry(&mut sectors[3].1, 0, b"STALE   TXT", 0x20, 0, 0);
    let mut fs = Fat32::mount(MemoryReader::with_sectors(sectors)).unwrap();
    leave_two_root_slots(&mut fs, "");
    fs.create_file("long name").unwrap();
    let listed = names(&mut fs, "");
    assert_eq!(listed.len(), 15);
    assert!(!listed.iter().any(|name| name == "STALE.TXT"));
    assert!(sector_of(&fs, 34).iter().all(|&byte| byte == 0));
}

// Catches the end marker being kept in the wrong place when records end at
// a sector boundary inside a cluster: the next sector of the same cluster
// becomes the end of the directory and is cleared, and the sector that
// holds the new records keeps every earlier entry.
#[test]
fn an_append_that_fills_a_sector_clears_the_next_sector_of_the_cluster() {
    let mut second = [0; 512];
    write_directory_entry(&mut second, 0, b"STALE   TXT", 0x20, 0, 0);
    let mut fs = mounted_two_sector_cluster_fixture(short_entries(14), second);
    let desc = fs.create_file("long name").unwrap();
    assert_eq!((desc.dir_cluster, desc.dir_index), (2, 15));
    let listed = names(&mut fs, "");
    assert_eq!(listed.len(), 15);
    assert_eq!(listed[0], "E00.TXT");
    assert_eq!(listed.last().map(String::as_str), Some("long name"));
    assert!(sector_of(&fs, 34).iter().all(|&byte| byte == 0));
}

// Catches the free slot being located by the wrong index in a cluster of
// several sectors: an end marker at the start of the second sector is
// slot 16, so the new records go after the sixteen existing entries.
#[test]
fn an_end_marker_in_a_later_sector_of_the_cluster_is_found_by_its_slot() {
    let mut fs = mounted_two_sector_cluster_fixture(short_entries(16), [0; 512]);
    let desc = fs.create_file("long name").unwrap();
    assert_eq!((desc.dir_cluster, desc.dir_index), (2, 17));
    let listed = names(&mut fs, "");
    assert_eq!(listed.len(), 17);
    assert_eq!(listed[0], "E00.TXT");
    assert_eq!(listed.last().map(String::as_str), Some("long name"));
}

// Catches the LFN run of an unlinked entry reaching back across a deleted
// record: an LFN record before the deleted one belongs to no entry (the
// listing does not attach it either), so unlinking leaves it alone.
#[test]
fn unlinking_stops_the_lfn_run_at_a_deleted_record() {
    let mut fat = [0; 512];
    write_fat_entry(&mut fat, 2, 0x0fff_ffff);
    let mut root = [0; 512];
    write_lfn_records(&mut root, 0, "orphan", b"ORPHAN  TXT");
    // record 1は削除済みのLFN chunk、record 2が消すentry。
    root[32] = 0xe5;
    root[32 + 11] = 0x0f;
    write_directory_entry(&mut root, 2, b"FILE    TXT", 0x20, 0, 0);
    let mut fs = Fat32::mount(MemoryReader::with_sectors([
        (0, valid_boot_sector()),
        (32, fat),
        (288, root),
    ]))
    .unwrap();
    fs.unlink_file("FILE.TXT").unwrap();
    let root = sector_of(&fs, 288);
    assert_eq!([root[0], root[64]], [0x41, 0xe5]);
}

// Catches the record index of an entry and its LFN records in the second
// sector of a cluster being computed as if they were in the first: unlink
// must find and delete exactly those three records.
#[test]
fn unlinking_an_entry_in_the_second_sector_of_its_cluster() {
    let mut second = [0; 512];
    write_lfn_records(&mut second, 0, "late file name", b"LATEFI~1TXT");
    write_directory_entry(&mut second, 2, b"LATEFI~1TXT", 0x20, 0, 0);
    let mut fs = mounted_two_sector_cluster_fixture(short_entries(16), second);
    fs.unlink_file("late file name").unwrap();
    let second = sector_of(&fs, 34);
    assert_eq!([second[0], second[32], second[64]], [0xe5; 3]);
    assert_eq!(names(&mut fs, "").len(), 16);
}
