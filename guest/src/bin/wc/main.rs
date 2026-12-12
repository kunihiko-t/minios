//! user shellの`wc`（`BIN/WC.ELF`）。
//!
//! `wc [-l] [-w] [-c] [file...]`で、stdin（file引数があればその全fileの合計）の
//! 行数、単語数、byte数を`<lines> <words> <bytes>\n`の1行でstdoutへ書き、
//! 0で終了する。`-l`、`-w`、`-c`を付けると、そのうち選んだ数だけを同じ順に
//! 空白1個で区切って書く。単語は空白、tab、改行、復帰で区切り、fileの境界も
//! またがない（合計はfileごとの数の和）。開けないfileは1で終了し、引数が
//! 読めなければ使い方を出して2で終了する。引数の読み方と数え方は`count.rs`に
//! ある。

#![no_std]
#![no_main]

mod count;

use count::{Counts, Usage, parse_options};
use minios_abi::syscall::{SPAWN_MAX_ARGC, STDIN};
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
    let mut words: [&[u8]; SPAWN_MAX_ARGC] = [&[]; SPAWN_MAX_ARGC];
    let mut len = 0;
    for word in args.skip(1) {
        words[len] = word;
        len += 1;
    }
    let options = match parse_options(&words[..len]) {
        Ok(options) => options,
        Err(Usage) => {
            eprintln!("usage: wc [-l] [-w] [-c] [file...]");
            return 2;
        }
    };
    let mut counts = Counts::default();
    let files = &words[options.first_file..len];
    for &path in files {
        match File::open(path) {
            Ok(file) => add(&mut counts, file.as_raw_fd()).unwrap(),
            Err(Errno(errno)) => {
                let name = core::str::from_utf8(path).unwrap_or("?");
                eprintln!("wc: {name}: cannot open (errno {errno})");
                return 1;
            }
        }
    }
    if files.is_empty() {
        add(&mut counts, STDIN).unwrap();
    }
    println!("{}", counts.selected(&options));
    0
}
