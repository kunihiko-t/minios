//! `wc`の引数の読み方と数え方。
//!
//! coreだけに依存し、`guest/src/lib.rs`がtest時だけ取り込んで、host上の
//! `cargo test -p minios-guest --lib`で検査する。

use core::fmt;

/// 引数の読み方の誤り。`wc`は使い方を出して2で終了する。
#[derive(Debug, PartialEq, Eq)]
pub struct Usage;

/// 読んだ引数。
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    /// 行数を出すか（`-l`）。
    pub lines: bool,
    /// 単語数を出すか（`-w`）。
    pub words: bool,
    /// byte数を出すか（`-c`）。
    pub bytes: bool,
    /// argv[1..]のうち、fileの名前が始まる位置。
    pub first_file: usize,
}

/// argv[1..]の先頭の`-l`、`-w`、`-c`を読む。`-lw`のように1語へまとめてもよい。
/// どれも無ければ3つとも出す。`--`は引数の終わりを示し、後ろの語は`-`で
/// 始まってもfileの名前になる。`-`だけの語もfileの名前である。
pub fn parse_options(words: &[&[u8]]) -> Result<Options, Usage> {
    let mut options = Options {
        lines: false,
        words: false,
        bytes: false,
        first_file: 0,
    };
    while let Some(&word) = words.get(options.first_file) {
        match word {
            b"--" => {
                options.first_file += 1;
                break;
            }
            [b'-', flags @ ..] if !flags.is_empty() => {
                for &flag in flags {
                    match flag {
                        b'l' => options.lines = true,
                        b'w' => options.words = true,
                        b'c' => options.bytes = true,
                        _ => return Err(Usage),
                    }
                }
            }
            _ => break,
        }
        options.first_file += 1;
    }
    if !(options.lines || options.words || options.bytes) {
        options.lines = true;
        options.words = true;
        options.bytes = true;
    }
    Ok(options)
}

/// 単語を区切るbyte。空白、tab、改行、復帰。
fn is_separator(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// 行数、単語数、byte数の合計。
#[derive(Debug, Default)]
pub struct Counts {
    pub lines: usize,
    pub words: usize,
    pub bytes: usize,
    /// 直前のbyteが単語の中か。入力ごとに偽から始める。
    in_word: bool,
}

impl Counts {
    /// 次の入力を数え始める。単語は入力の境界をまたがないため、改行で
    /// 終わらないfileの末尾と次のfileの先頭は別の単語になり、合計は入力
    /// ごとの数の和になる。
    pub fn begin_input(&mut self) {
        self.in_word = false;
    }

    /// 入力の続きの`bytes`を数える。同じ入力の中では、readの区切りで
    /// 単語が切れることはない。
    pub fn feed(&mut self, bytes: &[u8]) {
        self.bytes += bytes.len();
        for &byte in bytes {
            let separator = is_separator(byte);
            if byte == b'\n' {
                self.lines += 1;
            }
            if !separator && !self.in_word {
                self.words += 1;
            }
            self.in_word = !separator;
        }
    }

    /// `options`が選んだ数を、行数、単語数、byte数の順に空白1個で区切って
    /// 書く[`fmt::Display`]。
    pub fn selected<'a>(&'a self, options: &'a Options) -> Selected<'a> {
        Selected {
            counts: self,
            options,
        }
    }
}

/// [`Counts::selected`]が返す、選んだ数の書き方。
pub struct Selected<'a> {
    counts: &'a Counts,
    options: &'a Options,
}

impl fmt::Display for Selected<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fields = [
            (self.options.lines, self.counts.lines),
            (self.options.words, self.counts.words),
            (self.options.bytes, self.counts.bytes),
        ];
        let mut separator = "";
        for (_, value) in fields.iter().filter(|(selected, _)| *selected) {
            write!(f, "{separator}{value}")?;
            separator = " ";
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 入力ごとに`chunks`を続けて渡し、(行数, 単語数, byte数)を返す。
    fn count(inputs: &[&[&[u8]]]) -> (usize, usize, usize) {
        let mut counts = Counts::default();
        for chunks in inputs {
            counts.begin_input();
            for chunk in *chunks {
                counts.feed(chunk);
            }
        }
        (counts.lines, counts.words, counts.bytes)
    }

    #[test]
    fn counts_lines_words_and_bytes() {
        assert_eq!(count(&[&[b"hello from virtio\n"]]), (1, 3, 18));
        assert_eq!(count(&[&[b""]]), (0, 0, 0));
        assert_eq!(count(&[]), (0, 0, 0));
        // 改行のない最終行も単語とbyteは数え、行は数えない。
        assert_eq!(count(&[&[b"no newline"]]), (0, 2, 10));
    }

    #[test]
    fn spaces_tabs_and_line_breaks_separate_words() {
        assert_eq!(count(&[&[b"a\tb\r\nc  d\n\n"]]), (3, 4, 11));
        assert_eq!(count(&[&[b"  \t\r\n"]]), (1, 0, 5));
        // 区切り以外のbyteは、制御文字やUTF-8の各byteも単語の一部になる。
        assert_eq!(count(&[&["こんにちは\u{7}x\n".as_bytes()]]), (1, 1, 18));
    }

    #[test]
    fn a_word_split_between_reads_counts_once() {
        assert_eq!(count(&[&[b"hel", b"lo wor", b"ld\n"]]), (1, 2, 12));
        assert_eq!(count(&[&[b"a ", b" b"]]), (0, 2, 4));
    }

    #[test]
    fn a_word_does_not_continue_into_the_next_input() {
        // 改行で終わらないfileの後でも、次のfileの先頭は新しい単語になる。
        assert_eq!(count(&[&[b"foo"], &[b"bar\n"]]), (1, 2, 7));
        assert_eq!(count(&[&[b"one two"], &[b""], &[b"three"]]), (0, 3, 12));
        assert_eq!(
            count(&[&[b"hello from virtio\n"], &[b"note inside docs\n"]]),
            (2, 6, 35)
        );
    }

    fn options(lines: bool, words: bool, bytes: bool, first_file: usize) -> Options {
        Options {
            lines,
            words,
            bytes,
            first_file,
        }
    }

    #[test]
    fn options_select_counts_and_default_to_all_three() {
        assert_eq!(parse_options(&[]), Ok(options(true, true, true, 0)));
        assert_eq!(
            parse_options(&[b"HELLO.TXT"]),
            Ok(options(true, true, true, 0))
        );
        assert_eq!(parse_options(&[b"-l"]), Ok(options(true, false, false, 1)));
        assert_eq!(parse_options(&[b"-w"]), Ok(options(false, true, false, 1)));
        assert_eq!(parse_options(&[b"-c"]), Ok(options(false, false, true, 1)));
        // 1語へまとめても、別の語に分けても、繰り返しても同じ。
        let words: [&[u8]; 3] = [b"-cl", b"-l", b"FILE.TXT"];
        assert_eq!(parse_options(&words), Ok(options(true, false, true, 2)));
        assert_eq!(
            parse_options(&[b"-w", b"-c", b"-lw"]),
            Ok(options(true, true, true, 3))
        );
    }

    #[test]
    fn options_end_at_a_file_name_or_a_double_dash() {
        // fileの名前の後ろの語は、`-`で始まってもfileの名前になる。
        let words: [&[u8]; 3] = [b"-l", b"FILE.TXT", b"-w"];
        assert_eq!(parse_options(&words), Ok(options(true, false, false, 1)));
        // `--`の後ろの語と、`-`だけの語はfileの名前である。
        let words: [&[u8]; 3] = [b"-c", b"--", b"-l"];
        assert_eq!(parse_options(&words), Ok(options(false, false, true, 2)));
        assert_eq!(parse_options(&[b"--"]), Ok(options(true, true, true, 1)));
        assert_eq!(parse_options(&[b"-"]), Ok(options(true, true, true, 0)));
    }

    #[test]
    fn options_reject_an_unknown_flag() {
        for word in [&b"-x"[..], b"-lx", b"-L", b"--lines", b"-n"] {
            assert_eq!(parse_options(&[word]), Err(Usage), "{word:?}");
        }
        // 読めない語があれば、後ろのfileの名前に関係なく拒む。
        let words: [&[u8]; 2] = [b"-x", b"FILE.TXT"];
        assert_eq!(parse_options(&words), Err(Usage));
    }

    #[test]
    fn selected_counts_keep_their_order_and_single_spaces() {
        let mut counts = Counts::default();
        counts.begin_input();
        counts.feed(b"hello from virtio\n");
        let text = |lines, words, bytes| {
            alloc::format!("{}", counts.selected(&options(lines, words, bytes, 0)))
        };
        assert_eq!(text(true, true, true), "1 3 18");
        assert_eq!(text(true, false, false), "1");
        assert_eq!(text(false, true, false), "3");
        assert_eq!(text(false, false, true), "18");
        assert_eq!(text(true, false, true), "1 18");
        assert_eq!(text(false, true, true), "3 18");
        assert_eq!(text(true, true, false), "1 3");
    }
}
