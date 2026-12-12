//! user shellの`sort`（`BIN/SORT.ELF`）。
//!
//! `sort [-r] [-u] [file...]`で、全fileの行をつないでbyte順に並べ、stdoutへ
//! 書く。file引数がなければstdinを読む。`-r`は逆順に並べ、`-u`は同じ行を
//! 1行にまとめる。改行で終わらないfileの最終行も1行と数え、改行を付けて出す。
//! 並べるには全ての行が要るため、入力の合計は64 KiBまでに限る。超える入力と
//! 開けないfileは、何も出さずにstderrへ1行出して2で終了する。引数が読めな
//! ければ使い方を出して2で終了する。
//! 引数の読み方と行の並べ方は`lines.rs`にある。

#![no_std]
#![no_main]

extern crate alloc;

mod lines;

use lines::{INPUT_MAX, Input, TooLong, Usage};
use minios_abi::syscall::{SPAWN_MAX_ARGC, STDIN};
use minios_guest::{Args, Errno, eprintln, fs::File, heap::SbrkAllocator, io};

#[global_allocator]
static ALLOC: SbrkAllocator = SbrkAllocator::new();

const CHUNK_LEN: usize = 512;

/// `fd`をEOFまで読んで`input`へ足す。合計が上限を超えたら、そこで読むのをやめる。
fn read_into(input: &mut Input, fd: usize) -> Result<(), TooLong> {
    let mut chunk = [0u8; CHUNK_LEN];
    loop {
        let read = io::read(fd, &mut chunk).unwrap();
        if read == 0 {
            return input.end_input();
        }
        input.push(&chunk[..read])?;
    }
}

fn too_long() -> i32 {
    eprintln!("sort: input exceeds {INPUT_MAX} bytes");
    2
}

minios_guest::entry!(main);

fn main(args: Args) -> i32 {
    let mut words: [&[u8]; SPAWN_MAX_ARGC] = [&[]; SPAWN_MAX_ARGC];
    let mut count = 0;
    for word in args.skip(1) {
        words[count] = word;
        count += 1;
    }
    let options = match lines::parse_options(&words[..count]) {
        Ok(options) => options,
        Err(Usage) => {
            eprintln!("usage: sort [-r] [-u] [file...]");
            return 2;
        }
    };
    let mut input = Input::new();
    let files = &words[options.first_file..count];
    if files.is_empty() && read_into(&mut input, STDIN).is_err() {
        return too_long();
    }
    for &path in files {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(Errno(errno)) => {
                let name = core::str::from_utf8(path).unwrap_or("?");
                eprintln!("sort: {name}: cannot open (errno {errno})");
                return 2;
            }
        };
        if read_into(&mut input, file.as_raw_fd()).is_err() {
            return too_long();
        }
    }
    let sorted = input.sorted(options.reverse, options.unique);
    if !sorted.is_empty() {
        io::write_stdout(&sorted).unwrap();
    }
    0
}
