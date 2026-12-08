//! kernel sourceの行数上限をrepositoryの実ファイルで検査するtest。
//!
//! 段階2（`docs/reference/roadmap.md`）は、kernel内の大きなfileを責務ごとに分け、
//! 各fileを1,500行以内に収めることを受け入れ条件にした。
//! 分割後の機能追加でfileが再び育っても気づけるよう、この上限を`cargo xtask check`の
//! xtask unit test phaseで固定する。

use std::{
    fs,
    path::{Path, PathBuf},
};

/// kernel sourceの1 fileあたりの上限行数。roadmap段階2の受け入れ条件と同じ値にする。
const KERNEL_SOURCE_LINE_LIMIT: usize = 1_500;

/// 行数を数える拡張子。Rust sourceと、`global_asm!`で取り込むassemblyを対象にする。
const SOURCE_EXTENSIONS: [&str; 2] = ["rs", "S"];

/// `root`以下の対象fileを、`root`からの相対pathと行数の組で返す。
/// 走査順はfilesystemに依存するため、結果はpathで並べ替えて固定する。
fn source_line_counts(root: &Path) -> Result<Vec<(PathBuf, usize)>, String> {
    let mut counts = Vec::new();
    collect(root, root, &mut counts)?;
    counts.sort();
    Ok(counts)
}

fn collect(
    root: &Path,
    directory: &Path,
    counts: &mut Vec<(PathBuf, usize)>,
) -> Result<(), String> {
    let context = |path: &Path, error: std::io::Error| format!("{}: {error}", path.display());
    let entries = fs::read_dir(directory).map_err(|error| context(directory, error))?;
    for entry in entries {
        let entry = entry.map_err(|error| context(directory, error))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| context(&path, error))?;
        if file_type.is_dir() {
            collect(root, &path, counts)?;
        } else if file_type.is_file()
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| SOURCE_EXTENSIONS.contains(&extension))
        {
            let lines = fs::read_to_string(&path)
                .map_err(|error| context(&path, error))?
                .lines()
                .count();
            let relative = path
                .strip_prefix(root)
                .expect("walked path must remain below the scan root")
                .to_path_buf();
            counts.push((relative, lines));
        }
    }
    Ok(())
}

/// 上限を超えたfileを、失敗messageへそのまま載せられる形で返す。
fn oversized(counts: &[(PathBuf, usize)], limit: usize) -> Vec<String> {
    counts
        .iter()
        .filter(|(_, lines)| *lines > limit)
        .map(|(path, lines)| format!("{} ({lines} lines)", path.display()))
        .collect()
}

#[test]
fn every_kernel_source_file_stays_within_the_line_limit() {
    let kernel_source = crate::workspace_root().join("kernel/src");
    let counts = source_line_counts(&kernel_source).expect("must read the kernel sources");
    // 走査先を取り違えると空の結果で素通りするため、必ず存在するfileへ届いたことを確かめる。
    assert!(
        counts.iter().any(|(path, _)| path == Path::new("main.rs")),
        "the scan must reach kernel/src/main.rs: {counts:?}"
    );
    let oversized = oversized(&counts, KERNEL_SOURCE_LINE_LIMIT);
    assert!(
        oversized.is_empty(),
        "kernel/src files over {KERNEL_SOURCE_LINE_LIMIT} lines; split them by responsibility \
         (roadmap stage 2): {}",
        oversized.join(", ")
    );
}

#[test]
fn line_count_scan_walks_nested_sources_and_skips_other_files() {
    let root = std::env::temp_dir().join(format!("minios-source-limits-{}", std::process::id()));
    let write = |relative: &str, contents: &[u8]| {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("fixture path must have a parent"))
            .expect("must create fixture directory");
        fs::write(path, contents).expect("must write fixture file");
    };
    write("main.rs", b"fn main() {}\n");
    write("process/mod.rs", b"mod tests;\n\npub struct Process;\n");
    // 末尾に改行の無い最終行も1行として数える。
    write("process/tests/pipe.rs", b"use super::*;\nfn pipe() {}");
    write("arch/entry.S", b".section .text.entry\n");
    write("notes.md", b"# not source\n\nsecond\nthird\n");
    // UTF-8でないfileも対象外として読まずに飛ばす。
    write("blob.bin", &[0xff, 0xfe, b'\n']);

    let counts = source_line_counts(&root);
    fs::remove_dir_all(&root).expect("must remove fixture directory");

    assert_eq!(
        counts.expect("must read fixture sources"),
        vec![
            (PathBuf::from("arch/entry.S"), 1),
            (PathBuf::from("main.rs"), 1),
            (PathBuf::from("process/mod.rs"), 3),
            (PathBuf::from("process/tests/pipe.rs"), 2),
        ]
    );
}

#[test]
fn line_limit_accepts_the_limit_and_reports_the_next_line() {
    let counts = vec![
        (PathBuf::from("at_limit.rs"), KERNEL_SOURCE_LINE_LIMIT),
        (PathBuf::from("over/limit.rs"), KERNEL_SOURCE_LINE_LIMIT + 1),
    ];

    assert_eq!(
        oversized(&counts, KERNEL_SOURCE_LINE_LIMIT),
        vec![format!(
            "over/limit.rs ({} lines)",
            KERNEL_SOURCE_LINE_LIMIT + 1
        )]
    );
}
