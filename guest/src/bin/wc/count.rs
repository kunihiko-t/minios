//! `wc`の数え方。
//!
//! coreだけに依存し、`guest/src/lib.rs`がtest時だけ取り込んで、host上の
//! `cargo test -p minios-guest --lib`で検査する。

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
}
