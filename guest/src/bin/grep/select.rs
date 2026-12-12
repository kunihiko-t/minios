//! `grep`の引数の読み方と、行の組み立て方と選び方。
//!
//! coreだけに依存し、`guest/src/lib.rs`がtest時だけ取り込んで、host上の
//! `cargo test -p minios-guest --lib`で検査する。

/// 1行の上限（改行を除く）。超えた行は[`TooLong`]になる。
pub const LINE_MAX: usize = 512;

/// 引数の読み方の誤り。`grep`は使い方を出して2で終了する。
#[derive(Debug, PartialEq, Eq)]
pub struct Usage;

/// 読んだ引数。
#[derive(Debug, PartialEq, Eq)]
pub struct Options<'a> {
    /// 探すbyte列。正規表現ではなく、そのまま部分列として探す。
    pub pattern: &'a [u8],
    /// `-v`。patternを含まない行を選ぶ。
    pub invert: bool,
    /// argv[1..]のうち、fileの名前が始まる位置。
    pub first_file: usize,
}

/// argv[1..]を読む。patternより前の`-v`はoptionで、`--`はoptionの終わりを
/// 表す。それ以外の`-`で始まる語（`-`だけの語を除く）は使い方の誤りである。
/// optionの後ろの最初の語がpatternで、残りはfileの名前になる。
pub fn parse_options<'a>(words: &[&'a [u8]]) -> Result<Options<'a>, Usage> {
    let mut invert = false;
    let mut index = 0;
    while let Some(&word) = words.get(index) {
        match word {
            b"--" => {
                index += 1;
                break;
            }
            b"-v" => invert = true,
            [b'-', _, ..] => return Err(Usage),
            _ => break,
        }
        index += 1;
    }
    let pattern = words.get(index).ok_or(Usage)?;
    Ok(Options {
        pattern,
        invert,
        first_file: index + 1,
    })
}

/// `line`を選ぶか。`invert`なら`pattern`を含まない行を選ぶ。空のpatternは
/// どの行にも含まれる。
pub fn selects(line: &[u8], pattern: &[u8], invert: bool) -> bool {
    let found = pattern.is_empty() || line.windows(pattern.len()).any(|window| window == pattern);
    found != invert
}

/// 1行が[`LINE_MAX`]を超えた。
#[derive(Debug, PartialEq, Eq)]
pub struct TooLong;

/// 入力を行に組み立てる。readの区切りに関係なく、前のreadで途中まで来た
/// 行の続きも同じ行として扱う。
pub struct Lines {
    buffer: [u8; LINE_MAX],
    len: usize,
    /// 今の行が[`LINE_MAX`]を超えたか。
    overflow: bool,
}

impl Lines {
    /// 空の状態から組み立てる。
    pub const fn new() -> Self {
        Self {
            buffer: [0; LINE_MAX],
            len: 0,
            overflow: false,
        }
    }

    /// 1 byteを加える。改行で行が終われば、改行を除いた行を返す。
    pub fn push(&mut self, byte: u8) -> Option<Result<&[u8], TooLong>> {
        if byte == b'\n' {
            return Some(self.take());
        }
        if self.len == LINE_MAX {
            self.overflow = true;
        } else {
            self.buffer[self.len] = byte;
            self.len += 1;
        }
        None
    }

    /// 入力の終わりを伝える。改行で終わらない最後の行があれば返す。
    pub fn finish(&mut self) -> Option<Result<&[u8], TooLong>> {
        if self.len == 0 && !self.overflow {
            return None;
        }
        Some(self.take())
    }

    /// 組み立て中の行を返し、次の行のために空にする。
    fn take(&mut self) -> Result<&[u8], TooLong> {
        let len = core::mem::take(&mut self.len);
        if core::mem::take(&mut self.overflow) {
            return Err(TooLong);
        }
        Ok(&self.buffer[..len])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `bytes`を`chunk` byteずつのreadとして与え、組み立てた行を順に返す。
    fn lines_of(bytes: &[u8], chunk: usize) -> Vec<Result<Vec<u8>, TooLong>> {
        let mut lines = Lines::new();
        let mut out = Vec::new();
        for piece in bytes.chunks(chunk) {
            for &byte in piece {
                if let Some(line) = lines.push(byte) {
                    out.push(line.map(<[u8]>::to_vec));
                }
            }
        }
        if let Some(line) = lines.finish() {
            out.push(line.map(<[u8]>::to_vec));
        }
        out
    }

    fn ok(lines: &[&str]) -> Vec<Result<Vec<u8>, TooLong>> {
        lines
            .iter()
            .map(|line| Ok(line.as_bytes().to_vec()))
            .collect()
    }

    // readの区切りに関係なく同じ行になること。改行で終わらない最後の行も1行になる。
    #[test]
    fn assembles_the_same_lines_for_every_read_split() {
        let input = b"alpha\n\nbeta gamma\nlast";
        for chunk in 1..=input.len() {
            assert_eq!(
                lines_of(input, chunk),
                ok(&["alpha", "", "beta gamma", "last"]),
                "chunk {chunk}"
            );
        }
        assert_eq!(lines_of(b"", 1), ok(&[]));
        assert_eq!(lines_of(b"one\n", 4), ok(&["one"]));
    }

    // 上限ちょうどの行は通り、1 byte超えた行だけが誤りになって次の行は続く。
    #[test]
    fn reports_only_the_line_over_the_limit() {
        let fits = "x".repeat(LINE_MAX);
        let over = "y".repeat(LINE_MAX + 1);
        let input = format!("{fits}\n{over}\nnext\n{over}");
        let lines = lines_of(input.as_bytes(), 7);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], Ok(fits.into_bytes()));
        assert_eq!(lines[1], Err(TooLong));
        assert_eq!(lines[2], Ok(b"next".to_vec()));
        assert_eq!(lines[3], Err(TooLong));
    }

    #[test]
    fn selects_lines_that_contain_the_pattern() {
        assert!(selects(b"hello from virtio", b"from", false));
        assert!(selects(b"hello", b"hello", false));
        assert!(!selects(b"hello", b"hello!", false));
        assert!(!selects(b"Hello", b"hello", false));
        assert!(!selects(b"", b"x", false));
        // 空のpatternはどの行にも含まれる。
        assert!(selects(b"", b"", false));
        assert!(selects(b"any", b"", false));
        // `-v`は含まない行を選ぶ。
        assert!(!selects(b"hello from virtio", b"from", true));
        assert!(selects(b"note inside docs", b"from", true));
        assert!(!selects(b"any", b"", true));
    }

    #[test]
    fn options_take_flags_then_a_pattern_then_files() {
        let options = |words: &[&'static [u8]]| parse_options(words);
        assert_eq!(
            options(&[b"line", b"A.TXT", b"B.TXT"]),
            Ok(Options {
                pattern: b"line",
                invert: false,
                first_file: 1
            })
        );
        assert_eq!(
            options(&[b"-v", b"line"]),
            Ok(Options {
                pattern: b"line",
                invert: true,
                first_file: 2
            })
        );
        // `--`の後ろは`-`で始まってもpatternになる。`-`だけの語もpatternである。
        assert_eq!(
            options(&[b"--", b"-v"]),
            Ok(Options {
                pattern: b"-v",
                invert: false,
                first_file: 2
            })
        );
        assert_eq!(
            options(&[b"-", b"F"]),
            Ok(Options {
                pattern: b"-",
                invert: false,
                first_file: 1
            })
        );
        // patternの後ろの`-v`はfileの名前として残る。
        assert_eq!(options(&[b"x", b"-v"]).map(|o| o.first_file), Ok(1));
    }

    #[test]
    fn options_reject_unknown_flags_and_a_missing_pattern() {
        let cases: [&[&[u8]]; 5] = [&[], &[b"-v"], &[b"--"], &[b"-n", b"x"], &[b"-vx", b"x"]];
        for words in cases {
            assert_eq!(parse_options(words), Err(Usage), "{words:?}");
        }
    }
}
