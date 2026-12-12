use super::*;

#[test]
fn short_name_normalizes_and_rejects_unconvertible_names() {
    assert_eq!(to_short_name("guest.txt"), Some(*b"GUEST   TXT"));
    assert_eq!(to_short_name("A"), Some(*b"A          "));
    assert_eq!(to_short_name("A.B"), Some(*b"A       B  "));
    assert_eq!(to_short_name("MYFILE~1.DAT"), Some(*b"MYFILE~1DAT"));
    assert!(to_short_name("long file.txt").is_none());
    assert!(to_short_name("TOOLONGNM.TXT").is_none());
    assert!(to_short_name("A.TXTEX").is_none());
    assert!(to_short_name("A.B.C").is_none());
    assert!(to_short_name(".hidden").is_none());
}

// Catches create_file writing a malformed entry, skipping the
// terminator, or failing to match an existing normalized name.
#[test]
fn create_file_writes_entry_and_reuses_existing() {
    let mut fs = mounted_writable_fixture();
    let desc = fs.create_file("new.txt").unwrap();
    assert_eq!((desc.first_cluster, desc.size), (0, 0));
    assert_eq!((desc.dir_cluster, desc.dir_index), (2, 2));

    // 書かれたentryの名前・属性と、次slotの終端印を確認する。
    let root = sector_of(&fs, 33);
    // 小文字だけの名前はLFNを作らず、`NTRes`の印（base 0x08・拡張子0x10）
    // で小文字として見せる。
    assert_eq!(&root[64..75], b"NEW     TXT");
    assert_eq!(root[75], 0x20);
    assert_eq!(root[76], 0x18);
    assert_eq!(root[96], 0x00);

    let mut names = Vec::new();
    fs.for_each_root_entry(|entry| names.push(String::from(entry.name())))
        .unwrap();
    assert!(names.contains(&String::from("new.txt")));

    // 大文字で作り直してもLFNではなく同じentryを返し、subdirの
    // directory名や8.3に直せない名前は拒否する。
    let again = fs.create_file("NEW.TXT").unwrap();
    assert_eq!((again.dir_cluster, again.dir_index), (2, 2));
    assert!(matches!(
        fs.create_file("subdir"),
        Err(FatError::IsDirectory)
    ));
    assert!(matches!(
        fs.create_file("trailing dot."),
        Err(FatError::InvalidName)
    ));
    assert!(matches!(
        fs.create_file("HELLO.TXT/CHILD.TXT"),
        Err(FatError::NotDirectory)
    ));
}

// Catches create_file keeping an existing file's bytes: like POSIX
// `creat`, it must empty the entry (size 0, no first cluster) and return
// every cluster of the old chain to the FAT, so a shorter rewrite leaves
// no stale tail behind.
#[test]
fn create_file_truncates_an_existing_file_and_frees_its_chain() {
    let mut fs = mounted_writable_fixture();
    let mut desc = fs.create_file("NEW.TXT").unwrap();
    // 1 cluster（512 byte）を越える600 byteで、chainを2 clusterにする。
    assert_eq!(fs.write_range(&mut desc, 0, &[b'x'; 600]).unwrap(), 600);
    assert_eq!((desc.first_cluster, desc.size), (3, 600));
    let second = read_u32(sector_of(&fs, 32), 3 * 4) & 0x0fff_ffff;
    assert!(
        (6..0x0fff_fff8).contains(&second),
        "second cluster {second}"
    );

    // 大小文字の違う名前でも同じentryを開き、長さ0へ切り詰める。
    let mut again = fs.create_file("new.txt").unwrap();
    assert_eq!((again.first_cluster, again.size), (0, 0));
    assert_eq!((again.dir_cluster, again.dir_index), (2, 2));
    // dir entryも空になり、chainの2 clusterはどちらもfreeへ戻る。
    let root = sector_of(&fs, 33);
    assert_eq!(read_u32(root, 64 + 28), 0);
    assert_eq!(read_u16(root, 64 + 26), 0);
    assert_eq!(read_u16(root, 64 + 20), 0);
    let fat = sector_of(&fs, 32);
    assert_eq!(read_u32(fat, 3 * 4) & 0x0fff_ffff, 0);
    assert_eq!(read_u32(fat, second as usize * 4) & 0x0fff_ffff, 0);

    // 短い内容で書き直すと、前の内容の続きは残らない。
    assert_eq!(fs.write_range(&mut again, 0, b"hi").unwrap(), 2);
    let reopened = fs.open_file("NEW.TXT").unwrap();
    assert_eq!(reopened.size(), 2);
    let mut buf = [0; 8];
    assert_eq!(fs.read_range(&reopened, 0, &mut buf).unwrap(), 2);
    assert_eq!(&buf[..2], b"hi");
}

// Catches create_file truncating through a corrupt chain: like
// unlink_file it must refuse with CorruptChain before touching the entry
// or the FAT.
#[test]
fn create_file_refuses_to_truncate_a_corrupt_chain() {
    let mut fat = writable_fat();
    write_fat_entry(&mut fat, 4, 4);
    let mut root = [0; 512];
    write_directory_entry(&mut root, 0, b"LOOP    TXT", 0x20, 4, 5);
    let mut fs = Fat32::mount(MemoryReader::with_sectors([
        (0, writable_boot_sector()),
        (32, fat),
        (33, root),
    ]))
    .unwrap();
    assert!(matches!(
        fs.create_file("LOOP.TXT"),
        Err(FatError::CorruptChain)
    ));
    let root = sector_of(&fs, 33);
    assert_eq!(read_u32(root, 28), 5);
    assert_eq!(read_u16(root, 26), 4);
    assert_eq!(read_u32(sector_of(&fs, 32), 4 * 4) & 0x0fff_ffff, 4);
}

// Catches write_range skipping cluster allocation, writing the wrong
// LBA, or forgetting the dir entry write-back.
#[test]
fn write_range_allocates_clusters_and_syncs_dir_entry() {
    let mut fs = mounted_writable_fixture();
    let mut desc = fs.create_file("NEW.TXT").unwrap();
    assert_eq!(fs.write_range(&mut desc, 0, b"hi").unwrap(), 2);
    assert_eq!((desc.first_cluster, desc.size), (3, 2));

    // data sectorへ内容が書かれ、残りは割当時のzero-fillのまま。
    let data = sector_of(&fs, 34);
    assert_eq!(&data[..4], b"hi\0\0");
    // dir entryがcluster 3・size 2へ更新されている。
    let root = sector_of(&fs, 33);
    assert_eq!(read_u32(root, 64 + 28), 2);
    assert_eq!(read_u16(root, 64 + 26), 3);

    // 開き直して同じ内容が読める。
    let reopened = fs.open_file("NEW.TXT").unwrap();
    let mut buf = [0; 8];
    assert_eq!(fs.read_range(&reopened, 0, &mut buf).unwrap(), 2);
    assert_eq!(&buf[..2], b"hi");
}

// Catches write_range breaking at a cluster boundary, corrupting the
// FAT chain, or accepting a sparse offset.
#[test]
fn write_range_extends_across_clusters_and_rejects_sparse_offsets() {
    let mut fs = mounted_writable_fixture();
    let mut desc = fs.create_file("NEW.TXT").unwrap();
    let data = [0xab; 700];
    assert_eq!(fs.write_range(&mut desc, 0, &data).unwrap(), 700);
    assert_eq!(desc.size, 700);

    // spc=1なのでcluster 3と4を繋ぐはずだったが、4はHELLO.TXT使用中。
    // 実際は3と6が割り当てられ、fat[3]=6・fat[6]=EOCになる。
    let fat = sector_of(&fs, 32);
    assert_eq!(read_u32(fat, 3 * 4) & 0x0fff_ffff, 6);
    assert_eq!(read_u32(fat, 6 * 4) & 0x0fff_ffff, 0x0fff_ffff);
    assert_eq!(&sector_of(&fs, 34)[..4], &[0xab; 4]);
    assert_eq!(&sector_of(&fs, 37)[..4], &[0xab; 4]);
    // 2 cluster目は188 byteだけ書かれ、残りは割当時のzero-fillのまま。
    assert_eq!(
        &sector_of(&fs, 37)[184..192],
        &[0xab, 0xab, 0xab, 0xab, 0, 0, 0, 0]
    );

    // cluster境界をまたぐ部分を読み戻す。
    let reopened = fs.open_file("NEW.TXT").unwrap();
    let mut buf = [0; 700];
    assert_eq!(fs.read_range(&reopened, 0, &mut buf).unwrap(), 700);
    assert_eq!(buf, data);

    // sizeを越えるoffsetは穴あきwriteになるため拒否する。
    assert!(matches!(
        fs.write_range(&mut desc, 701, b"x"),
        Err(FatError::InvalidOffset)
    ));
    // 末尾への追記は受理され、sizeが延びる。
    assert_eq!(fs.write_range(&mut desc, 700, b"zz").unwrap(), 2);
    assert_eq!(desc.size, 702);
}

// Catches a write that covers only part of a sector skipping the read of
// that sector: the bytes around the written range would come back as zeros
// instead of the file's earlier content.
#[test]
fn write_range_keeps_the_rest_of_a_partially_written_sector() {
    let mut fs = mounted_writable_fixture();
    let mut desc = fs.create_file("NEW.TXT").unwrap();
    let mut data = [0u8; 700];
    for (index, byte) in data.iter_mut().enumerate() {
        *byte = (index % 251) as u8 + 1;
    }
    assert_eq!(fs.write_range(&mut desc, 0, &data).unwrap(), 700);
    // 1番目のsectorと2番目のsectorの途中へ、数byteずつ書く。
    assert_eq!(fs.write_range(&mut desc, 100, b"mid").unwrap(), 3);
    assert_eq!(fs.write_range(&mut desc, 600, b"end").unwrap(), 3);
    data[100..103].copy_from_slice(b"mid");
    data[600..603].copy_from_slice(b"end");

    let reopened = fs.open_file("NEW.TXT").unwrap();
    let mut buf = [0; 700];
    assert_eq!(fs.read_range(&reopened, 0, &mut buf).unwrap(), 700);
    assert_eq!(buf, data);
}

// Catches write_range treating the gap between a short cluster chain and a
// larger recorded size as room to grow: writing a byte inside the claimed
// size would allocate and zero-fill clusters up to that size, which on a
// real volume can use up all free space.
#[test]
fn write_range_rejects_a_size_beyond_the_cluster_chain_without_allocating() {
    // HELLO.TXTは1 clusterのchainしか持たず、NOCHAIN.TXTはclusterを持たない。
    // どちらもsizeは5000 byte（spc=1で10 cluster分）と記録されている。
    let mut root = [0; 512];
    write_directory_entry(&mut root, 0, b"HELLO   TXT", 0x20, 4, 5000);
    write_directory_entry(&mut root, 1, b"NOCHAIN TXT", 0x20, 0, 5000);
    let mut sectors = writable_sectors();
    sectors[2] = (33, root);
    let mut fs = Fat32::mount(MemoryReader::with_sectors(sectors)).unwrap();

    for name in ["HELLO.TXT", "NOCHAIN.TXT"] {
        let mut desc = fs.open_file(name).unwrap();
        assert!(
            matches!(
                fs.write_range(&mut desc, 2500, b"x"),
                Err(FatError::CorruptChain)
            ),
            "{name}"
        );
        assert_eq!(
            (desc.size, desc.first_cluster),
            (5000, if name == "HELLO.TXT" { 4 } else { 0 })
        );
    }
    // 拒否の前には何も書かない。FATは元のままで、free clusterも確保していない。
    assert_eq!(sector_of(&fs, 32), &writable_fat());
    assert_eq!(sector_of(&fs, 33), &root);
}

// Catches find_free_dir_slot failing to extend a full directory's
// cluster chain.
#[test]
fn create_file_extends_a_full_directory() {
    let mut root = [0; 512];
    for index in 0..16u32 {
        let mut name = [b' '; 11];
        name[..6].copy_from_slice(b"FILE00");
        name[4] = b'0' + (index / 10) as u8;
        name[5] = b'0' + (index % 10) as u8;
        write_directory_entry(&mut root, index as usize, &name, 0x20, 10 + index, 0);
    }
    let mut fs = Fat32::mount(MemoryReader::with_sectors([
        (0, writable_boot_sector()),
        (32, writable_fat()),
        (33, root),
        (34, [0; 512]),
        (37, [0; 512]),
    ]))
    .unwrap();

    let desc = fs.create_file("NEW.TXT").unwrap();
    // root chainがcluster 3へ延び、先頭slotへentryが作られる。
    assert_eq!((desc.dir_cluster, desc.dir_index), (3, 0));
    let fat = sector_of(&fs, 32);
    assert_eq!(read_u32(fat, 2 * 4) & 0x0fff_ffff, 3);
    assert_eq!(read_u32(fat, 3 * 4) & 0x0fff_ffff, 0x0fff_ffff);
    let extended = sector_of(&fs, 34);
    assert_eq!(&extended[..11], b"NEW     TXT");
    assert_eq!(extended[32], 0x00);
}

// Catches create_file writing the terminator one slot past a
// sector-boundary slot into the same scratch buffer (which would
// overflow) instead of zeroing the following sector.
#[test]
fn create_file_moves_a_sector_boundary_terminator_to_the_next_sector() {
    // spc=2のvolume: cluster 2はlba 33と34、終端はslot 15（sector 0の
    // 末尾）にあり、次の終端はsector 1の先頭へ移るはずである。
    let mut boot = writable_boot_sector();
    boot[13] = 2;
    write_u32(&mut boot, 32, 131_100);

    let mut root_first = [0; 512];
    for index in 0..15u32 {
        let mut name = [b' '; 11];
        name[..6].copy_from_slice(b"FILE00");
        name[4] = b'0' + (index / 10) as u8;
        name[5] = b'0' + (index % 10) as u8;
        write_directory_entry(&mut root_first, index as usize, &name, 0x20, 10 + index, 0);
    }
    let mut root_second = [0; 512];
    root_second[7] = 0xaa; // stale garbage: 終端の次sectorは上書きで消す

    let mut fs = Fat32::mount(MemoryReader::with_sectors([
        (0, boot),
        (32, writable_fat()),
        (33, root_first),
        (34, root_second),
        (35, [0; 512]),
        (36, [0; 512]),
    ]))
    .unwrap();

    let desc = fs.create_file("NEW.TXT").unwrap();
    assert_eq!((desc.dir_cluster, desc.dir_index), (2, 15));
    // entryはsector 0の末尾へ、終端はsector 1の先頭へ書かれる。
    let first = sector_of(&fs, 33);
    assert_eq!(&first[480..491], b"NEW     TXT");
    assert!(sector_of(&fs, 34).iter().all(|byte| *byte == 0));
}

// Catches alloc_cluster ignoring a fully-used FAT or set_fat_entry
// clobbering the reserved high nibble.
#[test]
fn exhausted_fat_reports_no_space() {
    let mut fat = [0; 512];
    for cluster in 0..128u32 {
        write_fat_entry(&mut fat, cluster, 0x0fff_ffff);
    }
    let mut fs = Fat32::mount(MemoryReader::with_sectors([
        (0, writable_boot_sector()),
        (32, fat),
        (33, [0; 512]),
    ]))
    .unwrap();

    let mut desc = fs.create_file("NEW.TXT").unwrap();
    assert!(matches!(
        fs.write_range(&mut desc, 0, b"x"),
        Err(FatError::NoSpace)
    ));
}

/// `mounted_writable_fixture`と同じ内容を`fat_count=2`で置いたvolume。
/// FATはlba 32と33の2面で、data領域はlba 34から始まり、cluster `n`は
/// lba `32 + n`。index 2がFAT第2面である。
fn mirrored_sectors() -> [(u32, [u8; 512]); 12] {
    let mut boot = writable_boot_sector();
    boot[16] = 2;

    let mut root = [0; 512];
    write_directory_entry(&mut root, 0, b"HELLO   TXT", 0x20, 4, 11);
    write_directory_entry(&mut root, 1, b"SUBDIR     ", 0x10, 5, 0);
    let mut hello = [0; 512];
    hello[..11].copy_from_slice(b"hello world");
    let mut subdir = [0; 512];
    write_directory_entry(&mut subdir, 0, b".          ", 0x10, 5, 0);
    write_directory_entry(&mut subdir, 1, b"..         ", 0x10, 2, 0);

    let mut sectors = [(0, [0; 512]); 12];
    sectors[0] = (0, boot);
    sectors[1] = (32, writable_fat());
    sectors[2] = (33, writable_fat());
    sectors[3] = (34, root);
    sectors[5] = (36, hello);
    sectors[6] = (37, subdir);
    for (index, sector) in sectors.iter_mut().enumerate().skip(4) {
        sector.0 = 31 + index as u32;
    }
    sectors
}

fn mounted_mirrored_fixture() -> Fat32<MemoryReader<12>> {
    Fat32::mount(MemoryReader::with_sectors(mirrored_sectors())).unwrap()
}

fn assert_fats_mirrored(fs: &Fat32<MemoryReader<12>>) {
    assert_eq!(sector_of(fs, 32), sector_of(fs, 33));
}

// Catches set_fat_entry updating only the first FAT: allocation by
// create+write and freeing by unlink must reach both copies.
#[test]
fn mirrored_fats_match_after_write_and_unlink() {
    let mut fs = mounted_mirrored_fixture();
    let mut desc = fs.create_file("NEW.TXT").unwrap();
    assert_eq!(fs.write_range(&mut desc, 0, &[0xab; 700]).unwrap(), 700);
    assert_eq!(read_u32(sector_of(&fs, 32), 3 * 4) & 0x0fff_ffff, 6);
    assert_fats_mirrored(&fs);

    fs.unlink_file("NEW.TXT").unwrap();
    assert_eq!(read_u32(sector_of(&fs, 32), 3 * 4) & 0x0fff_ffff, 0);
    assert_eq!(sector_of(&fs, 32), &writable_fat());
    assert_fats_mirrored(&fs);
}

#[test]
fn mirrored_fats_match_after_create_dir() {
    let mut fs = mounted_mirrored_fixture();
    fs.create_dir("NEWDIR").unwrap();
    assert_eq!(
        read_u32(sector_of(&fs, 32), 3 * 4) & 0x0fff_ffff,
        0x0fff_ffff
    );
    assert_fats_mirrored(&fs);
}

// rename over an existing file frees the replaced chain (cluster 4).
#[test]
fn mirrored_fats_match_after_rename_replace() {
    let mut fs = mounted_mirrored_fixture();
    let mut desc = fs.create_file("OLD.TXT").unwrap();
    assert_eq!(fs.write_range(&mut desc, 0, b"new data").unwrap(), 8);
    fs.rename("OLD.TXT", "HELLO.TXT").unwrap();
    assert_eq!(read_u32(sector_of(&fs, 32), 4 * 4) & 0x0fff_ffff, 0);
    assert_fats_mirrored(&fs);
}

// Catches the first FAT mutation leaving a stale-but-valid FSInfo
// untouched: the kernel never reads it, so it must be normalized to the
// spec-legal "unknown" instead of publishing old counts forever.
#[test]
fn first_fat_mutation_marks_stale_fsinfo_unknown() {
    let mut fs = mounted_fsinfo_fixture(fsinfo_sector(false));
    fs.create_dir("NEWDIR").unwrap();
    let fsinfo = sector_of(&fs, 1);
    assert_eq!(read_u32(fsinfo, 0), 0x4161_5252);
    assert_eq!(read_u32(fsinfo, 484), 0x6141_7272);
    assert_eq!(read_u32(fsinfo, 488), 0xffff_ffff);
    assert_eq!(read_u32(fsinfo, 492), 0xffff_ffff);
    assert_eq!(read_u32(fsinfo, 508), 0xaa55_0000);
}

// Catches a BPB that points at a sector never initialized as FSInfo
// (e.g. a freshly formatted image): the first mutation must write a
// complete valid FSInfo, signatures included.
#[test]
fn first_fat_mutation_repairs_an_uninitialized_fsinfo_sector() {
    let mut fs = mounted_fsinfo_fixture([0; 512]);
    fs.create_dir("NEWDIR").unwrap();
    let fsinfo = sector_of(&fs, 1);
    assert_eq!(read_u32(fsinfo, 0), 0x4161_5252);
    assert_eq!(read_u32(fsinfo, 484), 0x6141_7272);
    assert_eq!(read_u32(fsinfo, 488), 0xffff_ffff);
    assert_eq!(read_u32(fsinfo, 508), 0xaa55_0000);
}

// Catches the mark overwriting whatever the BPB names as FSInfo: a sector
// with neither the lead signature nor all zeros holds something else (here
// a backup boot sector), and only a recognizable FSInfo or an
// uninitialized sector may be rewritten.
#[test]
fn first_fat_mutation_leaves_a_foreign_sector_named_as_fsinfo() {
    let backup_boot = writable_sectors()[0].1;
    let mut fs = mounted_fsinfo_fixture(backup_boot);
    fs.create_dir("NEWDIR").unwrap();
    assert_eq!(sector_of(&fs, 1), &backup_boot);
}

// Catches an FSInfo whose lead signature survives but whose other fields
// rotted: it is still recognizably FSInfo, so the mark rewrites it whole.
#[test]
fn first_fat_mutation_rewrites_a_damaged_fsinfo() {
    let mut damaged = fsinfo_sector(true);
    write_u32(&mut damaged, 484, 0);
    let mut fs = mounted_fsinfo_fixture(damaged);
    fs.create_dir("NEWDIR").unwrap();
    assert_eq!(sector_of(&fs, 1), &fsinfo_sector(true));
}

// Catches an unreadable FSInfo sector blocking every write: its content
// cannot be checked, so the mark skips it and FAT updates go ahead.
#[test]
fn an_unreadable_fsinfo_sector_does_not_block_writes() {
    let base = writable_sectors();
    let mut boot = base[0].1;
    write_u16(&mut boot, 48, 1);
    let mut sectors = base;
    sectors[0] = (0, boot);
    // lba 1 is absent from the fixture, so reading or writing it fails.
    let mut fs = Fat32::mount(MemoryReader::with_sectors(sectors)).unwrap();
    fs.create_dir("NEWDIR").unwrap();
    assert!(fs.stat("NEWDIR").unwrap().directory);
}

// Catches the mark judging an unreadable FSInfo sector by what its buffer
// held before the failed read: a cluster taken from a FAT sector of free
// entries leaves that buffer all zeros, which looks like an uninitialized
// FSInfo, yet the sector that could not be read must not be written.
#[test]
fn an_unreadable_fsinfo_sector_is_skipped_whatever_the_buffer_held() {
    // FAT sector 0（cluster 0..=127）は使用中、sector 1はfree。data領域は
    // lba 34から始まり、cluster 128はlba 160にある。lba 1は無い。
    let mut boot = writable_boot_sector();
    write_u16(&mut boot, 48, 1);
    write_u32(&mut boot, 36, 2);
    let mut full = [0; 512];
    for cluster in 0..128 {
        write_fat_entry(&mut full, cluster, 0x0fff_ffff);
    }
    let mut fs = Fat32::mount(MemoryReader::with_sectors([
        (0, boot),
        (32, full),
        (33, [0; 512]),
        (160, [0; 512]),
    ]))
    .unwrap();
    let mut scratch = [0; 512];
    assert_eq!(fs.alloc_cluster(&mut scratch), Ok(128));
    assert_eq!(read_u32(sector_of(&fs, 33), 0), 0x0fff_ffff);
}

// Catches the mark rewriting an FSInfo that already says "unknown": the
// sector stays exactly as it is, bytes the driver does not own included.
#[test]
fn an_fsinfo_already_marked_unknown_is_left_alone() {
    let mut fsinfo = fsinfo_sector(true);
    // 予約領域に他のtoolが残した印。書き直せば消える。
    fsinfo[4] = 0x5a;
    let mut fs = mounted_fsinfo_fixture(fsinfo);
    fs.create_dir("NEWDIR").unwrap();
    assert_eq!(sector_of(&fs, 1), &fsinfo);
}

// Catches the mark reaching volumes without an FSInfo pointer: writes
// must proceed without touching any extra sector (lba 1 is absent from
// the fixture, so a stray write would fail with MissingSector).
#[test]
fn volume_without_fsinfo_still_writes_normally() {
    let mut fs = mounted_writable_fixture();
    fs.create_dir("NEWDIR").unwrap();
    let mut desc = fs.create_file("NEW.TXT").unwrap();
    assert_eq!(fs.write_range(&mut desc, 0, &[0xab; 600]).unwrap(), 600);
    fs.unlink_file("NEW.TXT").unwrap();
}

// Catches allocation dropping a freed cluster: after unlink, the next
// file's growth must reuse free entries rather than skipping them.
#[test]
fn freed_cluster_is_reused_by_the_next_allocation() {
    let mut fs = mounted_writable_fixture();
    fs.unlink_file("HELLO.TXT").unwrap();
    assert_eq!(read_u32(sector_of(&fs, 32), 4 * 4) & 0x0fff_ffff, 0);
    let mut desc = fs.create_file("NEW.TXT").unwrap();
    assert_eq!(fs.write_range(&mut desc, 0, &[0xab; 600]).unwrap(), 600);
    assert_eq!(read_u32(sector_of(&fs, 32), 3 * 4) & 0x0fff_ffff, 4);
    assert_eq!(
        read_u32(sector_of(&fs, 32), 4 * 4) & 0x0fff_ffff,
        0x0fff_ffff
    );
}

// Catches a power-loss-mid-mirror image: FAT2 lost its copy while FAT1
// kept it. Mount must read FAT1's view, and the next mutation resyncs
// both copies instead of failing on the divergence.
#[test]
fn divergent_fat_mirror_still_reads_and_resyncs() {
    let mut sectors = mirrored_sectors();
    sectors[2] = (33, [0; 512]);
    let mut fs = Fat32::mount(MemoryReader::with_sectors(sectors)).unwrap();
    let mut out = Vec::new();
    fs.read_file("HELLO.TXT", |chunk| out.extend_from_slice(chunk))
        .unwrap();
    assert_eq!(out, b"hello world");
    fs.create_dir("NEWDIR").unwrap();
    assert_fats_mirrored(&fs);
}

// Catches the mirror loop writing a second copy on a fat_count=1
// volume: lba 33 is the root directory there and must keep its entries.
#[test]
fn single_fat_volume_does_not_write_past_its_fat() {
    let mut fs = mounted_writable_fixture();
    let mut desc = fs.create_file("NEW.TXT").unwrap();
    assert_eq!(fs.write_range(&mut desc, 0, &[0xab; 700]).unwrap(), 700);
    fs.create_dir("NEWDIR").unwrap();
    fs.unlink_file("NEW.TXT").unwrap();
    let root = sector_of(&fs, 33);
    assert_eq!(&root[0..11], b"HELLO   TXT");
    assert_eq!(&root[3 * 32..3 * 32 + 11], b"NEWDIR     ");
    assert!(fs.open_file("HELLO.TXT").is_ok());
}

// Catches a failed second-copy write being swallowed: the error must
// reach the caller even though the first copy was already written.
#[test]
fn second_fat_write_failure_is_reported() {
    let mut sectors = mirrored_sectors();
    sectors[2].0 = u32::MAX; // lba 33（FAT第2面）を欠落させる
    let mut fs = Fat32::mount(MemoryReader::with_sectors(sectors)).unwrap();
    let mut desc = fs.create_file("NEW.TXT").unwrap();
    assert!(matches!(
        fs.write_range(&mut desc, 0, b"x"),
        Err(FatError::Read(ReadError::MissingSector(33)))
    ));
    assert_eq!(
        read_u32(sector_of(&fs, 32), 3 * 4) & 0x0fff_ffff,
        0x0fff_ffff
    );
}

// Catches unlink failing to delete the LFN records, leaking the
// cluster chain, or leaving the deleted name resolvable.
#[test]
fn unlink_marks_the_entry_and_lfn_records_deleted_and_frees_the_chain() {
    let mut fs = mounted_unlink_lfn_fixture();
    assert_eq!(fs.unlink_file("Long File Name.txt").unwrap(), (2, 2));

    // LFN record 2個とshort entryが全て`0xe5`、終端はそのまま残る。
    let root = sector_of(&fs, 33);
    assert_eq!(root[0], 0xe5);
    assert_eq!(root[32], 0xe5);
    assert_eq!(root[64], 0xe5);
    assert_eq!(root[96], 0x00);

    // chain 4→5は解放され、rootのcluster 2は使われたまま。
    let fat = sector_of(&fs, 32);
    assert_eq!(read_u32(fat, 4 * 4) & 0x0fff_ffff, 0);
    assert_eq!(read_u32(fat, 5 * 4) & 0x0fff_ffff, 0);
    assert_eq!(read_u32(fat, 2 * 4) & 0x0fff_ffff, 0x0fff_ffff);

    // listingから消え、LFN名と8.3 aliasの両方が解決不能になる。
    let mut names = Vec::new();
    fs.for_each_root_entry(|entry| names.push(String::from(entry.name())))
        .unwrap();
    assert!(names.is_empty());
    assert!(matches!(
        fs.open_file("LONGFI~1.TXT"),
        Err(FatError::NotFound)
    ));
    assert!(matches!(
        fs.unlink_file("Long File Name.txt"),
        Err(FatError::NotFound)
    ));
}

// Catches unlink leaving the freed slot or clusters unavailable to a
// later create.
#[test]
fn unlink_frees_the_chain_and_the_slot_is_reused() {
    let mut fs = mounted_writable_fixture();
    let mut desc = fs.create_file("NEW.TXT").unwrap();
    assert_eq!(fs.write_range(&mut desc, 0, &[0xab; 700]).unwrap(), 700);
    // write_rangeの検証と同じく、chainは3→6へ割り当てられた。
    assert_eq!(fs.unlink_file("new.txt").unwrap(), (2, 2));
    let fat = sector_of(&fs, 32);
    assert_eq!(read_u32(fat, 3 * 4) & 0x0fff_ffff, 0);
    assert_eq!(read_u32(fat, 6 * 4) & 0x0fff_ffff, 0);

    // 同じ名で作り直すと削除跡slotを再利用し、解放されたclusterが
    // 再び割り当てられる。
    let mut recreated = fs.create_file("NEW.TXT").unwrap();
    assert_eq!(recreated.dir_location(), (2, 2));
    assert_eq!(fs.write_range(&mut recreated, 0, b"ok").unwrap(), 2);
    assert_eq!(recreated.first_cluster, 3);
    let mut buf = [0; 4];
    let read_back = fs.open_file("NEW.TXT").unwrap();
    assert_eq!(fs.read_range(&read_back, 0, &mut buf).unwrap(), 2);
    assert_eq!(&buf[..2], b"ok");
}

// Catches unlink deleting a directory, reporting success on a
// missing path, or marking the entry before validating the chain.
#[test]
fn unlink_rejects_directories_and_corrupt_chains_before_writing() {
    let mut fs = mounted_writable_fixture();
    assert!(matches!(
        fs.unlink_file("SUBDIR"),
        Err(FatError::IsDirectory)
    ));
    assert!(matches!(
        fs.unlink_file("MISSING.TXT"),
        Err(FatError::NotFound)
    ));
    // 拒否はdiskを変えない。
    assert_eq!(sector_of(&fs, 33)[0], b'H');

    // chainが自身へloopするfileは、entryを残したままCorruptChainで
    // 失敗する。
    let mut fat = writable_fat();
    write_fat_entry(&mut fat, 4, 4);
    let mut root = [0; 512];
    write_directory_entry(&mut root, 0, b"LOOP    TXT", 0x20, 4, 5);
    let mut fs = Fat32::mount(MemoryReader::with_sectors([
        (0, writable_boot_sector()),
        (32, fat),
        (33, root),
    ]))
    .unwrap();
    assert!(matches!(
        fs.unlink_file("LOOP.TXT"),
        Err(FatError::CorruptChain)
    ));
    assert_eq!(sector_of(&fs, 33)[0], b'L');
}

// Catches unlink treating an empty file's cluster 0 as a chain start.
#[test]
fn unlink_removes_an_empty_file_without_touching_the_fat() {
    let mut fs = mounted_writable_fixture();
    fs.create_file("NEW.TXT").unwrap();
    assert_eq!(fs.unlink_file("NEW.TXT").unwrap(), (2, 2));
    assert!(matches!(fs.open_file("NEW.TXT"), Err(FatError::NotFound)));
    // 空fileはclusterを持たないのでFATは無変更のまま。
    let fat = sector_of(&fs, 32);
    assert_eq!(read_u32(fat, 3 * 4) & 0x0fff_ffff, 0);
}

// Catches unlink stopping at the cluster boundary and leaving an LFN
// record reachable again through the short name.
#[test]
fn unlink_deletes_an_lfn_run_spanning_a_cluster_boundary() {
    let mut fat = writable_fat();
    write_fat_entry(&mut fat, 2, 3);
    write_fat_entry(&mut fat, 3, 0x0fff_ffff);

    // "Long File Name.txt"のLFN recordはdisk上[seq2|0x40, seq1]の順。
    let mut lfn_scratch = [0; 512];
    write_lfn_records(&mut lfn_scratch, 0, "Long File Name.txt", b"LONGFI~1TXT");

    // cluster 2はfiller 15個とseq2 record、cluster 3はseq1 recordと
    // short entryと終端。LFN runはclusterをまたぐ。
    let mut first = [0; 512];
    for index in 0..15u32 {
        let mut name = [b' '; 11];
        name[..6].copy_from_slice(b"FILE00");
        name[4] = b'0' + (index / 10) as u8;
        name[5] = b'0' + (index % 10) as u8;
        write_directory_entry(&mut first, index as usize, &name, 0x20, 10 + index, 0);
    }
    first[15 * 32..16 * 32].copy_from_slice(&lfn_scratch[..32]);

    let mut second = [0; 512];
    second[..32].copy_from_slice(&lfn_scratch[32..64]);
    write_directory_entry(&mut second, 1, b"LONGFI~1TXT", 0x20, 4, 13);

    let mut fs = Fat32::mount(MemoryReader::with_sectors([
        (0, writable_boot_sector()),
        (32, fat),
        (33, first),
        (34, second),
        (35, [0; 512]),
    ]))
    .unwrap();

    assert_eq!(fs.unlink_file("LONGFI~1.TXT").unwrap(), (3, 1));
    // seq2 recordはcluster 2側で消え、filler entryは残る。
    assert_eq!(sector_of(&fs, 33)[15 * 32], 0xe5);
    assert_eq!(sector_of(&fs, 33)[0], b'F');
    // seq1 recordとshort entryはcluster 3側で消える。
    let second = sector_of(&fs, 34);
    assert_eq!(second[0], 0xe5);
    assert_eq!(second[32], 0xe5);
    assert_eq!(second[64], 0x00);
    assert_eq!(read_u32(sector_of(&fs, 32), 4 * 4) & 0x0fff_ffff, 0);
}

// Catches the FAT sector cache serving stale entries or not caching at
// all: walking a multi-cluster file must read its FAT sector from disk only
// once, and a chain change written by set_fat_entry must be visible to the
// next walk without rereading the disk.
#[test]
fn fat_cache_reads_each_sector_once_and_follows_fat_writes() {
    let mut fs = mounted_writable_fixture();
    let mut desc = fs.create_file("big.bin").unwrap();
    let data = [0x5a_u8; 3 * 512];
    assert_eq!(fs.write_range(&mut desc, 0, &data), Ok(data.len()));
    let desc = fs.open_file("big.bin").unwrap();

    // 3 cluster目を読むにはchainを2回たどるが、FAT sector（lba 32）を
    // diskから読むのはcacheが空の最初の1回だけである。
    fs.reader.reads.clear();
    fs.fat_cache = None;
    let mut out = [0u8; 16];
    assert_eq!(fs.read_range(&desc, 2 * 512, &mut out), Ok(16));
    assert_eq!(fs.reader.reads.iter().filter(|&&lba| lba == 32).count(), 1);
    assert_eq!(out, [0x5a; 16]);
    fs.reader.reads.clear();
    assert_eq!(fs.read_range(&desc, 2 * 512 + 16, &mut out), Ok(16));
    assert!(!fs.reader.reads.contains(&32));

    // chainを2 clusterで打ち切ると、cacheも書いた内容へ追従する。
    let mut scratch = [0u8; 512];
    let second = fs
        .next_cluster(desc.first_cluster, &mut scratch)
        .unwrap()
        .unwrap();
    fs.set_fat_entry(second, 0x0fff_ffff, &mut scratch).unwrap();
    fs.reader.reads.clear();
    assert_eq!(fs.next_cluster(second, &mut scratch), Ok(None));
    assert!(!fs.reader.reads.contains(&32));
    assert_eq!(
        read_u32(sector_of(&fs, 32), second as usize * 4) & 0x0fff_ffff,
        0x0fff_ffff
    );
}

/// data clusterが65 535個（2..=65 536番）のvolume。最後の65 536番の
/// entryはFAT sector 512の先頭にあるが、FATは1 024 sectorある。
fn mounted_synthetic_volume(fat_entry: fn(u32) -> u32) -> Fat32<SyntheticDisk> {
    let mut fs = Fat32::mount(SyntheticDisk::new(
        synthetic_boot_sector(1024, 65_535),
        fat_entry,
    ))
    .unwrap();
    fs.reader.reads.clear();
    fs
}

// Catches the free-cluster scan reading the FAT past its last data cluster:
// on a full volume it must report NoSpace after FAT sector 512, not read the
// remaining 511 sectors (or, with a FAT of 2^25 sectors, overflow the
// cluster number and wrap around to a cluster in use).
#[test]
fn a_full_volume_stops_the_free_cluster_scan_at_the_last_data_cluster() {
    let mut fs = mounted_synthetic_volume(|_| 0x0fff_ffff);
    let mut scratch = [0; 512];
    assert_eq!(fs.alloc_cluster(&mut scratch), Err(FatError::NoSpace));
    let expected: Vec<u32> = (32..=32 + 512).collect();
    assert_eq!(fs.reader.reads, expected);
    assert!(fs.reader.written.is_empty());
}

// Catches the scan bound leaving out the FAT sector of the last data
// cluster: when that cluster is the only free one, it is still allocated,
// marked as end of chain and zero-filled.
#[test]
fn the_last_data_cluster_is_allocated_when_it_is_the_only_free_one() {
    let mut fs =
        mounted_synthetic_volume(|cluster| if cluster == 65_536 { 0 } else { 0x0fff_ffff });
    let mut scratch = [0; 512];
    assert_eq!(fs.alloc_cluster(&mut scratch), Ok(65_536));
    assert_eq!(read_u32(&fs.reader.written[&(32 + 512)], 0), 0x0fff_ffff);
    // cluster 65 536はLBA 1 056 + 65 534にある。
    assert_eq!(fs.reader.written[&(1056 + 65_534)], [0; 512]);
}

// Catches the cluster number of a FAT entry being computed wrongly past
// the first FAT sector: with clusters 2..=127 in use, the first free
// cluster is 128, the first entry of FAT sector 1.
#[test]
fn allocation_continues_past_a_full_first_fat_sector() {
    let mut fs = mounted_synthetic_volume(|cluster| if cluster < 128 { 0x0fff_ffff } else { 0 });
    let mut scratch = [0; 512];
    assert_eq!(fs.alloc_cluster(&mut scratch), Ok(128));
    assert_eq!(read_u32(&fs.reader.written[&33], 0), 0x0fff_ffff);
}

// Catches the FSInfo check running again on later FAT updates: only the
// first update of a mount reads the FSInfo sector, and a volume whose BPB
// names no FSInfo sector never reads one (lba 0 is the boot sector).
#[test]
fn only_the_first_fat_update_of_a_mount_reads_the_fsinfo_sector() {
    fn used_below_128(cluster: u32) -> u32 {
        if cluster < 128 { 0x0fff_ffff } else { 0 }
    }
    let mut scratch = [0; 512];
    let mut fs = mounted_synthetic_volume(used_below_128);
    assert_eq!(fs.alloc_cluster(&mut scratch), Ok(128));
    assert!(!fs.reader.reads.contains(&0));

    let mut boot = synthetic_boot_sector(1024, 65_535);
    write_u16(&mut boot, 48, 1);
    let mut fs = Fat32::mount(SyntheticDisk::new(boot, used_below_128)).unwrap();
    assert_eq!(fs.alloc_cluster(&mut scratch), Ok(128));
    // 最初のFAT更新が、0だけのsector 1を正しいFSInfoへ揃えた。
    assert_eq!(fs.reader.written[&1], fsinfo_sector(true));
    fs.reader.reads.clear();
    assert_eq!(fs.alloc_cluster(&mut scratch), Ok(129));
    assert!(!fs.reader.reads.contains(&1));
}

// Catches set_fat_entry keeping its cache of the FAT sector it writes when
// the write fails part way: the first FAT already holds the new entry, so
// a later lookup must read the disk again, not return the old entry.
#[test]
fn a_failed_fat_mirror_write_leaves_no_stale_cache() {
    // FATは2面（lba 32と33）あるが、第2面のsectorだけがfixtureに無い。
    let mut boot = writable_boot_sector();
    boot[16] = 2;
    let mut fat = [0; 512];
    write_fat_entry(&mut fat, 2, 0x0fff_ffff);
    write_fat_entry(&mut fat, 4, 0x0fff_ffff);
    let mut fs = Fat32::mount(MemoryReader::with_sectors([(0, boot), (32, fat)])).unwrap();
    let mut scratch = [0; 512];
    assert_eq!(fs.next_cluster(4, &mut scratch), Ok(None));
    assert_eq!(
        fs.set_fat_entry(4, 5, &mut scratch),
        Err(FatError::Read(ReadError::MissingSector(33)))
    );
    assert_eq!(fs.next_cluster(4, &mut scratch), Ok(Some(5)));
}

// Catches the free-slot search never giving up on a cyclic directory chain
// whose records are all in use.
#[test]
fn the_free_slot_search_rejects_a_cyclic_directory_chain() {
    let mut fs = mounted_cyclic_directory_fixture();
    let mut scratch = [0; 512];
    assert_eq!(
        fs.find_free_dir_slot(2, &mut scratch),
        Err(FatError::CorruptChain)
    );
}

// Catches a full-sector write taking the read-modify-write path: an
// aligned 512-byte write replaces the sector without reading it first.
#[test]
fn an_aligned_full_sector_write_does_not_read_the_sector() {
    let mut fs = mounted_writable_fixture();
    let mut file = fs.create_file("NEW.TXT").unwrap();
    fs.reader.reads.clear();
    fs.write_range(&mut file, 0, &[0x42; 512]).unwrap();
    // 新しいfileはcluster 3（lba 34）を得る。
    assert_eq!(file.first_cluster, 3);
    assert!(!fs.reader.reads.contains(&34));
    assert_eq!(sector_of(&fs, 34), &[0x42; 512]);
}

// Catches a write that starts inside a sector and crosses into the next
// one copying more than the rest of the first sector.
#[test]
fn an_unaligned_write_across_a_sector_boundary_lands_in_both_sectors() {
    let mut fs = mounted_writable_fixture();
    let mut file = fs.create_file("NEW.TXT").unwrap();
    fs.write_range(&mut file, 0, &[b'a'; 500]).unwrap();
    assert_eq!(fs.write_range(&mut file, 500, &[b'b'; 100]), Ok(100));
    let mut output = [0; 600];
    assert_eq!(fs.read_range(&file, 0, &mut output), Ok(600));
    assert!(output[..500].iter().all(|&byte| byte == b'a'));
    assert!(output[500..].iter().all(|&byte| byte == b'b'));
}

// Catches the capacity check sizing clusters wrongly: one byte written just
// past a full 512-byte cluster needs a second cluster.
#[test]
fn a_write_just_past_a_full_cluster_links_a_second_cluster() {
    let mut fs = mounted_writable_fixture();
    let mut file = fs.create_file("NEW.TXT").unwrap();
    fs.write_range(&mut file, 0, &[b'a'; 512]).unwrap();
    assert_eq!(fs.write_range(&mut file, 512, b"b"), Ok(1));
    let mut output = [0; 513];
    assert_eq!(fs.read_range(&file, 0, &mut output), Ok(513));
    assert_eq!(output[512], b'b');
}

// Catches a short write in a cluster of two sectors reading and rewriting
// the sector after the data: only the sector that changes is touched.
#[test]
fn a_short_write_reads_only_the_sector_it_changes() {
    let mut fs = mounted_two_sector_cluster_fixture([0; 512], [0; 512]);
    let mut file = fs.create_file("NEW.TXT").unwrap();
    fs.reader.reads.clear();
    fs.write_range(&mut file, 0, b"hello").unwrap();
    // 新しいfileはcluster 3（lba 35と36）を得る。
    assert_eq!(file.first_cluster, 3);
    assert!(fs.reader.reads.contains(&35));
    assert!(!fs.reader.reads.contains(&36));
    assert_eq!(&sector_of(&fs, 35)[..5], b"hello");
}

// Catches the record index of an entry in the second sector of its cluster
// being computed as if it were in the first: the descriptor names record
// 16, and a write updates that entry, not record 0.
#[test]
fn a_write_updates_an_entry_in_the_second_sector_of_its_cluster() {
    let mut second = [0; 512];
    write_directory_entry(&mut second, 0, b"LATE    TXT", 0x20, 0, 0);
    let mut fs = mounted_two_sector_cluster_fixture(short_entries(16), second);
    let mut file = fs.open_file("LATE.TXT").unwrap();
    assert_eq!(file.dir_location(), (2, 16));
    fs.write_range(&mut file, 0, b"late").unwrap();
    assert_eq!(fs.stat("LATE.TXT").unwrap().size, 4);
    assert_eq!(fs.stat("E00.TXT").unwrap().size, 0);
}

// Catches the free record for a short name being located by the wrong
// index in a cluster of two sectors: the end marker at the start of the
// second sector is record 16, so the sixteen existing entries stay intact.
#[test]
fn a_short_name_takes_the_first_free_record_of_a_later_sector() {
    let mut fs = mounted_two_sector_cluster_fixture(short_entries(16), [0; 512]);
    let file = fs.create_file("NEW.TXT").unwrap();
    assert_eq!(file.dir_location(), (2, 16));
    assert!(fs.stat("E00.TXT").is_ok());
    assert!(fs.stat("NEW.TXT").is_ok());
}
