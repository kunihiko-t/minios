//! `uniq`の引数の読み方と、続く同じ行のまとめ方。
//!
//! coreとallocだけに依存し、`guest/src/lib.rs`がtest時だけ取り込んで、host上の
//! `cargo test -p minios-guest --lib`で検査する。

use alloc::vec::Vec;

/// 1行の長さの上限（byte）。改行は数えない。
pub const LINE_MAX: usize = 64 * 1024;

/// 引数の読み方の誤り。`uniq`は使い方を出して2で終了する。
#[derive(Debug, PartialEq, Eq)]
pub struct Usage;

/// 1行が[`LINE_MAX`]を超えた。
#[derive(Debug, PartialEq, Eq)]
pub struct TooLong;

/// 読んだ引数。
#[derive(Debug, PartialEq, Eq)]
pub struct Options<'a> {
    /// `-c`。各行の前に、続いた回数を付ける。
    pub count: bool,
    /// 読むfileの名前。無ければstdinを読む。
    pub file: Option<&'a [u8]>,
}

/// argv[1..]を読む。先頭の`-c`（繰り返してもよい）の後に、fileの名前を
/// 高々1個取る。`--`は引数の終わりを示し、後ろの語は`-`で始まってもfileの
/// 名前になる。`-`だけの語もfileの名前である。
pub fn parse_options<'a>(words: &[&'a [u8]]) -> Result<Options<'a>, Usage> {
    let mut count = false;
    let mut first_file = 0;
    while let Some(&word) = words.get(first_file) {
        match word {
            b"--" => {
                first_file += 1;
                break;
            }
            [b'-', flags @ ..] if !flags.is_empty() => {
                if flags.iter().any(|&flag| flag != b'c') {
                    return Err(Usage);
                }
                count = true;
            }
            _ => break,
        }
        first_file += 1;
    }
    match words[first_file..] {
        [] => Ok(Options { count, file: None }),
        [file] => Ok(Options {
            count,
            file: Some(file),
        }),
        _ => Err(Usage),
    }
}

/// 続く同じ行を1行にまとめる。入力を少しずつ受け取り、まとめ終えた行を
/// 出力へ溜める。行が続くかは次の行を見るまで決まらないため、出力は
/// 入力より1行遅れる。
pub struct Uniq {
    count: bool,
    /// 読みかけの行。改行はまだ来ていない。
    line: Vec<u8>,
    /// まとめている行。
    group: Vec<u8>,
    /// `group`が続いた回数。0は、まとめている行がまだ無いこと。
    repeats: usize,
    /// まだ書いていない出力。
    output: Vec<u8>,
}

impl Uniq {
    /// `count`が真なら、各行の前に続いた回数を付ける。
    pub fn new(count: bool) -> Self {
        Self {
            count,
            line: Vec::new(),
            group: Vec::new(),
            repeats: 0,
            output: Vec::new(),
        }
    }

    /// 入力の続きの`bytes`を受け取る。1行が[`LINE_MAX`]を超えたら、その行を
    /// 捨てて`Err`を返す。それまでにまとめた行は[`Uniq::finish`]で出せる。
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), TooLong> {
        let mut rest = bytes;
        while let Some(newline) = rest.iter().position(|&byte| byte == b'\n') {
            self.extend_line(&rest[..newline])?;
            self.end_line();
            rest = &rest[newline + 1..];
        }
        self.extend_line(rest)
    }

    /// 入力の終わり。改行で終わらない最終行も1行と数え、まとめていた行を
    /// 出力へ入れる。
    pub fn finish(&mut self) {
        if !self.line.is_empty() {
            self.end_line();
        }
        self.flush_group();
    }

    /// まだ書いていない出力。
    pub fn output(&self) -> &[u8] {
        &self.output
    }

    /// 書き終えた出力を捨てる。
    pub fn clear_output(&mut self) {
        self.output.clear();
    }

    fn extend_line(&mut self, bytes: &[u8]) -> Result<(), TooLong> {
        if self.line.len() + bytes.len() > LINE_MAX {
            self.line.clear();
            return Err(TooLong);
        }
        self.line.extend_from_slice(bytes);
        Ok(())
    }

    fn end_line(&mut self) {
        if self.repeats > 0 && self.line == self.group {
            self.repeats += 1;
        } else {
            self.flush_group();
            core::mem::swap(&mut self.group, &mut self.line);
            self.repeats = 1;
        }
        self.line.clear();
    }

    fn flush_group(&mut self) {
        if self.repeats == 0 {
            return;
        }
        if self.count {
            let prefix = alloc::format!("{:>7} ", self.repeats);
            self.output.extend_from_slice(prefix.as_bytes());
        }
        self.output.extend_from_slice(&self.group);
        self.output.push(b'\n');
        self.repeats = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `chunks`を順に渡して最後に`finish`した出力。
    fn run(count: bool, chunks: &[&[u8]]) -> Vec<u8> {
        let mut uniq = Uniq::new(count);
        for chunk in chunks {
            uniq.push(chunk).unwrap();
        }
        uniq.finish();
        uniq.output().to_vec()
    }

    #[test]
    fn options_take_count_flags_and_at_most_one_file() {
        assert_eq!(
            parse_options(&[]),
            Ok(Options {
                count: false,
                file: None
            })
        );
        let words: [&[u8]; 3] = [b"-c", b"-cc", b"FILE.TXT"];
        assert_eq!(
            parse_options(&words),
            Ok(Options {
                count: true,
                file: Some(b"FILE.TXT")
            })
        );
        // `--`の後ろの語と、`-`だけの語はfileの名前である。
        let words: [&[u8]; 2] = [b"--", b"-c"];
        assert_eq!(
            parse_options(&words),
            Ok(Options {
                count: false,
                file: Some(b"-c")
            })
        );
        assert_eq!(
            parse_options(&[b"-"]),
            Ok(Options {
                count: false,
                file: Some(b"-")
            })
        );
    }

    #[test]
    fn options_reject_unknown_flags_and_a_second_file() {
        for word in [&b"-x"[..], b"-cx", b"-d", b"--count"] {
            assert_eq!(parse_options(&[word]), Err(Usage), "{word:?}");
        }
        let words: [&[u8]; 2] = [b"A.TXT", b"B.TXT"];
        assert_eq!(parse_options(&words), Err(Usage));
        let words: [&[u8]; 3] = [b"-c", b"--", b"A.TXT"];
        assert_eq!(parse_options(&words[..2]).map(|o| o.file), Ok(None));
        assert_eq!(
            parse_options(&words).map(|o| o.file),
            Ok(Some(&b"A.TXT"[..]))
        );
    }

    #[test]
    fn adjacent_equal_lines_collapse_into_one() {
        assert_eq!(run(false, &[b"a\na\nb\na\na\na\n"]), b"a\nb\na\n");
        assert_eq!(run(false, &[b""]), b"");
        assert_eq!(run(false, &[]), b"");
        // 空の行も1行で、続けばまとまる。
        assert_eq!(run(false, &[b"\n\nx\n\n"]), b"\nx\n\n");
    }

    #[test]
    fn counts_are_right_aligned_in_seven_columns() {
        assert_eq!(
            run(true, &[b"a\na\nb\na\n"]),
            b"      2 a\n      1 b\n      1 a\n"
        );
        let many: Vec<u8> = b"z\n".repeat(12_345_678);
        assert_eq!(run(true, &[&many]), b"12345678 z\n");
    }

    #[test]
    fn lines_may_span_reads_and_the_last_line_may_lack_a_newline() {
        assert_eq!(
            run(true, &[b"he", b"llo\nhel", b"lo\nwor", b"ld"]),
            b"      2 hello\n      1 world\n"
        );
        // 改行で終わらない最終行は、改行で終わる同じ行とまとまる。
        assert_eq!(run(false, &[b"same\nsame"]), b"same\n");
        // 行の途中までが同じでも、別の行である。
        assert_eq!(run(false, &[b"ab\nabc\nab\n"]), b"ab\nabc\nab\n");
    }

    #[test]
    fn output_lags_one_line_behind_the_input() {
        let mut uniq = Uniq::new(false);
        uniq.push(b"a\na\n").unwrap();
        assert_eq!(uniq.output(), b"");
        uniq.push(b"b\n").unwrap();
        assert_eq!(uniq.output(), b"a\n");
        uniq.clear_output();
        uniq.push(b"b").unwrap();
        uniq.finish();
        assert_eq!(uniq.output(), b"b\n");
    }

    // Catches the line limit drifting from the 64 KiB the README promises: a
    // line of 65,536 bytes is kept and one byte more is refused.
    #[test]
    fn the_line_limit_is_the_documented_64_kib() {
        let mut uniq = Uniq::new(false);
        uniq.push(&[b'x'; 65_536]).unwrap();
        assert_eq!(uniq.push(b"x"), Err(TooLong));
    }

    #[test]
    fn a_line_longer_than_the_limit_is_rejected_and_dropped() {
        let fits = [b'x'; LINE_MAX];
        assert_eq!(run(false, &[&fits]).len(), LINE_MAX + 1);

        let mut uniq = Uniq::new(true);
        uniq.push(b"kept\n").unwrap();
        uniq.push(&fits).unwrap();
        assert_eq!(uniq.push(b"y"), Err(TooLong));
        // 超えた行は捨て、それまでにまとめた行だけが残る。
        uniq.finish();
        assert_eq!(uniq.output(), b"      1 kept\n");
    }
}
