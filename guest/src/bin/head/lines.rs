//! `head`の先頭の行の切り出し方。引数の読み方は`tail`と共有する`options.rs`にある。
//!
//! coreだけに依存し、`guest/src/lib.rs`がtest時だけ取り込んで、host上の
//! `cargo test -p minios-guest --lib`で検査する。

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
}
