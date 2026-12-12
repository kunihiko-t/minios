//! `head`と`tail`が共有する引数の読み方。
//!
//! `tail`のbinは`#[path]`でこのfileを読み込む。coreだけに依存し、
//! `guest/src/lib.rs`がtest時だけ取り込んで、host上の
//! `cargo test -p minios-guest --lib`で検査する。

/// `-n`が無いときに出す行数。
pub const DEFAULT_LINES: usize = 10;

/// 引数の読み方の誤り。`head`と`tail`は使い方を出して2で終了する。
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

    #[test]
    fn options_take_an_optional_line_count() {
        let words: [&[u8]; 3] = [b"-n", b"3", b"FILE.TXT"];
        assert_eq!(parse_options(&words), Ok((3, 2)));
        assert_eq!(parse_options(&words[2..]), Ok((DEFAULT_LINES, 0)));
        assert_eq!(parse_options(&[]), Ok((DEFAULT_LINES, 0)));
        assert_eq!(parse_options(&[b"-n", b"0"]), Ok((0, 2)));
    }

    // Catches any first word being read as `-n`: with two or more file
    // names and no flag, every word stays a file name, even one that looks
    // like a count.
    #[test]
    fn several_file_names_without_a_flag_keep_the_default_count() {
        assert_eq!(parse_options(&[b"A.TXT", b"B.TXT"]), Ok((DEFAULT_LINES, 0)));
        assert_eq!(parse_options(&[b"A.TXT", b"3"]), Ok((DEFAULT_LINES, 0)));
    }

    #[test]
    fn options_reject_a_missing_or_malformed_count() {
        assert_eq!(parse_options(&[b"-n"]), Err(Usage));
        for count in [&b""[..], b"x", b"-1", b"1x", b"99999999999999999999999"] {
            assert_eq!(parse_options(&[b"-n", count]), Err(Usage), "{count:?}");
        }
    }
}
