use super::*;
use crate::storage::fat32::parse::{normalize_input_name, parse_dir_entry};

// Catches path components being normalized to 8.3 fields they can never
// match: a space, a byte outside printable ASCII or a backslash rejects the
// component, and a base with no extension or a 1- to 3-byte one becomes
// the space-padded uppercase fields.
#[test]
fn input_names_normalize_only_to_valid_8_3_fields() {
    assert_eq!(normalize_input_name("readme"), Some(*b"README     "));
    assert_eq!(normalize_input_name("a.tx"), Some(*b"A       TX "));
    assert_eq!(normalize_input_name("longfi~1.txt"), Some(*b"LONGFI~1TXT"));
    for name in ["a b", "a\\b", "\u{e9}", "a\u{7f}", "a.text", "toolongnm"] {
        assert_eq!(normalize_input_name(name), None, "{name:?}");
    }
}

// Catches the LFN checksum drifting from the FAT specification: readers
// pair LFN records with their alias only by this value, so it must match
// what other implementations compute for the same 8.3 name.
#[test]
fn lfn_checksums_match_the_fat_specification() {
    assert_eq!(lfn_checksum(b"LONGFI~1TXT"), 0xd4);
    assert_eq!(lfn_checksum(b"README  TXT"), 0x73);
    assert_eq!(lfn_checksum(b"A          "), 0x80);
}

// Catches the high half of the first cluster being dropped: FAT32 keeps
// bits 16 and up of the cluster number at byte 20 of the entry.
#[test]
fn a_directory_entry_joins_both_halves_of_its_first_cluster() {
    let mut sector = [0; 512];
    write_directory_entry(&mut sector, 0, b"BIG     BIN", 0x20, 0x1_0002, 0);
    let entry = parse_dir_entry(&sector[..32]).unwrap();
    assert_eq!(entry.first_cluster, 0x1_0002);
}
