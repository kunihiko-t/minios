//! `cp`の複製先のpathと、置き換えに使う一時fileのpathの組み立て方。
//!
//! coreだけに依存し、`guest/src/lib.rs`がtest時だけ取り込んで、host上の
//! `cargo test -p minios-guest --lib`で検査する。

use minios_abi::syscall::MAX_PATH_LEN;

/// 組み立てたpath。kernelが受け付けるpathの上限（`MAX_PATH_LEN`）までを
/// 固定長bufferへ置き、heapを使わない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathBuf {
    bytes: [u8; MAX_PATH_LEN],
    len: usize,
}

impl PathBuf {
    const fn new() -> Self {
        Self {
            bytes: [0; MAX_PATH_LEN],
            len: 0,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    /// `part`を末尾へ足す。上限を越えるなら`None`。
    fn push(&mut self, part: &[u8]) -> Option<()> {
        let end = self
            .len
            .checked_add(part.len())
            .filter(|&end| end <= MAX_PATH_LEN)?;
        self.bytes[self.len..end].copy_from_slice(part);
        self.len = end;
        Some(())
    }

    /// `value`を10進で末尾へ足す。
    fn push_decimal(&mut self, mut value: usize) -> Option<()> {
        let mut digits = [0u8; 20];
        let mut start = digits.len();
        loop {
            start -= 1;
            digits[start] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.push(&digits[start..])
    }
}

/// 末尾の`/`を除く。root（`/`）はそのまま残す。
fn trim_trailing_slashes(path: &[u8]) -> &[u8] {
    let mut end = path.len();
    while end > 1 && path[end - 1] == b'/' {
        end -= 1;
    }
    &path[..end]
}

/// pathの最後の要素（`DOCS/NOTE.TXT`なら`NOTE.TXT`）。末尾の`/`は除く。
pub fn file_name(path: &[u8]) -> &[u8] {
    let path = trim_trailing_slashes(path);
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(slash) => &path[slash + 1..],
        None => path,
    }
}

/// pathの最後の要素を除いた親directory。要素が1個なら空（作業directory）、
/// rootの直下なら`/`になる。
pub fn parent(path: &[u8]) -> &[u8] {
    let path = trim_trailing_slashes(path);
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(0) => b"/",
        Some(slash) => &path[..slash],
        None => b"",
    }
}

/// `dir`の中の`name`を指すpath。`dir`が空なら`name`だけ（作業directory）で、
/// `/`で終わる`dir`には区切りを重ねない。上限を越えるなら`None`。
pub fn join(dir: &[u8], name: &[u8]) -> Option<PathBuf> {
    let mut path = PathBuf::new();
    path.push(dir)?;
    if !dir.is_empty() && !dir.ends_with(b"/") {
        path.push(b"/")?;
    }
    path.push(name)?;
    Some(path)
}

/// 複製先のpath。`to`が既存のdirectoryなら、その中の`from`と同じ名前になる。
pub fn target(from: &[u8], to: &[u8], to_is_dir: bool) -> Option<PathBuf> {
    if to_is_dir {
        join(to, file_name(from))
    } else {
        join(b"", to)
    }
}

/// `target`と同じdirectoryへ置く一時fileのpath。名前は`CP<pid>.TMP`で、
/// pidは再利用されないため、同時に走る別の`cp`とも重ならない。
pub fn temp_path(target: &[u8], pid: usize) -> Option<PathBuf> {
    let mut name = PathBuf::new();
    name.push(b"CP")?;
    name.push_decimal(pid)?;
    name.push(b".TMP")?;
    join(parent(target), name.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(path: Option<PathBuf>) -> Option<String> {
        path.map(|path| String::from_utf8(path.as_bytes().to_vec()).unwrap())
    }

    #[test]
    fn file_name_and_parent_split_the_last_component() {
        assert_eq!(file_name(b"HELLO.TXT"), b"HELLO.TXT");
        assert_eq!(parent(b"HELLO.TXT"), b"");
        assert_eq!(file_name(b"DOCS/NOTE.TXT"), b"NOTE.TXT");
        assert_eq!(parent(b"DOCS/NOTE.TXT"), b"DOCS");
        assert_eq!(file_name(b"a/b/c.txt"), b"c.txt");
        assert_eq!(parent(b"a/b/c.txt"), b"a/b");
        // rootの直下の親はroot、`./`で始まるpathの親は`.`になる。
        assert_eq!(file_name(b"/x.txt"), b"x.txt");
        assert_eq!(parent(b"/x.txt"), b"/");
        assert_eq!(parent(b"./copy.txt"), b".");
        // 末尾の`/`は要素の区切りとして数えない。
        assert_eq!(file_name(b"work/"), b"work");
        assert_eq!(parent(b"a/work//"), b"a");
        // kernelのpath解決と同じく、rootの親はroot自身になる。
        assert_eq!(file_name(b"/"), b"");
        assert_eq!(parent(b"/"), b"/");
    }

    #[test]
    fn join_adds_one_separator_only_when_needed() {
        assert_eq!(text(join(b"work", b"a.txt")).as_deref(), Some("work/a.txt"));
        assert_eq!(
            text(join(b"work/", b"a.txt")).as_deref(),
            Some("work/a.txt")
        );
        assert_eq!(text(join(b"/", b"a.txt")).as_deref(), Some("/a.txt"));
        assert_eq!(text(join(b"", b"a.txt")).as_deref(), Some("a.txt"));
    }

    // kernelが受け付けるpathの上限ちょうどまでは組み立て、1 byte超えれば拒む。
    #[test]
    fn join_refuses_paths_over_the_kernel_limit() {
        let dir = [b'd'; MAX_PATH_LEN - 2];
        assert_eq!(
            join(&dir, b"x").map(|path| path.as_bytes().len()),
            Some(MAX_PATH_LEN)
        );
        assert_eq!(join(&dir, b"xy"), None);
        assert_eq!(join(b"", &[b'n'; MAX_PATH_LEN + 1]), None);
    }

    #[test]
    fn target_copies_into_a_directory_under_the_same_name() {
        let target = |from: &[u8], to: &[u8], dir| text(super::target(from, to, dir));
        assert_eq!(
            target(b"HELLO.TXT", b"copy.txt", false).as_deref(),
            Some("copy.txt")
        );
        assert_eq!(
            target(b"HELLO.TXT", b"DOCS", true).as_deref(),
            Some("DOCS/HELLO.TXT")
        );
        assert_eq!(
            target(b"DOCS/NOTE.TXT", b"/", true).as_deref(),
            Some("/NOTE.TXT")
        );
        assert_eq!(
            target(b"a/b.txt", b"work/", true).as_deref(),
            Some("work/b.txt")
        );
    }

    // 一時fileは複製先と同じdirectoryに置き、`rename`が同じdirectoryの中で置き換える。
    #[test]
    fn temp_path_sits_next_to_the_target() {
        assert_eq!(text(temp_path(b"copy.txt", 7)).as_deref(), Some("CP7.TMP"));
        assert_eq!(
            text(temp_path(b"./copy.txt", 0)).as_deref(),
            Some("./CP0.TMP")
        );
        assert_eq!(
            text(temp_path(b"DOCS/HELLO.TXT", 12)).as_deref(),
            Some("DOCS/CP12.TMP")
        );
        assert_eq!(text(temp_path(b"/x", 345)).as_deref(), Some("/CP345.TMP"));
        assert_eq!(
            text(temp_path(b"x", usize::MAX)).as_deref(),
            Some("CP18446744073709551615.TMP")
        );
    }
}
