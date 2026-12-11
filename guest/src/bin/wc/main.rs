//! user shellの`wc`（`BIN/WC.ELF`）。
//!
//! stdin（file引数があればその全fileの合計）の行数、単語数、byte数を
//! `<lines> <words> <bytes>\n`の1行でstdoutへ書き、0で終了する。
//! 単語は空白、tab、改行、復帰で区切り、fileの境界もまたがない（合計は
//! fileごとの数の和）。数え方は`count.rs`にある。開けないfileは1で終了する。

#![no_std]
#![no_main]

mod count;

use count::Counts;
use minios_abi::syscall::STDIN;
use minios_guest::{Args, Errno, eprintln, fs::File, io, println};

const CHUNK_LEN: usize = 512;

/// `fd`をEOFまで読み、1入力として`counts`へ足す。
fn add(counts: &mut Counts, fd: usize) -> Result<(), Errno> {
    counts.begin_input();
    let mut chunk = [0u8; CHUNK_LEN];
    loop {
        let read = io::read(fd, &mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        counts.feed(&chunk[..read]);
    }
}

minios_guest::entry!(main);

fn main(args: Args) -> i32 {
    let mut counts = Counts::default();
    let mut files = 0;
    for path in args.skip(1) {
        files += 1;
        match File::open(path) {
            Ok(file) => add(&mut counts, file.as_raw_fd()).unwrap(),
            Err(Errno(errno)) => {
                let name = core::str::from_utf8(path).unwrap_or("?");
                eprintln!("wc: {name}: cannot open (errno {errno})");
                return 1;
            }
        }
    }
    if files == 0 {
        add(&mut counts, STDIN).unwrap();
    }
    println!("{} {} {}", counts.lines, counts.words, counts.bytes);
    0
}
