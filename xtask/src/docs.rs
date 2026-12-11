use std::{
    fmt, fs, io,
    path::{Component, Path, PathBuf},
};

const REQUIRED_SECTIONS: [&str; 7] = [
    "学習目標",
    "背景",
    "実装",
    "実行と確認",
    "よくある失敗",
    "演習",
    "次の章",
];

const REQUIRED_CHAPTERS: [&str; 25] = [
    "01-introduction.md",
    "02-setup.md",
    "03-no-std-and-linking.md",
    "04-boot-with-opensbi.md",
    "05-uart.md",
    "06-panic-and-diagnostics.md",
    "07-traps-and-interrupts.md",
    "08-timer-interrupts.md",
    "09-physical-memory.md",
    "10-shell.md",
    "11-test-harness.md",
    "12-next-steps.md",
    "13-sv39.md",
    "14-elf-loading.md",
    "15-user-mode.md",
    "16-boot-payload.md",
    "17-rust-guest.md",
    "18-heap-and-fdt.md",
    "19-scheduler.md",
    "20-virtio-blk.md",
    "21-fat32.md",
    "22-file-descriptors-and-pipes.md",
    "23-process-syscalls.md",
    "24-smp.md",
    "25-interrupts-and-network.md",
];

const REQUIRED_PUBLICATION_FILES: [&str; 6] = [
    "LICENSE",
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "SECURITY.md",
    "CONTRIBUTING.md",
    "README.md",
];

const REQUIRED_ACTIONS: [&str; 3] = [
    "actions/checkout",
    "dtolnay/rust-toolchain",
    "Swatinem/rust-cache",
];

#[derive(Clone, Copy)]
struct Fence {
    marker: u8,
    length: usize,
}

#[derive(Clone, Copy)]
struct YamlDirective<'a> {
    indent: usize,
    key: &'a str,
    value: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DocsError {
    Read {
        path: PathBuf,
        message: String,
    },
    MissingLink {
        source: PathBuf,
        destination: PathBuf,
        line: usize,
    },
    EscapesRoot {
        source: PathBuf,
        destination: PathBuf,
        line: usize,
    },
    MissingSection {
        chapter: PathBuf,
        section: &'static str,
    },
    MissingChapter {
        chapter: PathBuf,
    },
    MissingPublicationFile {
        path: PathBuf,
    },
    ForbiddenPublicationPath {
        path: PathBuf,
    },
    MissingPublicationText {
        path: PathBuf,
        required: &'static str,
    },
    InvalidPublicationPolicy {
        path: PathBuf,
        required: &'static str,
    },
    InvalidHarnessExample {
        path: PathBuf,
        expected_phase_count: usize,
    },
    StaleHarnessPhaseList {
        path: PathBuf,
    },
    HandWrittenPhaseCount {
        path: PathBuf,
        line: usize,
    },
}

impl DocsError {
    pub fn path(&self) -> &Path {
        match self {
            Self::Read { path, .. } => path,
            Self::MissingLink { destination, .. } | Self::EscapesRoot { destination, .. } => {
                destination
            }
            Self::MissingSection { chapter, .. } => chapter,
            Self::MissingChapter { chapter } => chapter,
            Self::MissingPublicationFile { path }
            | Self::ForbiddenPublicationPath { path }
            | Self::MissingPublicationText { path, .. }
            | Self::InvalidPublicationPolicy { path, .. }
            | Self::InvalidHarnessExample { path, .. }
            | Self::StaleHarnessPhaseList { path }
            | Self::HandWrittenPhaseCount { path, .. } => path,
        }
    }

    pub fn missing_section(&self) -> &str {
        match self {
            Self::MissingSection { section, .. } => section,
            _ => "",
        }
    }
}

impl fmt::Display for DocsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, message } => {
                write!(formatter, "could not read {}: {message}", path.display())
            }
            Self::MissingLink {
                source,
                destination,
                line,
            } => write!(
                formatter,
                "{}:{line}: missing local link destination {}",
                source.display(),
                destination.display()
            ),
            Self::EscapesRoot {
                source,
                destination,
                line,
            } => write!(
                formatter,
                "{}:{line}: local link destination escapes repository root: {}",
                source.display(),
                destination.display()
            ),
            Self::MissingSection { chapter, section } => write!(
                formatter,
                "{}: missing required guide section {section}",
                chapter.display()
            ),
            Self::MissingChapter { chapter } => {
                write!(
                    formatter,
                    "{}: missing required guide chapter",
                    chapter.display()
                )
            }
            Self::MissingPublicationFile { path } => {
                write!(
                    formatter,
                    "{}: missing required publication file",
                    path.display()
                )
            }
            Self::ForbiddenPublicationPath { path } => {
                write!(formatter, "{}: forbidden publication path", path.display())
            }
            Self::MissingPublicationText { path, required } => write!(
                formatter,
                "{}: missing required publication text {required}",
                path.display()
            ),
            Self::InvalidPublicationPolicy { path, required } => write!(
                formatter,
                "{}: missing required publication policy {required}",
                path.display()
            ),
            Self::InvalidHarnessExample {
                path,
                expected_phase_count,
            } => write!(
                formatter,
                "{}: cargo xtask check example must show {expected_phase_count} phases",
                path.display()
            ),
            Self::StaleHarnessPhaseList { path } => write!(
                formatter,
                "{}: numbered phase list must match the cargo xtask check plan",
                path.display()
            ),
            Self::HandWrittenPhaseCount { path, line } => write!(
                formatter,
                "{}:{line}: do not hand-write the phase count; link to docs/guide/11-test-harness.md instead",
                path.display()
            ),
        }
    }
}

impl std::error::Error for DocsError {}

pub fn check_local_links(root: &Path) -> Result<(), DocsError> {
    let canonical_root = fs::canonicalize(root).map_err(|error| DocsError::Read {
        path: root.to_owned(),
        message: error.to_string(),
    })?;
    for source in markdown_files(&canonical_root)? {
        let contents = read_text(&canonical_root, &source)?;
        let mut fence = None;
        for (line_index, line) in contents.lines().enumerate() {
            if update_fence(line, &mut fence) {
                continue;
            }
            if fence.is_some() {
                continue;
            }
            for destination in inline_destinations(line) {
                if ["http:", "https:", "mailto:"]
                    .iter()
                    .any(|scheme| destination.starts_with(scheme))
                {
                    continue;
                }
                let path_without_anchor = destination.split('#').next().unwrap_or_default();
                if path_without_anchor.is_empty() || Path::new(path_without_anchor).is_absolute() {
                    continue;
                }
                let source_parent = source.parent().unwrap_or_else(|| Path::new(""));
                let destination = PathBuf::from(path_without_anchor);
                let Some(relative) = normalize_relative(&source_parent.join(&destination)) else {
                    return Err(DocsError::EscapesRoot {
                        source,
                        destination,
                        line: line_index + 1,
                    });
                };
                let resolved = canonical_root.join(relative);
                if !resolved.exists() {
                    return Err(DocsError::MissingLink {
                        source,
                        destination,
                        line: line_index + 1,
                    });
                }
                let canonical_destination =
                    fs::canonicalize(&resolved).map_err(|error| DocsError::Read {
                        path: resolved.clone(),
                        message: error.to_string(),
                    })?;
                if !canonical_destination.starts_with(&canonical_root) {
                    return Err(DocsError::EscapesRoot {
                        source,
                        destination,
                        line: line_index + 1,
                    });
                }
            }
        }
    }
    Ok(())
}

fn normalize_relative(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(component) => normalized.push(component),
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(normalized)
}

pub fn check_guide_structure(root: &Path) -> Result<(), DocsError> {
    let guide_root = root.join("docs/guide");
    fs::read_dir(&guide_root).map_err(|error| DocsError::Read {
        path: guide_root,
        message: error.to_string(),
    })?;
    for chapter in REQUIRED_CHAPTERS {
        let relative = Path::new("docs/guide").join(chapter);
        if !root.join(&relative).is_file() {
            return Err(DocsError::MissingChapter { chapter: relative });
        }
        let contents = read_text(root, &relative)?;
        for section in REQUIRED_SECTIONS {
            if !has_heading(&contents, section) {
                return Err(DocsError::MissingSection {
                    chapter: relative,
                    section,
                });
            }
        }
    }
    Ok(())
}

/// 教材の実行例と段階一覧が、`cargo xtask check`の実際の検査計画と一致するか調べる。
/// `commands`は各段階の見出しに表示するcommand文字列を計画順に並べたもの。
pub fn check_harness_example(root: &Path, commands: &[String]) -> Result<(), DocsError> {
    let path = Path::new("docs/guide/11-test-harness.md");
    let contents = read_text(root, path)?;
    let count = commands.len();
    let first = commands.first().map_or("", String::as_str);
    let last = commands.last().map_or("", String::as_str);
    let expected = [
        "$ cargo xtask check".to_owned(),
        format!("[1/{count}] {first}"),
        format!("phase 1/{count} passed (elapsed: ...s)"),
        "...".to_owned(),
        format!("[{count}/{count}] {last}"),
        format!("phase {count}/{count} passed (elapsed: ...s)"),
        format!("summary: PASSED all {count} phases (elapsed: ...s)"),
    ];
    if !fenced_blocks(&contents, "console").any(|block| block == expected) {
        return Err(DocsError::InvalidHarnessExample {
            path: path.to_owned(),
            expected_phase_count: count,
        });
    }

    let list: Vec<String> = commands
        .iter()
        .enumerate()
        .map(|(index, command)| format!("{}. {command}", index + 1))
        .collect();
    if !fenced_blocks(&contents, "text").any(|block| block == list) {
        return Err(DocsError::StaleHarnessPhaseList {
            path: path.to_owned(),
        });
    }
    Ok(())
}

/// 公開文書の本文に「49段階」のような段階数を手書きしていないか調べる。
/// 段階数は第11章の検査済み実行例だけに置き、他の文書はそこへlinkする。
/// 対象はルート直下のMarkdownと`docs/`に限る。git管理外のメモや、
/// `.claude/worktrees`の下にある別ブランチのcheckoutを検査しないため。
pub fn check_hand_written_phase_counts(root: &Path) -> Result<(), DocsError> {
    let published = markdown_files(root)?
        .into_iter()
        .filter(|source| source.components().count() == 1 || source.starts_with("docs"));
    for source in published {
        let contents = read_text(root, &source)?;
        let mut fence = None;
        for (line_index, line) in contents.lines().enumerate() {
            if update_fence(line, &mut fence) || fence.is_some() {
                continue;
            }
            if has_digit_before(line, "段階") {
                return Err(DocsError::HandWrittenPhaseCount {
                    path: source,
                    line: line_index + 1,
                });
            }
        }
    }
    Ok(())
}

fn has_digit_before(line: &str, word: &str) -> bool {
    line.match_indices(word).any(|(index, _)| {
        line[..index]
            .chars()
            .next_back()
            .is_some_and(|previous| previous.is_ascii_digit())
    })
}

fn fenced_blocks<'a>(contents: &'a str, info: &str) -> impl Iterator<Item = Vec<String>> + 'a {
    // 本文の数字ではなく、読者が実行結果や一覧として読むfenced blockだけを比較する。
    let mut blocks = Vec::new();
    let mut fence = None;
    let mut console_block = None;

    for line in contents.lines() {
        let opens_console = fence.is_none() && is_fence_with_info(line, info);
        if update_fence(line, &mut fence) {
            if opens_console {
                console_block = Some(Vec::new());
            } else if fence.is_none()
                && let Some(block) = console_block.take()
            {
                blocks.push(block);
            }
            continue;
        }
        if let Some(block) = &mut console_block {
            block.push(line.to_owned());
        }
    }

    blocks.into_iter()
}

fn is_fence_with_info(line: &str, info: &str) -> bool {
    let Some(content) = commonmark_content(line) else {
        return false;
    };
    let Some(marker) = content.as_bytes().first().copied() else {
        return false;
    };
    if marker != b'`' && marker != b'~' {
        return false;
    }
    let marker_length = content
        .as_bytes()
        .iter()
        .take_while(|candidate| **candidate == marker)
        .count();
    marker_length >= 3 && content[marker_length..].trim() == info
}

pub fn check_publication_files(root: &Path) -> Result<(), DocsError> {
    let forbidden = PathBuf::from("docs/superpowers");
    if fs::symlink_metadata(root.join(&forbidden)).is_ok() {
        return Err(DocsError::ForbiddenPublicationPath { path: forbidden });
    }
    for relative in REQUIRED_PUBLICATION_FILES {
        let path = PathBuf::from(relative);
        if !root.join(&path).is_file() {
            return Err(DocsError::MissingPublicationFile { path });
        }
    }
    let readme = read_text(root, Path::new("README.md"))?;
    for required in [
        "MIT OR Apache-2.0",
        "本番用のセキュリティー境界ではありません",
    ] {
        if !readme.contains(required) {
            return Err(DocsError::MissingPublicationText {
                path: PathBuf::from("README.md"),
                required,
            });
        }
    }
    let license = read_text(root, Path::new("LICENSE"))?;
    for required in [
        "SPDX-License-Identifier: MIT OR Apache-2.0",
        "Apache License, Version 2.0",
        "MIT License",
        "LICENSE-APACHE",
        "LICENSE-MIT",
    ] {
        if !license.contains(required) {
            return Err(DocsError::MissingPublicationText {
                path: PathBuf::from("LICENSE"),
                required,
            });
        }
    }

    let ci_path = Path::new(".github/workflows/ci.yml");
    let ci = read_text(root, ci_path)?;
    validate_ci_policy(&ci).map_err(|required| DocsError::InvalidPublicationPolicy {
        path: ci_path.to_owned(),
        required,
    })?;

    let dependabot_path = Path::new(".github/dependabot.yml");
    let dependabot = read_text(root, dependabot_path)?;
    validate_dependabot_policy(&dependabot).map_err(|required| {
        DocsError::InvalidPublicationPolicy {
            path: dependabot_path.to_owned(),
            required,
        }
    })?;
    Ok(())
}

fn validate_ci_policy(contents: &str) -> Result<(), &'static str> {
    let directives = yaml_directives(contents);
    if !has_required_ci_triggers(&directives) {
        return Err("pull requests and pushes to main only");
    }
    let Some(jobs_index) = directives.iter().position(|directive| {
        directive.indent == 0 && directive.key == "jobs" && directive.value.is_empty()
    }) else {
        return Err("active jobs mapping");
    };
    let jobs_indent = directives[jobs_index].indent;
    let mut job_indent = None;
    let mut steps_indent = None;
    let mut has_pinned_runner = false;
    let mut required_actions = [false; REQUIRED_ACTIONS.len()];
    let total_uses = directives
        .iter()
        .filter(|directive| directive.key == "uses")
        .count();
    let mut valid_uses = 0;

    for directive in directives.iter().skip(jobs_index + 1) {
        if directive.indent <= jobs_indent {
            break;
        }
        if directive.indent == jobs_indent + 2 && directive.value.is_empty() {
            job_indent = Some(directive.indent);
            steps_indent = None;
            continue;
        }
        let Some(current_job_indent) = job_indent else {
            continue;
        };
        if directive.indent <= current_job_indent {
            job_indent = None;
            steps_indent = None;
            continue;
        }
        if steps_indent.is_some_and(|indent| directive.indent <= indent) {
            steps_indent = None;
        }
        if directive.key == "runs-on" && directive.indent == current_job_indent + 2 {
            if directive.value == "ubuntu-24.04" {
                has_pinned_runner = true;
            }
            continue;
        }
        if directive.key == "steps" && directive.indent == current_job_indent + 2 {
            steps_indent = Some(directive.indent);
            continue;
        }
        if directive.key != "uses" {
            continue;
        }
        let Some(current_steps_indent) = steps_indent else {
            return Err("active steps.<step>.uses directive");
        };
        if directive.indent <= current_steps_indent {
            return Err("active steps.<step>.uses directive");
        }
        let Some((action, reference)) = directive.value.rsplit_once('@') else {
            return Err("active uses directives pinned to full 40-hex commit SHAs");
        };
        if action.is_empty()
            || reference.len() != 40
            || !reference.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("active uses directives pinned to full 40-hex commit SHAs");
        }
        valid_uses += 1;
        for (index, required) in REQUIRED_ACTIONS.iter().enumerate() {
            if action == *required {
                required_actions[index] = true;
            }
        }
    }

    if !has_pinned_runner {
        return Err("active jobs.<job>.runs-on: ubuntu-24.04");
    }
    if valid_uses != total_uses {
        return Err("active steps.<step>.uses directive");
    }
    if required_actions.iter().any(|present| !present) {
        return Err("active pinned checkout, Rust toolchain, and Cargo cache actions");
    }
    Ok(())
}

fn has_required_ci_triggers(directives: &[YamlDirective<'_>]) -> bool {
    // PRブランチへのpushとpull_requestで同じコミットを二重実行しない構成に固定する。
    let Some(on_index) = directives.iter().position(|directive| {
        directive.indent == 0 && directive.key == "on" && directive.value.is_empty()
    }) else {
        return false;
    };
    let on_indent = directives[on_index].indent;
    let trigger_block = directives
        .iter()
        .skip(on_index + 1)
        .take_while(|directive| directive.indent > on_indent)
        .copied()
        .collect::<Vec<_>>();

    let has_pull_request = trigger_block.iter().any(|directive| {
        directive.indent == on_indent + 2
            && directive.key == "pull_request"
            && directive.value.is_empty()
    });
    let Some(push_index) = trigger_block.iter().position(|directive| {
        directive.indent == on_indent + 2 && directive.key == "push" && directive.value.is_empty()
    }) else {
        return false;
    };
    let push_indent = trigger_block[push_index].indent;
    let pushes_main_only = trigger_block
        .iter()
        .skip(push_index + 1)
        .take_while(|directive| directive.indent > push_indent)
        .any(|directive| {
            directive.indent == push_indent + 2
                && directive.key == "branches"
                && inline_yaml_list(directive.value) == ["main"]
        });

    has_pull_request && pushes_main_only
}

fn inline_yaml_list(value: &str) -> Vec<&str> {
    let Some(items) = value
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
    else {
        return Vec::new();
    };
    items
        .split(',')
        .map(|item| item.trim().trim_matches(['\'', '"']))
        .filter(|item| !item.is_empty())
        .collect()
}

fn validate_dependabot_policy(contents: &str) -> Result<(), &'static str> {
    let directives = yaml_directives(contents);
    if !directives.iter().any(|directive| {
        directive.indent == 0 && directive.key == "version" && directive.value == "2"
    }) {
        return Err("active version: 2");
    }
    let Some(updates_index) = directives.iter().position(|directive| {
        directive.indent == 0 && directive.key == "updates" && directive.value.is_empty()
    }) else {
        return Err("active updates mapping");
    };
    let updates_indent = directives[updates_index].indent;
    let mut cargo = false;
    let mut github_actions = false;
    let mut index = updates_index + 1;
    while index < directives.len() {
        let entry = directives[index];
        if entry.indent <= updates_indent {
            break;
        }
        if entry.indent != updates_indent + 2 || entry.key != "package-ecosystem" {
            index += 1;
            continue;
        }
        let entry_indent = entry.indent;
        let ecosystem = entry.value;
        let mut root_directory = false;
        let mut weekly = false;
        let mut schedule_indent = None;
        index += 1;
        while index < directives.len() {
            let directive = directives[index];
            if directive.indent <= entry_indent {
                break;
            }
            if directive.key == "directory"
                && directive.indent == entry_indent + 2
                && directive.value == "/"
            {
                root_directory = true;
            }
            if directive.key == "schedule" && directive.indent == entry_indent + 2 {
                schedule_indent = Some(directive.indent);
            }
            if directive.key == "interval"
                && schedule_indent.is_some_and(|indent| directive.indent == indent + 2)
                && directive.value == "weekly"
            {
                weekly = true;
            }
            index += 1;
        }
        if !root_directory || !weekly {
            return Err("root-directory weekly Dependabot update entry");
        }
        match ecosystem {
            "cargo" => cargo = true,
            "github-actions" => github_actions = true,
            _ => {}
        }
    }
    if !cargo || !github_actions {
        return Err("cargo and github-actions root-directory weekly update entries");
    }
    Ok(())
}

fn yaml_directives(contents: &str) -> Vec<YamlDirective<'_>> {
    contents
        .lines()
        .filter_map(|line| {
            let uncommented = line.split('#').next().unwrap_or_default().trim_end();
            if uncommented.trim().is_empty() {
                return None;
            }
            let indent = uncommented.len() - uncommented.trim_start().len();
            let content = uncommented
                .trim_start()
                .strip_prefix("- ")
                .unwrap_or(uncommented.trim_start());
            let (key, value) = content.split_once(':')?;
            Some(YamlDirective {
                indent,
                key: key.trim(),
                value: value.trim(),
            })
        })
        .collect()
}

fn has_heading(contents: &str, heading: &str) -> bool {
    let expected = format!("## {heading}");
    let mut fence = None;
    contents.lines().any(|line| {
        if update_fence(line, &mut fence) || fence.is_some() {
            return false;
        }
        commonmark_content(line).is_some_and(|content| content.trim_end() == expected)
    })
}

fn markdown_files(root: &Path) -> Result<Vec<PathBuf>, DocsError> {
    let mut files = Vec::new();
    collect_markdown_files(root, root, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_markdown_files(
    scan_root: &Path,
    directory: &Path,
    files: &mut Vec<PathBuf>,
) -> Result<(), DocsError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(DocsError::Read {
                path: directory.to_owned(),
                message: error.to_string(),
            });
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| DocsError::Read {
            path: directory.to_owned(),
            message: error.to_string(),
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| DocsError::Read {
            path: path.clone(),
            message: error.to_string(),
        })?;
        if file_type.is_dir() {
            if matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some(".git" | "target")
            ) {
                continue;
            }
            collect_markdown_files(scan_root, &path, files)?;
        } else if file_type.is_file()
            && path.extension().and_then(|extension| extension.to_str()) == Some("md")
        {
            files.push(
                path.strip_prefix(scan_root)
                    .expect("walked path must remain below scan root")
                    .to_owned(),
            );
        }
    }
    Ok(())
}

fn read_text(root: &Path, relative: &Path) -> Result<String, DocsError> {
    fs::read_to_string(root.join(relative)).map_err(|error| DocsError::Read {
        path: relative.to_owned(),
        message: error.to_string(),
    })
}

fn update_fence(line: &str, fence: &mut Option<Fence>) -> bool {
    let Some(content) = commonmark_content(line) else {
        return false;
    };
    let Some(marker) = content.as_bytes().first().copied() else {
        return false;
    };
    if marker != b'`' && marker != b'~' {
        return false;
    }
    let length = content
        .as_bytes()
        .iter()
        .take_while(|candidate| **candidate == marker)
        .count();
    if length < 3 {
        return false;
    }
    match *fence {
        None => {
            *fence = Some(Fence { marker, length });
            true
        }
        Some(open) => {
            if marker == open.marker && length >= open.length && content[length..].trim().is_empty()
            {
                *fence = None;
            }
            true
        }
    }
}

fn commonmark_content(line: &str) -> Option<&str> {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    (indentation <= 3).then(|| &line[indentation..])
}

fn inline_destinations(line: &str) -> Vec<String> {
    let characters: Vec<char> = line.chars().collect();
    let mut destinations = Vec::new();
    let mut cursor = 0;
    while cursor + 1 < characters.len() {
        if characters[cursor] == '`' && !is_escaped(&characters, cursor) {
            let length = backtick_run_length(&characters, cursor);
            if let Some(end) = inline_code_end(&characters, cursor + length, length) {
                cursor = end;
                continue;
            }
            cursor += length;
            continue;
        }
        if characters[cursor] != ']'
            || characters[cursor + 1] != '('
            || is_escaped(&characters, cursor)
        {
            cursor += 1;
            continue;
        }
        cursor += 2;
        if let Some((destination, next)) = parse_inline_destination(&characters, cursor) {
            destinations.push(destination);
            cursor = next;
        }
    }
    destinations
}

fn is_escaped(characters: &[char], cursor: usize) -> bool {
    let preceding_backslashes = characters[..cursor]
        .iter()
        .rev()
        .take_while(|character| **character == '\\')
        .count();
    preceding_backslashes % 2 == 1
}

fn backtick_run_length(characters: &[char], cursor: usize) -> usize {
    characters[cursor..]
        .iter()
        .take_while(|character| **character == '`')
        .count()
}

fn inline_code_end(characters: &[char], mut cursor: usize, opening_length: usize) -> Option<usize> {
    while cursor < characters.len() {
        if characters[cursor] != '`' {
            cursor += 1;
            continue;
        }
        let closing_length = backtick_run_length(characters, cursor);
        if closing_length == opening_length {
            return Some(cursor + closing_length);
        }
        cursor += closing_length;
    }
    None
}

fn parse_inline_destination(characters: &[char], mut cursor: usize) -> Option<(String, usize)> {
    while characters
        .get(cursor)
        .is_some_and(|character| character.is_whitespace())
    {
        cursor += 1;
    }
    let character = *characters.get(cursor)?;
    if character == ')' {
        return Some((String::new(), cursor + 1));
    }
    if character == '<' {
        let (destination, suffix_start) = parse_angle_destination(characters, cursor + 1)?;
        let end = consume_link_suffix(characters, suffix_start)?;
        return Some((destination, end));
    }

    let (destination, suffix_start) = parse_bare_destination(characters, cursor)?;
    match suffix_start {
        LinkSuffix::Consumed(end) => Some((destination, end)),
        LinkSuffix::Pending(start) => Some((destination, consume_link_suffix(characters, start)?)),
    }
}

fn parse_angle_destination(characters: &[char], mut cursor: usize) -> Option<(String, usize)> {
    let mut destination = String::new();
    while let Some(character) = characters.get(cursor).copied() {
        match character {
            '\\' => {
                cursor += 1;
                destination.push(*characters.get(cursor)?);
            }
            '>' => return Some((destination, cursor + 1)),
            _ => destination.push(character),
        }
        cursor += 1;
    }
    None
}

enum LinkSuffix {
    Consumed(usize),
    Pending(usize),
}

fn parse_bare_destination(characters: &[char], mut cursor: usize) -> Option<(String, LinkSuffix)> {
    let mut destination = String::new();
    let mut parentheses = 0usize;
    while let Some(character) = characters.get(cursor).copied() {
        match character {
            '\\' => {
                cursor += 1;
                destination.push(*characters.get(cursor)?);
            }
            '(' => {
                parentheses += 1;
                destination.push(character);
            }
            ')' if parentheses == 0 => {
                return Some((destination, LinkSuffix::Consumed(cursor + 1)));
            }
            ')' => {
                parentheses -= 1;
                destination.push(character);
            }
            character if character.is_whitespace() && parentheses == 0 => {
                return Some((destination, LinkSuffix::Pending(cursor)));
            }
            _ => destination.push(character),
        }
        cursor += 1;
    }
    None
}

fn consume_link_suffix(characters: &[char], mut cursor: usize) -> Option<usize> {
    let before_whitespace = cursor;
    while characters
        .get(cursor)
        .is_some_and(|character| character.is_whitespace())
    {
        cursor += 1;
    }
    if characters.get(cursor) == Some(&')') {
        return Some(cursor + 1);
    }
    if cursor == before_whitespace {
        return None;
    }

    let closing = match characters.get(cursor)? {
        '"' => '"',
        '\'' => '\'',
        '(' => ')',
        _ => return None,
    };
    cursor += 1;
    loop {
        match characters.get(cursor).copied()? {
            '\\' => cursor += 2,
            character if character == closing => {
                cursor += 1;
                break;
            }
            _ => cursor += 1,
        }
    }
    while characters
        .get(cursor)
        .is_some_and(|character| character.is_whitespace())
    {
        cursor += 1;
    }
    (characters.get(cursor) == Some(&')')).then_some(cursor + 1)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        process,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;

    static NEXT_TREE_ID: AtomicU64 = AtomicU64::new(0);

    struct TestTree {
        container: PathBuf,
        root: PathBuf,
    }

    impl TestTree {
        fn new() -> Self {
            let id = NEXT_TREE_ID.fetch_add(1, Ordering::Relaxed);
            let container =
                std::env::temp_dir().join(format!("minios-docs-{}-{id}", process::id()));
            let root = container.join("repository");
            fs::create_dir_all(&root).expect("must create documentation fixture directory");
            Self { container, root }
        }

        fn path(&self) -> &Path {
            &self.root
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("must create documentation fixture parent");
            }
            fs::write(path, contents).expect("must write documentation fixture");
        }

        fn write_outside(&self, relative: &str, contents: &str) {
            let path = self.container.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("must create outside fixture parent");
            }
            fs::write(path, contents).expect("must write outside fixture");
        }

        fn remove(&self, relative: &str) {
            fs::remove_file(self.root.join(relative)).expect("must remove documentation fixture");
        }

        fn write_complete_guide(&self) {
            for chapter in REQUIRED_CHAPTERS {
                self.write(
                    &format!("docs/guide/{chapter}"),
                    &complete_chapter("# Chapter\n"),
                );
            }
        }
    }

    impl Drop for TestTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.container);
        }
    }

    fn complete_chapter(prefix: &str) -> String {
        let mut chapter = String::from(prefix);
        for section in REQUIRED_SECTIONS {
            chapter.push_str(&format!("## {section}\ncontent\n"));
        }
        chapter
    }

    fn complete_publication_tree() -> TestTree {
        let temp = TestTree::new();
        temp.write(
            "LICENSE",
            "Licensed under either of Apache License, Version 2.0 or MIT License at your option.\nSee LICENSE-APACHE and LICENSE-MIT.\nSPDX-License-Identifier: MIT OR Apache-2.0\n",
        );
        for file in [
            "LICENSE-MIT",
            "LICENSE-APACHE",
            "SECURITY.md",
            "CONTRIBUTING.md",
        ] {
            temp.write(file, file);
        }
        temp.write(
            "README.md",
            "# MiniOS\n\nMIT OR Apache-2.0\n\n本番用のセキュリティー境界ではありません。\n",
        );
        temp.write(
            ".github/workflows/ci.yml",
            "name: CI\non:\n  push:\n    branches: [main]\n  pull_request:\njobs:\n  check:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n      - uses: dtolnay/rust-toolchain@6c977a6ca4077a0ceb28ffbe03f59d46e9ac8772\n      - uses: Swatinem/rust-cache@6323deb102c322ba6fcbdcafc7e3dddab59af2b6\n",
        );
        temp.write(
            ".github/dependabot.yml",
            "version: 2\nupdates:\n  - package-ecosystem: cargo\n    directory: /\n    schedule:\n      interval: weekly\n  - package-ecosystem: github-actions\n    directory: /\n    schedule:\n      interval: weekly\n",
        );
        temp
    }

    #[test]
    fn publication_files_require_both_licenses_and_policy_documents() {
        let temp = complete_publication_tree();
        temp.remove("LICENSE-MIT");

        let error = check_publication_files(temp.path()).unwrap_err();

        assert_eq!(error.path(), Path::new("LICENSE-MIT"));
    }

    #[test]
    fn publication_files_accept_complete_public_metadata() {
        let temp = complete_publication_tree();

        assert_eq!(check_publication_files(temp.path()), Ok(()));
    }

    #[test]
    fn publication_policy_requires_pinned_ci_and_dependabot() {
        let temp = complete_publication_tree();
        fs::write(
            temp.path().join(".github/workflows/ci.yml"),
            "runs-on: ubuntu-latest\nuses: actions/checkout@v7\n",
        )
        .unwrap();

        let error = check_publication_files(temp.path()).unwrap_err();

        assert_eq!(error.path(), Path::new(".github/workflows/ci.yml"));
    }

    #[test]
    fn publication_policy_rejects_pushes_from_every_branch() {
        let temp = complete_publication_tree();
        temp.write(
            ".github/workflows/ci.yml",
            "name: CI\non:\n  push:\n  pull_request:\njobs:\n  check:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n      - uses: dtolnay/rust-toolchain@6c977a6ca4077a0ceb28ffbe03f59d46e9ac8772\n      - uses: Swatinem/rust-cache@6323deb102c322ba6fcbdcafc7e3dddab59af2b6\n",
        );

        assert_eq!(
            check_publication_files(temp.path()),
            Err(DocsError::InvalidPublicationPolicy {
                path: PathBuf::from(".github/workflows/ci.yml"),
                required: "pull requests and pushes to main only",
            })
        );
    }

    #[test]
    fn publication_files_reject_readme_without_security_boundary_text() {
        let temp = complete_publication_tree();
        temp.write("README.md", "# MiniOS\n\nMIT OR Apache-2.0\n");

        let error = check_publication_files(temp.path()).unwrap_err();

        assert_eq!(error.path(), Path::new("README.md"));
    }

    #[test]
    fn publication_files_reject_internal_agent_documents() {
        let temp = complete_publication_tree();
        let path = temp.path().join("docs/superpowers/plans/internal.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "internal").unwrap();

        assert_eq!(
            check_publication_files(temp.path()),
            Err(DocsError::ForbiddenPublicationPath {
                path: PathBuf::from("docs/superpowers"),
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn publication_files_reject_dangling_internal_agent_documents_symlink() {
        use std::os::unix::fs::symlink;

        let temp = complete_publication_tree();
        let docs = temp.path().join("docs");
        fs::create_dir_all(&docs).unwrap();
        symlink(
            temp.path().join("missing-superpowers"),
            docs.join("superpowers"),
        )
        .unwrap();

        assert_eq!(
            check_publication_files(temp.path()),
            Err(DocsError::ForbiddenPublicationPath {
                path: PathBuf::from("docs/superpowers"),
            })
        );
    }

    #[test]
    fn publication_files_require_dual_license_entrypoint() {
        let temp = complete_publication_tree();
        std::fs::remove_file(temp.path().join("LICENSE")).unwrap();

        assert_eq!(
            check_publication_files(temp.path()),
            Err(DocsError::MissingPublicationFile {
                path: PathBuf::from("LICENSE"),
            })
        );
    }

    #[test]
    fn publication_files_reject_nonempty_root_license_without_dual_spdx_markers() {
        let temp = complete_publication_tree();
        temp.write("LICENSE", "All rights reserved.\n");

        assert_eq!(
            check_publication_files(temp.path()),
            Err(DocsError::MissingPublicationText {
                path: PathBuf::from("LICENSE"),
                required: "SPDX-License-Identifier: MIT OR Apache-2.0",
            })
        );
    }

    #[test]
    fn publication_policy_rejects_commented_ci_directives_and_symbolic_action_refs() {
        let temp = complete_publication_tree();
        temp.write(
            ".github/workflows/ci.yml",
            "name: CI\non:\n  push:\n    branches: [main]\n  pull_request:\njobs:\n  check:\n    runs-on: ubuntu-24.04\n    steps:\n      # uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n      - uses: actions/checkout@v7\n      - uses: dtolnay/rust-toolchain@6c977a6ca4077a0ceb28ffbe03f59d46e9ac8772\n      - uses: Swatinem/rust-cache@6323deb102c322ba6fcbdcafc7e3dddab59af2b6\n",
        );

        assert_eq!(
            check_publication_files(temp.path()),
            Err(DocsError::InvalidPublicationPolicy {
                path: PathBuf::from(".github/workflows/ci.yml"),
                required: "active uses directives pinned to full 40-hex commit SHAs",
            })
        );
    }

    #[test]
    fn publication_policy_rejects_commented_dependabot_update_entries() {
        let temp = complete_publication_tree();
        temp.write(
            ".github/dependabot.yml",
            "# version: 2\n# package-ecosystem: cargo\n# package-ecosystem: github-actions\n# interval: monthly\nnotes: package-ecosystem: cargo\n",
        );

        assert_eq!(
            check_publication_files(temp.path()),
            Err(DocsError::InvalidPublicationPolicy {
                path: PathBuf::from(".github/dependabot.yml"),
                required: "active version: 2",
            })
        );
    }

    #[test]
    fn publication_policy_rejects_active_action_directives_outside_job_steps() {
        let temp = complete_publication_tree();
        temp.write(
            ".github/workflows/ci.yml",
            "name: CI\non:\n  push:\n    branches: [main]\n  pull_request:\njobs:\n  check:\n    runs-on: ubuntu-24.04\n    steps:\n      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1\n      - uses: dtolnay/rust-toolchain@6c977a6ca4077a0ceb28ffbe03f59d46e9ac8772\n      - uses: Swatinem/rust-cache@6323deb102c322ba6fcbdcafc7e3dddab59af2b6\nuses: actions/cache@v4\n",
        );

        assert_eq!(
            check_publication_files(temp.path()),
            Err(DocsError::InvalidPublicationPolicy {
                path: PathBuf::from(".github/workflows/ci.yml"),
                required: "active steps.<step>.uses directive",
            })
        );
    }

    #[test]
    fn reports_a_missing_relative_markdown_link() {
        let temp = TestTree::new();
        temp.write("README.md", "[missing](docs/missing.md)\n");
        let error = check_local_links(temp.path()).unwrap_err();
        assert_eq!(error.path(), Path::new("docs/missing.md"));
    }

    #[test]
    fn missing_link_diagnostic_names_source_destination_and_line() {
        let temp = TestTree::new();
        temp.write("docs/index.md", "# Index\n[missing](missing.md)\n");

        let diagnostic = check_local_links(temp.path()).unwrap_err().to_string();

        assert!(diagnostic.contains("docs/index.md:2"));
        assert!(diagnostic.contains("missing.md"));
    }

    #[test]
    fn accepts_existing_relative_markdown_links_and_anchors() {
        let temp = TestTree::new();
        temp.write("README.md", "[guide](docs/guide.md#start)\n");
        temp.write("docs/guide.md", "# Start\n");
        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn accepts_parent_segments_that_remain_inside_repository() {
        let temp = TestTree::new();
        temp.write("docs/guide/chapter.md", "[用語集](../glossary.md)\n");
        temp.write("docs/glossary.md", "# 用語集\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn accepts_repository_root_given_through_a_symlink() {
        use std::os::unix::fs::symlink;

        let temp = TestTree::new();
        temp.write("README.md", "[guide](guide.md)\n");
        temp.write("guide.md", "# Guide\n");
        let linked_root = temp.container.join("linked-repository");
        symlink(temp.path(), &linked_root).expect("must create repository root symlink fixture");

        assert_eq!(check_local_links(&linked_root), Ok(()));
    }

    #[test]
    fn rejects_parent_segments_that_escape_repository() {
        let temp = TestTree::new();
        temp.write("README.md", "[outside](../outside.md)\n");
        temp.write_outside("outside.md", "# Outside\n");

        let error = check_local_links(temp.path()).unwrap_err();
        let diagnostic = error.to_string();
        assert!(diagnostic.contains("README.md:1"));
        assert!(diagnostic.contains("../outside.md"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_file_symlink_destination_outside_repository() {
        use std::os::unix::fs::symlink;

        let temp = TestTree::new();
        temp.write("README.md", "[outside](linked.md)\n");
        temp.write_outside("outside.md", "# Outside\n");
        symlink(
            temp.container.join("outside.md"),
            temp.root.join("linked.md"),
        )
        .expect("must create file symlink fixture");

        let diagnostic = check_local_links(temp.path()).unwrap_err().to_string();
        assert!(diagnostic.contains("README.md:1"));
        assert!(diagnostic.contains("linked.md"));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_directory_symlink_destination_outside_repository() {
        use std::os::unix::fs::symlink;

        let temp = TestTree::new();
        temp.write("README.md", "[outside](linked/outside.md)\n");
        temp.write_outside("outside/destination.md", "# Outside\n");
        symlink(temp.container.join("outside"), temp.root.join("linked"))
            .expect("must create directory symlink fixture");

        let diagnostic = check_local_links(temp.path()).unwrap_err().to_string();
        assert!(diagnostic.contains("README.md:1"));
        assert!(diagnostic.contains("linked/outside.md"));
    }

    #[cfg(unix)]
    #[test]
    fn does_not_traverse_directory_symlinks_while_finding_markdown() {
        use std::os::unix::fs::symlink;

        let temp = TestTree::new();
        temp.write("README.md", "# Repository\n");
        temp.write_outside("outside/broken.md", "[missing](missing.md)\n");
        symlink(temp.container.join("outside"), temp.root.join("linked"))
            .expect("must create directory symlink fixture");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn resolves_relative_destination_from_the_source_directory() {
        let temp = TestTree::new();
        temp.write("docs/案内.md", "[用語集](用語集.md)\n");
        temp.write("docs/用語集.md", "# 用語集\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn ignores_markdown_below_git_and_target_directories() {
        let temp = TestTree::new();
        temp.write(".git/notes.md", "[missing](missing.md)\n");
        temp.write("target/generated/docs.md", "[missing](missing.md)\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn ignores_http_https_and_mailto_destinations() {
        let temp = TestTree::new();
        temp.write(
            "README.md",
            "[http](http://example.com) [https](https://example.com) [mail](mailto:learner@example.com)\n",
        );

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn ignores_absolute_markdown_destinations() {
        let temp = TestTree::new();
        temp.write(
            "README.md",
            "[site-root](/not-a-repository-relative-document.md)\n",
        );

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn ignores_inline_destination_inside_a_fenced_code_block() {
        let temp = TestTree::new();
        temp.write(
            "README.md",
            "```rust\nlet fixture = \"[missing](docs/missing.md)\";\n```\n",
        );

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn ignores_inline_destination_inside_a_tilde_fenced_code_block() {
        let temp = TestTree::new();
        temp.write(
            "README.md",
            "~~~~rust\nlet fixture = \"[missing](docs/missing.md)\";\n~~~~\n",
        );

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn ignores_inline_destination_inside_an_inline_code_span() {
        let temp = TestTree::new();
        temp.write("README.md", "`[example](missing.md)`\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn inline_code_span_closes_only_on_the_same_backtick_run_length() {
        let temp = TestTree::new();
        temp.write("README.md", "``code `[example](missing.md)` still code``\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn ignores_an_escaped_closing_bracket_before_parenthesis() {
        let temp = TestTree::new();
        temp.write("README.md", "literal \\](missing.md)\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn finds_a_real_link_immediately_after_inline_code() {
        let temp = TestTree::new();
        temp.write(
            "README.md",
            "`[ignored](ignored.md)`[missing](real-missing.md)\n",
        );

        let error = check_local_links(temp.path()).unwrap_err();
        assert_eq!(error.path(), Path::new("real-missing.md"));
    }

    #[test]
    fn finds_a_real_link_immediately_after_an_escaped_pseudo_link() {
        let temp = TestTree::new();
        temp.write("README.md", "\\](ignored.md)[missing](real-missing.md)\n");

        let error = check_local_links(temp.path()).unwrap_err();
        assert_eq!(error.path(), Path::new("real-missing.md"));
    }

    #[test]
    fn inline_code_and_escapes_accept_utf8_without_panicking() {
        let temp = TestTree::new();
        temp.write(
            "README.md",
            "日本語`[無視](存在しない.md)`と \\](存在しない.md)\n",
        );

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn shorter_marker_does_not_close_a_fenced_code_block() {
        let temp = TestTree::new();
        temp.write(
            "README.md",
            "~~~~markdown\n~~~\n[missing](docs/missing.md)\n~~~~\n",
        );

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn four_space_indented_backticks_do_not_open_a_fence() {
        let temp = TestTree::new();
        temp.write("README.md", "    ```rust\n[missing](docs/missing.md)\n");

        let error = check_local_links(temp.path()).unwrap_err();
        assert_eq!(error.path(), Path::new("docs/missing.md"));
    }

    #[test]
    fn four_space_indented_tildes_do_not_open_a_fence() {
        let temp = TestTree::new();
        temp.write("README.md", "    ~~~rust\n[missing](docs/missing.md)\n");

        let error = check_local_links(temp.path()).unwrap_err();
        assert_eq!(error.path(), Path::new("docs/missing.md"));
    }

    #[test]
    fn tab_indented_marker_does_not_open_a_fence() {
        let temp = TestTree::new();
        temp.write("README.md", "\t```rust\n[missing](docs/missing.md)\n");

        let error = check_local_links(temp.path()).unwrap_err();
        assert_eq!(error.path(), Path::new("docs/missing.md"));
    }

    #[test]
    fn four_space_indented_marker_does_not_close_a_fence() {
        let temp = TestTree::new();
        temp.write(
            "README.md",
            "~~~~rust\n    ~~~~\n[missing](docs/missing.md)\n~~~~\n",
        );

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn three_space_indented_markers_delimit_a_fence() {
        let temp = TestTree::new();
        temp.write(
            "README.md",
            "   ```rust\n[missing](docs/missing.md)\n   ```\n",
        );

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn accepts_inline_destination_followed_by_a_title() {
        let temp = TestTree::new();
        temp.write("README.md", "[guide](guide.md \"学習ガイド\")\n");
        temp.write("guide.md", "# Guide\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn does_not_parse_a_link_inside_a_double_quoted_title() {
        let temp = TestTree::new();
        temp.write("README.md", "[guide](guide.md \"see ](missing.md)\")\n");
        temp.write("guide.md", "# Guide\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn does_not_parse_a_link_inside_a_single_quoted_title() {
        let temp = TestTree::new();
        temp.write("README.md", "[guide](guide.md 'see ](missing.md)')\n");
        temp.write("guide.md", "# Guide\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn accepts_a_parenthesized_title_with_escaped_delimiters() {
        let temp = TestTree::new();
        temp.write("README.md", "[guide](missing.md (see \\(details\\)))\n");

        let error = check_local_links(temp.path()).unwrap_err();
        assert_eq!(error.path(), Path::new("missing.md"));
    }

    #[test]
    fn escaped_quote_does_not_end_a_double_quoted_title() {
        let temp = TestTree::new();
        temp.write(
            "README.md",
            "[guide](guide.md \"quoted \\\" ](missing.md)\")\n",
        );
        temp.write("guide.md", "# Guide\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn finds_a_second_link_after_a_titled_link() {
        let temp = TestTree::new();
        temp.write(
            "README.md",
            "[guide](guide.md \"see it\") [missing](missing.md)\n",
        );
        temp.write("guide.md", "# Guide\n");

        let error = check_local_links(temp.path()).unwrap_err();
        assert_eq!(error.path(), Path::new("missing.md"));
    }

    #[test]
    fn malformed_title_suffix_is_not_treated_as_a_link() {
        let temp = TestTree::new();
        temp.write("README.md", "[guide](missing.md \"title\" trailing)\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn unterminated_escaped_title_does_not_panic() {
        let temp = TestTree::new();
        temp.write("README.md", "[guide](missing.md \"unterminated\\\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn accepts_angle_bracket_destination_with_spaces() {
        let temp = TestTree::new();
        temp.write("README.md", "[guide](<docs/file name.md>)\n");
        temp.write("docs/file name.md", "# Guide\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn accepts_destination_with_escaped_parentheses() {
        let temp = TestTree::new();
        temp.write("README.md", "[guide](docs/guide\\(ja\\).md)\n");
        temp.write("docs/guide(ja).md", "# Guide\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn accepts_destination_with_nested_parentheses() {
        let temp = TestTree::new();
        temp.write("README.md", "[guide](docs/guide(ja).md)\n");
        temp.write("docs/guide(ja).md", "# Guide\n");

        assert_eq!(check_local_links(temp.path()), Ok(()));
    }

    #[test]
    fn rejects_a_guide_chapter_missing_required_sections() {
        let temp = TestTree::new();
        temp.write_complete_guide();
        temp.write("docs/guide/01-introduction.md", "# Example\n## 学習目標\n");
        let error = check_guide_structure(temp.path()).unwrap_err();
        assert_eq!(error.missing_section(), "背景");
    }

    #[test]
    fn every_required_guide_section_is_mandatory() {
        let sections = [
            "学習目標",
            "背景",
            "実装",
            "実行と確認",
            "よくある失敗",
            "演習",
            "次の章",
        ];

        for omitted in sections {
            let temp = TestTree::new();
            temp.write_complete_guide();
            let mut chapter = String::from("# Example\n");
            for section in sections {
                if section != omitted {
                    chapter.push_str(&format!("## {section}\ncontent\n"));
                }
            }
            temp.write("docs/guide/01-introduction.md", &chapter);

            let error = check_guide_structure(temp.path()).unwrap_err();
            assert_eq!(error.missing_section(), omitted);
        }
    }

    #[test]
    fn guide_structure_scope_is_chapters_one_through_sixteen() {
        let temp = TestTree::new();
        temp.write_complete_guide();
        temp.write("docs/guide/15-not-a-milestone-chapter.md", "# Appendix\n");

        assert_eq!(check_guide_structure(temp.path()), Ok(()));
    }

    #[test]
    fn rejects_a_missing_guide_root() {
        let temp = TestTree::new();

        let error = check_guide_structure(temp.path()).unwrap_err();
        assert!(error.path().ends_with("docs/guide"));
    }

    #[test]
    fn rejects_a_missing_required_chapter() {
        let temp = TestTree::new();
        temp.write_complete_guide();
        temp.remove("docs/guide/07-traps-and-interrupts.md");

        let error = check_guide_structure(temp.path()).unwrap_err();
        assert!(error.path().ends_with("07-traps-and-interrupts.md"));
        assert!(error.to_string().contains("missing required guide chapter"));
    }

    #[test]
    fn ignores_required_heading_inside_a_tilde_fence() {
        let temp = TestTree::new();
        temp.write_complete_guide();
        let chapter = complete_chapter("# Chapter\n~~~~markdown\n## 背景\n~~~~\n");
        let chapter = chapter.replacen("## 背景\ncontent\n", "", 1);
        temp.write("docs/guide/01-introduction.md", &chapter);

        let error = check_guide_structure(temp.path()).unwrap_err();
        assert_eq!(error.missing_section(), "背景");
    }

    #[test]
    fn level_three_heading_does_not_satisfy_required_section() {
        let temp = TestTree::new();
        temp.write_complete_guide();
        let chapter = complete_chapter("# Chapter\n### 背景\n");
        let chapter = chapter.replacen("## 背景\ncontent\n", "", 1);
        temp.write("docs/guide/01-introduction.md", &chapter);

        let error = check_guide_structure(temp.path()).unwrap_err();
        assert_eq!(error.missing_section(), "背景");
    }

    #[test]
    fn four_space_indented_heading_does_not_satisfy_required_section() {
        let temp = TestTree::new();
        temp.write_complete_guide();
        let chapter = complete_chapter("# Chapter\n    ## 背景\n");
        let chapter = chapter.replacen("## 背景\ncontent\n", "", 1);
        temp.write("docs/guide/01-introduction.md", &chapter);

        let error = check_guide_structure(temp.path()).unwrap_err();
        assert_eq!(error.missing_section(), "背景");
    }

    #[test]
    fn tab_indented_heading_does_not_satisfy_required_section() {
        let temp = TestTree::new();
        temp.write_complete_guide();
        let chapter = complete_chapter("# Chapter\n\t## 背景\n");
        let chapter = chapter.replacen("## 背景\ncontent\n", "", 1);
        temp.write("docs/guide/01-introduction.md", &chapter);

        let error = check_guide_structure(temp.path()).unwrap_err();
        assert_eq!(error.missing_section(), "背景");
    }

    #[test]
    fn three_space_indented_heading_satisfies_required_section() {
        let temp = TestTree::new();
        temp.write_complete_guide();
        let chapter = complete_chapter("# Chapter\n   ## 背景\n");
        let chapter = chapter.replacen("## 背景\ncontent\n", "", 1);
        temp.write("docs/guide/01-introduction.md", &chapter);

        assert_eq!(check_guide_structure(temp.path()), Ok(()));
    }

    fn harness_commands(count: usize) -> Vec<String> {
        (1..=count)
            .map(|index| format!("phase command {index}"))
            .collect()
    }

    fn harness_chapter(count: usize, list: &[String]) -> String {
        let numbered: String = list
            .iter()
            .enumerate()
            .map(|(index, command)| format!("{}. {command}\n", index + 1))
            .collect();
        format!(
            "```text\n{numbered}```\n\n```console\n$ cargo xtask check\n[1/{count}] phase command 1\nphase 1/{count} passed (elapsed: ...s)\n...\n[{count}/{count}] phase command {count}\nphase {count}/{count} passed (elapsed: ...s)\nsummary: PASSED all {count} phases (elapsed: ...s)\n```\n"
        )
    }

    #[test]
    fn harness_example_rejects_a_phase_total_that_differs_from_the_plan() {
        let temp = TestTree::new();
        temp.write(
            "docs/guide/11-test-harness.md",
            &harness_chapter(27, &harness_commands(28)),
        );

        assert_eq!(
            check_harness_example(temp.path(), &harness_commands(28)),
            Err(DocsError::InvalidHarnessExample {
                path: PathBuf::from("docs/guide/11-test-harness.md"),
                expected_phase_count: 28,
            })
        );
    }

    #[test]
    fn harness_example_rejects_a_phase_list_that_differs_from_the_plan() {
        let temp = TestTree::new();
        let mut stale = harness_commands(28);
        stale[3] = "renamed phase".to_owned();
        temp.write(
            "docs/guide/11-test-harness.md",
            &harness_chapter(28, &stale),
        );

        assert_eq!(
            check_harness_example(temp.path(), &harness_commands(28)),
            Err(DocsError::StaleHarnessPhaseList {
                path: PathBuf::from("docs/guide/11-test-harness.md"),
            })
        );
    }

    #[test]
    fn harness_example_accepts_the_plan_phase_total_and_list() {
        let temp = TestTree::new();
        temp.write(
            "docs/guide/11-test-harness.md",
            &harness_chapter(28, &harness_commands(28)),
        );

        assert_eq!(
            check_harness_example(temp.path(), &harness_commands(28)),
            Ok(())
        );
    }

    #[test]
    fn hand_written_phase_count_in_prose_is_rejected() {
        let temp = TestTree::new();
        temp.write("README.md", "# MiniOS\n\n全体を33段階で検査します。\n");

        assert_eq!(
            check_hand_written_phase_counts(temp.path()),
            Err(DocsError::HandWrittenPhaseCount {
                path: PathBuf::from("README.md"),
                line: 3,
            })
        );
    }

    #[test]
    fn phase_counts_outside_published_docs_are_ignored() {
        let temp = TestTree::new();
        temp.write(".devin/specs/note.md", "33段階\n");
        temp.write(".claude/worktrees/old/README.md", "31段階\n");
        temp.write("guest/NOTES.md", "44段階\n");

        assert_eq!(check_hand_written_phase_counts(temp.path()), Ok(()));
    }

    #[test]
    fn hand_written_phase_count_under_docs_is_rejected() {
        let temp = TestTree::new();
        temp.write("docs/reference/roadmap.md", "18個の経路を含む33段階\n");

        assert_eq!(
            check_hand_written_phase_counts(temp.path()),
            Err(DocsError::HandWrittenPhaseCount {
                path: PathBuf::from("docs/reference/roadmap.md"),
                line: 1,
            })
        );
    }

    #[test]
    fn phase_words_without_a_leading_digit_or_inside_code_are_accepted() {
        let temp = TestTree::new();
        temp.write(
            "docs/reference/roadmap.md",
            "### 段階0：整合\n\n五つの段階に分け、二段階で検証します。\n\n```text\n49段階\n```\n",
        );

        assert_eq!(check_hand_written_phase_counts(temp.path()), Ok(()));
    }
}
