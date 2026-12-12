//! `sort`の引数の読み方と、行の集め方と並べ方。
//!
//! coreとallocだけに依存し、`guest/src/lib.rs`がtest時だけ取り込んで、host上の
//! `cargo test -p minios-guest --lib`で検査する。

use alloc::vec::Vec;

/// 並べる入力の合計の上限（byte）。改行で終わらない最終行へ足す改行も数える。
pub const INPUT_MAX: usize = 64 * 1024;

/// 引数の読み方の誤り。`sort`は使い方を出して2で終了する。
#[derive(Debug, PartialEq, Eq)]
pub struct Usage;

/// 入力の合計が[`INPUT_MAX`]を超えた。
#[derive(Debug, PartialEq, Eq)]
pub struct TooLong;

/// 読んだ引数。
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    /// `-r`。大きい順に並べる。
    pub reverse: bool,
    /// `-u`。同じ行を1行にまとめる。
    pub unique: bool,
    /// argv[1..]のうち、fileの名前が始まる位置。
    pub first_file: usize,
}

/// argv[1..]の先頭の`-r`と`-u`を読む。`-ru`のように1語へまとめてもよい。
/// `--`は引数の終わりを示し、後ろの語は`-`で始まってもfileの名前になる。
/// `-`だけの語もfileの名前である。
pub fn parse_options(words: &[&[u8]]) -> Result<Options, Usage> {
    let mut options = Options {
        reverse: false,
        unique: false,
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
                        b'r' => options.reverse = true,
                        b'u' => options.unique = true,
                        _ => return Err(Usage),
                    }
                }
            }
            _ => break,
        }
        options.first_file += 1;
    }
    Ok(options)
}

/// 全ての入力をつないで貯める。
///
/// 並べるには全ての行が要るため、入力は[`INPUT_MAX`]まで全部を持つ。
/// 入力ごとに、改行で終わらない最終行へ改行を足し、次の入力の先頭の行と
/// つながらないようにする。
#[derive(Debug, Default)]
pub struct Input {
    bytes: Vec<u8>,
}

impl Input {
    pub fn new() -> Self {
        Self::default()
    }

    /// 今の入力の続きの`bytes`を足す。合計が[`INPUT_MAX`]を超えるなら足さずに
    /// `TooLong`を返す。
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), TooLong> {
        if bytes.len() > INPUT_MAX - self.bytes.len() {
            return Err(TooLong);
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    /// 今の入力を終える。最終行が改行で終わらなければ改行を足す。
    pub fn end_input(&mut self) -> Result<(), TooLong> {
        match self.bytes.last() {
            Some(&byte) if byte != b'\n' => self.push(b"\n"),
            _ => Ok(()),
        }
    }

    /// 貯めた行をbyte順（`reverse`なら逆順）に並べ、各行に改行を付けてつなぐ。
    /// `unique`なら、並べた後に隣り合う同じ行を1行にまとめる。
    /// 行は改行を除いた中身で比べるため、`a`は`a b`より前に来る。
    pub fn sorted(&self, reverse: bool, unique: bool) -> Vec<u8> {
        if self.bytes.is_empty() {
            return Vec::new();
        }
        let body = self.bytes.strip_suffix(b"\n").unwrap_or(&self.bytes);
        let mut lines: Vec<&[u8]> = body.split(|&byte| byte == b'\n').collect();
        if reverse {
            lines.sort_unstable_by(|a, b| b.cmp(a));
        } else {
            lines.sort_unstable();
        }
        if unique {
            lines.dedup();
        }
        let mut sorted = Vec::with_capacity(self.bytes.len() + 1);
        for line in lines {
            sorted.extend_from_slice(line);
            sorted.push(b'\n');
        }
        sorted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(words: &[&[u8]]) -> Result<Options, Usage> {
        parse_options(words)
    }

    /// 入力を1つずつ`push`と`end_input`で足して並べる。
    fn sort_inputs(inputs: &[&[u8]], reverse: bool, unique: bool) -> Vec<u8> {
        let mut input = Input::new();
        for bytes in inputs {
            input.push(bytes).unwrap();
            input.end_input().unwrap();
        }
        input.sorted(reverse, unique)
    }

    #[test]
    fn options_take_r_and_u_alone_or_together() {
        let plain = Options {
            reverse: false,
            unique: false,
            first_file: 0,
        };
        assert_eq!(options(&[]), Ok(plain));
        assert_eq!(
            options(&[b"-r", b"a.txt"]),
            Ok(Options {
                reverse: true,
                unique: false,
                first_file: 1
            })
        );
        let together: [&[&[u8]]; 3] = [&[b"-u", b"-r"], &[b"-ru"], &[b"-ur"]];
        for words in together {
            assert_eq!(
                options(words),
                Ok(Options {
                    reverse: true,
                    unique: true,
                    first_file: words.len()
                }),
                "{words:?}"
            );
        }
        assert_eq!(
            options(&[b"-u", b"-u", b"x"]),
            Ok(Options {
                reverse: false,
                unique: true,
                first_file: 2
            })
        );
    }

    #[test]
    fn options_end_at_double_dash_or_the_first_file() {
        // `--`の後ろの語と、fileの名前の後ろの語は、`-`で始まってもfileになる。
        assert_eq!(
            options(&[b"--", b"-r"]),
            Ok(Options {
                reverse: false,
                unique: false,
                first_file: 1
            })
        );
        assert_eq!(
            options(&[b"a.txt", b"-r"]),
            Ok(Options {
                reverse: false,
                unique: false,
                first_file: 0
            })
        );
        // `-`だけの語はfileの名前として残る。
        assert_eq!(
            options(&[b"-", b"-r"]),
            Ok(Options {
                reverse: false,
                unique: false,
                first_file: 0
            })
        );
    }

    #[test]
    fn options_reject_unknown_flags() {
        for word in [&b"-x"[..], b"-rx", b"-n", b"--reverse"] {
            assert_eq!(options(&[word]), Err(Usage), "{word:?}");
        }
    }

    #[test]
    fn lines_are_sorted_bytewise_and_reversed() {
        let input: &[u8] = b"pear\napple\nBanana\n\nbanana\n";
        assert_eq!(
            sort_inputs(&[input], false, false),
            b"\nBanana\napple\nbanana\npear\n"
        );
        assert_eq!(
            sort_inputs(&[input], true, false),
            b"pear\nbanana\napple\nBanana\n\n"
        );
    }

    #[test]
    fn a_line_sorts_before_a_longer_line_it_starts() {
        // 改行も含めて比べると`a\x01`が`a`より前に来てしまう。
        assert_eq!(sort_inputs(&[b"a\x01\na\n"], false, false), b"a\na\x01\n");
        assert_eq!(sort_inputs(&[b"a b\na\n"], false, false), b"a\na b\n");
        assert_eq!(sort_inputs(&[b"a\na b\n"], true, false), b"a b\na\n");
    }

    #[test]
    fn unique_keeps_one_of_each_line() {
        let input: &[u8] = b"b\na\nb\n\na\n\n";
        assert_eq!(sort_inputs(&[input], false, true), b"\na\nb\n");
        assert_eq!(sort_inputs(&[input], true, true), b"b\na\n\n");
        assert_eq!(sort_inputs(&[input], false, false), b"\n\na\na\nb\nb\n");
    }

    #[test]
    fn each_input_ends_its_last_line() {
        // 改行で終わらない最終行は、次の入力の先頭の行とつながらない。
        assert_eq!(
            sort_inputs(&[b"b\nd", b"c\na"], false, false),
            b"a\nb\nc\nd\n"
        );
        // 改行で終わる入力と空の入力には何も足さない。
        assert_eq!(sort_inputs(&[b"b\n", b"", b"a\n"], false, false), b"a\nb\n");
        // readの区切りは行の区切りではない。
        let mut input = Input::new();
        for part in [&b"li"[..], b"ne b\nline", b" a"] {
            input.push(part).unwrap();
        }
        input.end_input().unwrap();
        assert_eq!(input.sorted(false, false), b"line a\nline b\n");
    }

    #[test]
    fn empty_input_and_empty_lines() {
        assert_eq!(sort_inputs(&[], false, false), b"");
        assert_eq!(sort_inputs(&[b""], true, true), b"");
        assert_eq!(sort_inputs(&[b"\n"], false, false), b"\n");
        assert_eq!(sort_inputs(&[b"\n\n"], false, true), b"\n");
    }

    #[test]
    fn input_stops_at_the_limit() {
        let mut input = Input::new();
        let line = [b'x'; 1023];
        for _ in 0..63 {
            input.push(&line).unwrap();
            input.push(b"\n").unwrap();
        }
        // 上限ちょうどまでは足せる。改行で終わっているため`end_input`も足さない。
        let rest = INPUT_MAX - 63 * 1024;
        let mut last = alloc::vec![b'y'; rest - 1];
        last.push(b'\n');
        input.push(&last).unwrap();
        input.end_input().unwrap();
        assert_eq!(input.push(b"z"), Err(TooLong));
        let sorted = input.sorted(false, true);
        assert_eq!(sorted.len(), 1024 + rest);

        // 上限ちょうどの入力が改行で終わらなければ、足す改行が上限を超える。
        let mut input = Input::new();
        input.push(&alloc::vec![b'a'; INPUT_MAX]).unwrap();
        assert_eq!(input.end_input(), Err(TooLong));
        // 超えるpushは何も足さない。
        let mut input = Input::new();
        input.push(b"kept\n").unwrap();
        assert_eq!(input.push(&alloc::vec![b'b'; INPUT_MAX]), Err(TooLong));
        input.end_input().unwrap();
        assert_eq!(input.sorted(false, false), b"kept\n");
    }
}
