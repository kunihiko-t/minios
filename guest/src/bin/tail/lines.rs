//! `tail`の末尾の行の残し方。引数の読み方は`head`と共有する`options.rs`にある。
//!
//! coreとallocだけに依存し、`guest/src/lib.rs`がtest時だけ取り込んで、host上の
//! `cargo test -p minios-guest --lib`で検査する。

use alloc::vec::Vec;

/// 残す行の合計の上限（byte）。最後の行の合計がこれより長い入力は出さない。
pub const KEPT_MAX: usize = 64 * 1024;

/// 最後の行の合計が[`KEPT_MAX`]を超えた。
#[derive(Debug, PartialEq, Eq)]
pub struct TooLong;

/// 入力の最後の決まった行数だけを残す。
///
/// 最後の行は入力の終わりまで決まらないため、入力の続きを受け取るたびに、
/// その時点の最後の`limit`行より前を捨てる。readの区切りに関係なく、前の
/// readで途中まで来た行の続きも同じ行として数える。
#[derive(Debug)]
pub struct Tail {
    limit: usize,
    kept: Vec<u8>,
    /// 残りが[`KEPT_MAX`]を超えたため、最後の`limit`行の先頭を捨てた。
    cut: bool,
}

impl Tail {
    /// 最後の`limit`行を残す。
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            kept: Vec::new(),
            cut: false,
        }
    }

    /// 入力の続きの`bytes`を足し、最後の`limit`行より前を捨てる。
    ///
    /// 残りが[`KEPT_MAX`]を超えたら超えた分を先頭から捨て、最後の`limit`行が
    /// 欠けたことを覚えておく。後の入力で欠けた行が最後の`limit`行から外れれば、
    /// 残りは再び最後の`limit`行そのものに戻る。
    pub fn push(&mut self, bytes: &[u8]) {
        self.kept.extend_from_slice(bytes);
        let start = last_lines_start(&self.kept, self.limit);
        if start > 0 {
            // 最後の`limit`行の前の改行が残りの中にあるので、欠けた先頭はもう要らない。
            self.cut = false;
            self.kept.drain(..start);
        }
        if self.kept.len() > KEPT_MAX {
            self.kept.drain(..self.kept.len() - KEPT_MAX);
            self.cut = true;
        }
    }

    /// これまでの入力の最後の`limit`行。改行で終わらない最終行もそのまま含む。
    /// 合計が[`KEPT_MAX`]を超えて先頭が欠けていれば`TooLong`を返す。
    pub fn lines(&self) -> Result<&[u8], TooLong> {
        if self.cut {
            return Err(TooLong);
        }
        Ok(&self.kept)
    }
}

/// `bytes`の最後の`limit`行が始まる位置。行が`limit`行に満たなければ0を返す。
/// 改行で終わらない最終行も1行と数えるため、末尾の改行は最後の行の一部であり、
/// 行の区切りには数えない。
fn last_lines_start(bytes: &[u8], limit: usize) -> usize {
    if limit == 0 {
        return bytes.len();
    }
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let mut seen = 0;
    for (index, &byte) in body.iter().enumerate().rev() {
        if byte == b'\n' {
            seen += 1;
            if seen == limit {
                return index + 1;
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `bytes`を`chunk` byteずつのreadとして与え、残った行を返す。
    fn try_tail(limit: usize, bytes: &[u8], chunk: usize) -> Result<Vec<u8>, TooLong> {
        let mut tail = Tail::new(limit);
        for piece in bytes.chunks(chunk) {
            tail.push(piece);
        }
        tail.lines().map(<[u8]>::to_vec)
    }

    fn tail_of(limit: usize, bytes: &[u8], chunk: usize) -> Vec<u8> {
        try_tail(limit, bytes, chunk).unwrap()
    }

    #[test]
    fn keeps_the_last_lines_through_their_newline() {
        let input = b"one\ntwo\nthree\n";
        assert_eq!(tail_of(2, input, input.len()), b"two\nthree\n");
        assert_eq!(tail_of(3, input, input.len()), input);
        assert_eq!(tail_of(10, input, input.len()), input);
    }

    // readの区切りで行の数え直しが起きないこと。2回のreadにまたがる行も1行と数える。
    #[test]
    fn counts_lines_the_same_for_every_read_split() {
        let input = b"alpha\nbeta\ngamma\ndelta\n";
        for chunk in 1..=input.len() {
            assert_eq!(tail_of(2, input, chunk), b"gamma\ndelta\n", "chunk {chunk}");
            assert_eq!(tail_of(4, input, chunk), input, "chunk {chunk}");
        }
    }

    // 改行で終わらない最終行も1行と数え、空の行も1行と数える。
    #[test]
    fn a_last_line_without_newline_and_empty_lines_count_as_lines() {
        assert_eq!(tail_of(1, b"a\nb", 1), b"b");
        assert_eq!(tail_of(2, b"a\nb", 1), b"a\nb");
        assert_eq!(tail_of(2, b"a\n\n\n", 1), b"\n\n");
        assert_eq!(tail_of(1, b"\n", 1), b"\n");
    }

    #[test]
    fn a_zero_limit_keeps_nothing() {
        assert!(tail_of(0, b"line\nlast", 3).is_empty());
        assert!(tail_of(3, b"", 1).is_empty());
    }

    // 捨てた行の分は残らないので、長い入力でも残す量は最後の行と1回のreadの分に収まる。
    #[test]
    fn earlier_lines_are_dropped_as_input_arrives() {
        let mut tail = Tail::new(1);
        for _ in 0..(2 * KEPT_MAX) {
            tail.push(b"x\n");
        }
        assert_eq!(tail.lines(), Ok(&b"x\n"[..]));
    }

    /// `parts`をつないだ入力。
    fn joined(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    // 合計が上限ちょうどの最後の行は出し、1 byteでも超えれば出さない。
    #[test]
    fn last_lines_longer_than_the_limit_are_refused() {
        let at_limit = joined(&[&[b'x'; KEPT_MAX - 1], b"\n"]);
        let over_limit = joined(&[&[b'x'; KEPT_MAX], b"\n"]);
        let two_over = joined(&[b"a\n", &[b'x'; KEPT_MAX], b"\nb\n"]);
        for chunk in [512, 4096, KEPT_MAX + 4] {
            assert_eq!(tail_of(1, &at_limit, chunk), at_limit, "chunk {chunk}");
            assert_eq!(
                try_tail(1, &over_limit, chunk),
                Err(TooLong),
                "chunk {chunk}"
            );
            assert_eq!(
                try_tail(1, &over_limit[..KEPT_MAX + 1], chunk),
                Err(TooLong)
            );
            assert_eq!(try_tail(2, &two_over, chunk), Err(TooLong), "chunk {chunk}");
        }
    }

    // Catches the limit drifting from the 64 KiB the README promises: a last
    // line of 65,536 bytes with its newline is printed, one byte more is not.
    #[test]
    fn the_kept_limit_is_the_documented_64_kib() {
        let at_limit = joined(&[&[b'x'; 65_535], b"\n"]);
        let over_limit = joined(&[&[b'x'; 65_536], b"\n"]);
        assert_eq!(tail_of(1, &at_limit, 4096), at_limit);
        assert_eq!(try_tail(1, &over_limit, 4096), Err(TooLong));
    }

    // Catches the overflow trim keeping more than the limit, or an empty read
    // forgetting that the last lines were cut: the kept bytes never exceed the
    // limit, and only a later newline can clear the cut.
    #[test]
    fn overflow_keeps_at_most_the_limit_until_a_newline_clears_it() {
        let mut tail = Tail::new(2);
        for _ in 0..3 {
            tail.push(&[b'x'; KEPT_MAX + 4]);
            assert_eq!(tail.kept.len(), KEPT_MAX);
        }
        // 空のreadでは、欠けたことを忘れない。
        tail.push(b"");
        assert_eq!(tail.lines(), Err(TooLong));
        tail.push(b"\na\nb\n");
        assert_eq!(tail.lines(), Ok(&b"a\nb\n"[..]));
    }

    // 上限を超えた行も、後の行が来て最後の行から外れれば出力に影響しない。
    #[test]
    fn a_long_line_before_the_last_lines_does_not_matter() {
        let one = joined(&[&[b'x'; KEPT_MAX + 1], b"\nshort\n"]);
        let two = joined(&[b"a\n", &[b'x'; 2 * KEPT_MAX], b"\nb\nc"]);
        for chunk in [512, 4096, 2 * KEPT_MAX + 8] {
            assert_eq!(tail_of(1, &one, chunk), b"short\n", "chunk {chunk}");
            assert_eq!(tail_of(2, &two, chunk), b"b\nc", "chunk {chunk}");
        }
    }
}
