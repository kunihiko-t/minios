//! RV32 ELFのロード範囲とリンカー由来のIMEM容量を照合する。

#[derive(Debug, PartialEq, Eq)]
struct Usage {
    used: u32,
    capacity: u32,
}

/// 残量がこの値を割るとphaseを失敗させる下限。linkで落ちる寸前まで共有codeが
/// 増えても気付けないため、余裕が尽きる前にgateで止める。
const MIN_IMEM_REMAINING: u32 = 4096;

pub(crate) fn report(path: &std::path::Path) -> Result<String, String> {
    let elf = std::fs::read(path)
        .map_err(|error| format!("RV32 IMEM: {}を読めません: {error}", path.display()))?;
    let usage = inspect(&elf).map_err(|error| format!("RV32 IMEM: {}: {error}", path.display()))?;
    let remaining = usage.capacity - usage.used;
    if remaining < MIN_IMEM_REMAINING {
        return Err(format!(
            "RV32 IMEM: 残量 {remaining} byte が下限 {MIN_IMEM_REMAINING} byte を下回っています（使用量 {} / 容量 {}）。\
             RV32では不要な経路をcfgで外すか、共有codeの削減が必要です",
            usage.used, usage.capacity
        ));
    }
    Ok(format!(
        "RV32 IMEM: 使用量 {} byte / 容量 {} byte、残量 {remaining} byte（ロード領域の隙間を含む、下限 {MIN_IMEM_REMAINING} byte）\n",
        usage.used, usage.capacity
    ))
}

fn inspect(elf: &[u8]) -> Result<Usage, String> {
    let invalid = || "ELF32 little-endian RISC-V実行fileの構造が不正です".to_owned();
    let range = |offset: u32, length: u32| {
        let end = offset.checked_add(length).ok_or_else(invalid)?;
        elf.get(offset as usize..end as usize).ok_or_else(invalid)
    };
    let u16_at = |at: usize| -> Result<u16, String> {
        Ok(u16::from_le_bytes(
            elf.get(at..at + 2)
                .ok_or_else(invalid)?
                .try_into()
                .map_err(|_| invalid())?,
        ))
    };
    let u32_at = |at: usize| -> Result<u32, String> {
        Ok(u32::from_le_bytes(
            elf.get(at..at + 4)
                .ok_or_else(invalid)?
                .try_into()
                .map_err(|_| invalid())?,
        ))
    };
    if elf.get(..7) != Some(b"\x7fELF\x01\x01\x01")
        || u16_at(16)? != 2
        || u16_at(18)? != 243
        || u32_at(20)? != 1
    {
        return Err(invalid());
    }
    let phoff = u32_at(28)?;
    let shoff = u32_at(32)?;
    let phcount = u16_at(44)? as u32;
    let shcount = u16_at(48)? as u32;
    if u16_at(42)? != 32 || u16_at(46)? != 40 || phcount == 0 || shcount == 0 {
        return Err(invalid());
    }
    range(phoff, phcount * 32)?;
    range(shoff, shcount * 40)?;
    let mut origin = None;
    let mut capacity = None;
    for index in 0..shcount {
        let at = (shoff + index * 40) as usize;
        if u32_at(at + 4)? != 2 {
            continue;
        }
        let offset = u32_at(at + 16)?;
        let length = u32_at(at + 20)?;
        let link = u32_at(at + 24)?;
        if u32_at(at + 36)? != 16 || !length.is_multiple_of(16) || link >= shcount {
            return Err(invalid());
        }
        range(offset, length)?;
        let strings = (shoff + link * 40) as usize;
        if u32_at(strings + 4)? != 3 {
            return Err(invalid());
        }
        let names = range(u32_at(strings + 16)?, u32_at(strings + 20)?)?;
        for symbol in (0..length).step_by(16) {
            let at = (offset + symbol) as usize;
            let name = names.get(u32_at(at)? as usize..).ok_or_else(invalid)?;
            let end = name
                .iter()
                .position(|byte| *byte == 0)
                .ok_or_else(invalid)?;
            let slot = match &name[..end] {
                b"__imem_origin" => &mut origin,
                b"__imem_capacity" => &mut capacity,
                _ => continue,
            };
            if u16_at(at + 14)? != 0xfff1 || slot.replace(u32_at(at + 4)?).is_some() {
                return Err(invalid());
            }
        }
    }
    let origin = origin.ok_or("リンカーの__imem_originシンボルがありません")?;
    let capacity = capacity
        .filter(|value| *value > 0)
        .ok_or("リンカーの__imem_capacityシンボルがないか容量が0です")?;
    let limit = origin
        .checked_add(capacity)
        .ok_or("IMEM領域のアドレスが桁あふれしています")?;
    let mut high = origin;
    let mut loaded = false;
    for index in 0..phcount {
        let at = (phoff + index * 32) as usize;
        if u32_at(at)? != 1 {
            continue;
        }
        let length = u32_at(at + 16)?;
        if length == 0 {
            continue;
        } // BSSはIMEMにロードされない。
        if length > u32_at(at + 20)? {
            return Err(invalid());
        }
        range(u32_at(at + 4)?, length)?;
        let start = u32_at(at + 12)?; // .dataも仮想DMEMではなく物理ロードアドレスで数える。
        let end = start
            .checked_add(length)
            .ok_or("IMEMロード範囲のアドレスが桁あふれしています")?;
        if start < origin || end > limit {
            return Err(format!(
                "IMEMロード範囲 {start:#x}..{end:#x} がリンカー容量 {capacity} byte（{origin:#x}..{limit:#x}）を超えています"
            ));
        }
        high = high.max(end);
        loaded = true;
    }
    if !loaded {
        return Err("IMEMにロードするPT_LOAD領域がありません".into());
    }
    Ok(Usage {
        used: high - origin,
        capacity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn put16(bytes: &mut [u8], at: usize, value: u16) {
        bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    fn put32(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    // textとdataの間に隙間を持ち、dataの仮想アドレスはIMEM外にする。
    fn fixture() -> Vec<u8> {
        let mut elf = vec![0; 512];
        elf[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        put16(&mut elf, 16, 2);
        put16(&mut elf, 18, 243);
        put32(&mut elf, 20, 1);
        put32(&mut elf, 28, 52);
        put16(&mut elf, 42, 32);
        put16(&mut elf, 44, 3);
        put32(&mut elf, 32, 160);
        put16(&mut elf, 46, 40);
        put16(&mut elf, 48, 3);
        for (index, paddr, filesz, vaddr) in [
            (0, 0, 8, 0),
            (1, 12, 4, 0x80000000),
            (2, 0x80000004, 0, 0x80000004),
        ] {
            let at = 52 + index * 32;
            put32(&mut elf, at, 1);
            put32(&mut elf, at + 4, 400);
            put32(&mut elf, at + 8, vaddr);
            put32(&mut elf, at + 12, paddr);
            put32(&mut elf, at + 16, filesz);
            put32(&mut elf, at + 20, filesz + 8);
        }
        put32(&mut elf, 200 + 4, 2);
        put32(&mut elf, 200 + 16, 300);
        put32(&mut elf, 200 + 20, 48);
        put32(&mut elf, 200 + 24, 2);
        put32(&mut elf, 200 + 36, 16);
        put32(&mut elf, 240 + 4, 3);
        put32(&mut elf, 240 + 16, 350);
        put32(&mut elf, 240 + 20, 36);
        let names = b"\0__imem_origin\0__imem_capacity\0";
        elf[350..350 + names.len()].copy_from_slice(names);
        put32(&mut elf, 316, 1);
        put32(&mut elf, 320, 0);
        put16(&mut elf, 330, 0xfff1);
        put32(&mut elf, 332, 15);
        put32(&mut elf, 336, 32);
        put16(&mut elf, 346, 0xfff1);
        elf
    }
    // `fixture`をそのまま調べたときの結果。
    const FIXTURE_USAGE: Result<Usage, String> = Ok(Usage {
        used: 16,
        capacity: 32,
    });
    // 構造の検査に落ちたときの結果。
    fn invalid() -> Result<Usage, String> {
        Err("ELF32 little-endian RISC-V実行fileの構造が不正です".to_owned())
    }
    #[test]
    fn report_fails_below_the_remaining_floor_and_passes_above_it() {
        let path = std::env::temp_dir().join(format!("minios-imem-test-{}", std::process::id()));
        let mut elf = fixture();
        put32(&mut elf, 336, MIN_IMEM_REMAINING - 1);
        std::fs::write(&path, &elf).unwrap();
        let error = report(&path).unwrap_err();
        assert!(error.contains("下限"), "{error}");
        let mut elf = fixture();
        put32(&mut elf, 336, MIN_IMEM_REMAINING + 16);
        std::fs::write(&path, &elf).unwrap();
        let message = report(&path).unwrap();
        std::fs::remove_file(&path).ok();
        assert!(message.contains("下限"), "{message}");
    }
    #[test]
    fn counts_data_load_gaps_and_ignores_bss() {
        assert_eq!(
            inspect(&fixture()),
            Ok(Usage {
                used: 16,
                capacity: 32
            })
        );
    }
    #[test]
    fn capacity_is_taken_from_linker_symbols() {
        let mut elf = fixture();
        put32(&mut elf, 336, 16);
        assert_eq!(
            inspect(&elf),
            Ok(Usage {
                used: 16,
                capacity: 16
            })
        );
    }
    #[test]
    fn rejects_overflow_missing_symbols_and_truncation() {
        let mut elf = fixture();
        put32(&mut elf, 336, 15);
        assert!(inspect(&elf).unwrap_err().contains("IMEM"));
        let mut elf = fixture();
        put16(&mut elf, 346, 0);
        assert!(inspect(&elf).is_err());
        for len in [0, 20, 51, 100, 320, 380, 403] {
            assert!(inspect(&fixture()[..len]).is_err(), "{len}");
        }
    }
    #[test]
    fn uses_nonzero_origin_and_rejects_address_overflow() {
        let mut elf = fixture();
        put32(&mut elf, 320, 0x1000);
        put32(&mut elf, 64, 0x1000);
        put32(&mut elf, 96, 0x100c);
        assert_eq!(
            inspect(&elf),
            Ok(Usage {
                used: 16,
                capacity: 32
            })
        );
        put32(&mut elf, 96, u32::MAX - 1);
        assert!(inspect(&elf).unwrap_err().contains("桁あふれ"));
        put32(&mut elf, 320, u32::MAX - 1);
        assert!(inspect(&elf).unwrap_err().contains("桁あふれ"));
    }
    #[test]
    fn rejects_empty_loads_and_invalid_symbol_tables() {
        let mut elf = fixture();
        put32(&mut elf, 68, 0);
        put32(&mut elf, 100, 0);
        assert!(inspect(&elf).unwrap_err().contains("PT_LOAD"));
        let mut elf = fixture();
        put32(&mut elf, 224, 3);
        assert!(inspect(&elf).is_err());
        let mut elf = fixture();
        put32(&mut elf, 316, 999);
        assert!(inspect(&elf).is_err());
    }
    // Catches the identity checks being combined so that a single wrong field
    // slips through: a wrong ELF class, file type or version alone is invalid.
    #[test]
    fn rejects_each_wrong_identity_field_alone() {
        let mut elf = fixture();
        elf[4] = 2; // ELFCLASS64
        assert_eq!(inspect(&elf), invalid());
        let mut elf = fixture();
        put16(&mut elf, 16, 3); // ET_DYN
        assert_eq!(inspect(&elf), invalid());
        let mut elf = fixture();
        put32(&mut elf, 20, 0);
        assert_eq!(inspect(&elf), invalid());
    }
    // Catches the header table checks being combined: a wrong entry size or an
    // empty table alone makes the file invalid, before any later check runs.
    #[test]
    fn rejects_each_wrong_table_header_field_alone() {
        for (at, value) in [(42, 56), (46, 64), (44, 0), (48, 0)] {
            let mut elf = fixture();
            put16(&mut elf, at, value);
            assert_eq!(inspect(&elf), invalid(), "offset {at}");
        }
    }
    // Catches a header table checked by a shorter length than it has: a table
    // cut by the end of the file is invalid even when the cut entry would be
    // skipped. The same tables moved to the end and kept whole are accepted.
    #[test]
    fn rejects_header_tables_that_run_past_the_end_of_the_file() {
        for kept in [32, 4] {
            let mut elf = fixture();
            let table = elf[52..52 + 3 * 32].to_vec();
            let phoff = elf.len() as u32;
            elf.extend_from_slice(&table);
            // 4つ目のheaderはPT_NULLで、`kept` byteだけ残す。
            elf.extend(vec![0; kept]);
            put32(&mut elf, 28, phoff);
            put16(&mut elf, 44, 4);
            let expected = if kept == 32 { FIXTURE_USAGE } else { invalid() };
            assert_eq!(inspect(&elf), expected, "program headers, {kept} bytes");
        }
        for kept in [40, 8] {
            let mut elf = fixture();
            let table = elf[160..280].to_vec();
            let shoff = elf.len() as u32;
            elf.extend_from_slice(&table);
            // 4つ目のheaderはSHT_NULLで、`kept` byteだけ残す。
            elf.extend(vec![0; kept]);
            put32(&mut elf, 32, shoff);
            put16(&mut elf, 48, 4);
            let expected = if kept == 40 { FIXTURE_USAGE } else { invalid() };
            assert_eq!(inspect(&elf), expected, "section headers, {kept} bytes");
        }
    }
    // Catches the section loop reading the wrong header: the symbol table is
    // found at the last index too.
    #[test]
    fn finds_the_symbol_table_at_the_last_section_index() {
        let mut elf = fixture();
        let symtab = elf[200..240].to_vec();
        let strtab = elf[240..280].to_vec();
        elf[200..240].copy_from_slice(&strtab);
        elf[240..280].copy_from_slice(&symtab);
        put32(&mut elf, 240 + 24, 1); // sh_linkを移したstrtabへ向ける。
        assert_eq!(inspect(&elf), FIXTURE_USAGE);
    }
    // Catches the symbol table checks being combined: a wrong entry size, or a
    // size that is not a whole number of entries, is invalid on its own.
    #[test]
    fn rejects_a_wrong_symbol_entry_size_or_a_partial_entry() {
        let mut elf = fixture();
        put32(&mut elf, 200 + 36, 24);
        assert_eq!(inspect(&elf), invalid());
        let mut elf = fixture();
        put32(&mut elf, 200 + 20, 40);
        assert_eq!(inspect(&elf), invalid());
    }
    // Catches the string table bounds coming from the wrong header: a name that
    // runs past the end of its string table is invalid, even when the bytes
    // after the table would complete it.
    #[test]
    fn rejects_a_symbol_name_that_runs_past_its_string_table() {
        let mut elf = fixture();
        put32(&mut elf, 240 + 20, 20);
        assert_eq!(inspect(&elf), invalid());
    }
    // Catches a zero capacity being used as a real limit: it is reported as a
    // missing or empty capacity symbol.
    #[test]
    fn rejects_a_zero_capacity_symbol() {
        let mut elf = fixture();
        put32(&mut elf, 336, 0);
        assert_eq!(
            inspect(&elf),
            Err("リンカーの__imem_capacityシンボルがないか容量が0です".to_owned())
        );
    }
    // Catches the program header loop reading the wrong header: a PT_LOAD
    // counts wherever it sits in the table.
    #[test]
    fn counts_each_load_wherever_it_sits_in_the_table() {
        let mut elf = fixture();
        let text = elf[52..84].to_vec();
        let data = elf[84..116].to_vec();
        elf[52..84].copy_from_slice(&data);
        elf[84..116].copy_from_slice(&text);
        assert_eq!(inspect(&elf), FIXTURE_USAGE);
    }
    // Catches the size check rejecting a segment whose file and memory sizes
    // match: only a file size larger than the memory size is invalid.
    #[test]
    fn accepts_equal_file_and_memory_sizes_and_rejects_a_larger_file_size() {
        let mut elf = fixture();
        put32(&mut elf, 52 + 20, 8); // textのp_memszをp_fileszと同じにする。
        assert_eq!(inspect(&elf), FIXTURE_USAGE);
        put32(&mut elf, 52 + 20, 7);
        assert_eq!(inspect(&elf), invalid());
    }
    #[test]
    fn rejects_wrong_arch_and_load_address() {
        let mut elf = fixture();
        put16(&mut elf, 18, 62);
        assert!(inspect(&elf).is_err());
        let mut elf = fixture();
        put32(&mut elf, 96, 0x80000000);
        assert!(inspect(&elf).is_err());
    }
}
