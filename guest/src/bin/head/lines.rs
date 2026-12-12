//! `head`の引数の読み方と、先頭の行の切り出し方。
//!
//! coreだけに依存し、`guest/src/lib.rs`がtest時だけ取り込んで、host上の
//! `cargo test -p minios-guest --lib`で検査する。

/// `-n`が無いときに出す行数。
pub const DEFAULT_LINES: usize = 10;

/// 入力の先頭から決まった行数だけを切り出す。readの区切りに関係なく、
/// 前のreadで途中まで来た行の続きも同じ行として数える。
#[derive(Debug)]
pub struct Head {
    /// まだ出してよい行数。0になったら、残りの入力は読まなくてよい。
    remaining: usize,
}

impl Head {
    /// 先頭`limit`行を切り出す。
    pub fn new(limit: usize) -> Self {
        Self { remaining: limit }
    }

    /// まだ行を出すか。偽なら、呼び出し側は入力を読むのをやめてよい。
    pub fn wants_more(&self) -> bool {
        self.remaining > 0
    }

    /// 入力の続きの`bytes`のうち、出す先頭部分の長さを返す。
    /// 最後の行は改行まで含め、その後ろは含めない。改行で終わらない最終行は
    /// 入力の末尾まで出す。
    pub fn take(&mut self, bytes: &[u8]) -> usize {
        if self.remaining == 0 {
            return 0;
        }
        for (index, &byte) in bytes.iter().enumerate() {
            if byte == b'\n' {
                self.remaining -= 1;
                if self.remaining == 0 {
                    return index + 1;
                }
            }
        }
        bytes.len()
    }
}

/// 引数の読み方の誤り。`head`は使い方を出して2で終了する。
#[derive(Debug, PartialEq, Eq)]
pub struct Usage;

/// argv[1..]の先頭の`-n <lines>`を読み、行数と残りの引数の位置を返す。
/// 行数は10進数の非負整数で、`-n`が無ければ[`DEFAULT_LINES`]である。
/// `-n`以外の語はfileの名前として残す。
pub fn parse_options(words: &[&[u8]]) -> Result<(usize, usize), Usage> {
    match words {
        [flag, count, ..] if *flag == b"-n" => Ok((parse_count(count).ok_or(Usage)?, 2)),
        [flag] if *flag == b"-n" => Err(Usage),
        _ => Ok((DEFAULT_LINES, 0)),
    }
}

fn parse_count(text: &[u8]) -> Option<usize> {
    if text.is_empty() {
        return None;
    }
    text.iter().try_fold(0usize, |value, &byte| {
        if !byte.is_ascii_digit() {
            return None;
        }
        value.checked_mul(10)?.checked_add(usize::from(byte - b'0'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `bytes`を`chunk` byteずつのreadとして与え、出す部分をつなげて返す。
    fn head_of(limit: usize, bytes: &[u8], chunk: usize) -> Vec<u8> {
        let mut head = Head::new(limit);
        let mut out = Vec::new();
        for piece in bytes.chunks(chunk) {
            if !head.wants_more() {
                break;
            }
            let take = head.take(piece);
            out.extend_from_slice(&piece[..take]);
        }
        out
    }

    #[test]
    fn keeps_the_first_lines_through_their_newline() {
        let input = b"one\ntwo\nthree\n";
        assert_eq!(head_of(2, input, input.len()), b"one\ntwo\n");
        assert_eq!(head_of(3, input, input.len()), input);
        assert_eq!(head_of(10, input, input.len()), input);
    }

    // readの区切りで行の数え直しが起きないこと。2回のreadにまたがる行も1行と数える。
    #[test]
    fn counts_lines_the_same_for_every_read_split() {
        let input = b"alpha\nbeta\ngamma\ndelta\n";
        for chunk in 1..=input.len() {
            assert_eq!(head_of(2, input, chunk), b"alpha\nbeta\n", "chunk {chunk}");
            assert_eq!(head_of(4, input, chunk), input, "chunk {chunk}");
        }
    }

    #[test]
    fn stops_wanting_input_after_the_last_line() {
        let mut head = Head::new(1);
        assert!(head.wants_more());
        assert_eq!(head.take(b"first\nsecond\n"), 6);
        assert!(!head.wants_more());
        assert_eq!(head.take(b"third\n"), 0);
    }

    #[test]
    fn a_zero_limit_takes_nothing() {
        let mut head = Head::new(0);
        assert!(!head.wants_more());
        assert_eq!(head.take(b"line\n"), 0);
    }

    #[test]
    fn a_last_line_without_newline_is_kept_whole() {
        assert_eq!(head_of(5, b"a\nb", 2), b"a\nb");
    }

    #[test]
    fn options_take_an_optional_line_count() {
        let words: [&[u8]; 3] = [b"-n", b"3", b"FILE.TXT"];
        assert_eq!(parse_options(&words), Ok((3, 2)));
        assert_eq!(parse_options(&words[2..]), Ok((DEFAULT_LINES, 0)));
        assert_eq!(parse_options(&[]), Ok((DEFAULT_LINES, 0)));
        assert_eq!(parse_options(&[b"-n", b"0"]), Ok((0, 2)));
    }

    #[test]
    fn options_reject_a_missing_or_malformed_count() {
        assert_eq!(parse_options(&[b"-n"]), Err(Usage));
        for count in [&b""[..], b"x", b"-1", b"1x", b"99999999999999999999999"] {
            assert_eq!(parse_options(&[b"-n", count]), Err(Usage), "{count:?}");
        }
    }
}
