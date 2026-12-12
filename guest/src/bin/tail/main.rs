//! user shellの`tail`（`BIN/TAIL.ELF`）。
//!
//! `tail [-n lines] [file...]`で、各fileの最後の`lines`行（既定は10行）を
//! stdoutへ書く。file引数がなければstdinを読む。fileが2個以上なら、`head`と
//! 同じく各fileの前に`==> 名前 <==`の見出しを付け、2個目からは見出しの前に
//! 空行を置く。最後の行は入力を読み終えるまで決まらないため、`head`と違って
//! 入力をEOFまで読み、読みながら最後の`lines`行より前を捨てる。
//! 最後の`lines`行の合計が64 KiBを超えるfileと開けないfileは、stderrへ1行
//! 出して次へ進み、最後に1で終了する。引数が読めなければ使い方を出して2で
//! 終了する。
//! 引数の読み方は`head`と共有する`options.rs`に、行の残し方は`lines.rs`にある。

#![no_std]
#![no_main]

extern crate alloc;

mod lines;
#[path = "../head/options.rs"]
mod options;

use lines::{KEPT_MAX, Tail, TooLong};
use minios_abi::syscall::{SPAWN_MAX_ARGC, STDIN};
use minios_guest::{Args, Errno, eprintln, fs::File, heap::SbrkAllocator, io, println};
use options::Usage;

#[global_allocator]
static ALLOC: SbrkAllocator = SbrkAllocator::new();

const CHUNK_LEN: usize = 512;

/// `fd`をEOFまで読み、最後の`limit`行を残した[`Tail`]を返す。
fn read_tail(fd: usize, limit: usize) -> Tail {
    let mut tail = Tail::new(limit);
    let mut chunk = [0u8; CHUNK_LEN];
    loop {
        let read = io::read(fd, &mut chunk).unwrap();
        if read == 0 {
            return tail;
        }
        tail.push(&chunk[..read]);
    }
}

/// 残した行をstdoutへ書く。何も残っていなければ書かない。
fn write_lines(lines: &[u8]) {
    if !lines.is_empty() {
        io::write_stdout(lines).unwrap();
    }
}

minios_guest::entry!(main);

fn main(args: Args) -> i32 {
    let mut words: [&[u8]; SPAWN_MAX_ARGC] = [&[]; SPAWN_MAX_ARGC];
    let mut count = 0;
    for word in args.skip(1) {
        words[count] = word;
        count += 1;
    }
    let (limit, first_file) = match options::parse_options(&words[..count]) {
        Ok(parsed) => parsed,
        Err(Usage) => {
            eprintln!("usage: tail [-n lines] [file...]");
            return 2;
        }
    };
    let files = &words[first_file..count];
    if files.is_empty() {
        return match read_tail(STDIN, limit).lines() {
            Ok(lines) => {
                write_lines(lines);
                0
            }
            Err(TooLong) => {
                eprintln!("tail: last lines exceed {KEPT_MAX} bytes");
                1
            }
        };
    }
    let mut code = 0;
    let mut headed = false;
    for &path in files {
        let name = core::str::from_utf8(path).unwrap_or("?");
        let file = match File::open(path) {
            Ok(file) => file,
            Err(Errno(errno)) => {
                eprintln!("tail: {name}: cannot open (errno {errno})");
                code = 1;
                continue;
            }
        };
        let tail = read_tail(file.as_raw_fd(), limit);
        match tail.lines() {
            Ok(lines) => {
                if files.len() > 1 {
                    let gap = if headed { "\n" } else { "" };
                    println!("{gap}==> {name} <==");
                    headed = true;
                }
                write_lines(lines);
            }
            Err(TooLong) => {
                eprintln!("tail: {name}: last lines exceed {KEPT_MAX} bytes");
                code = 1;
            }
        }
    }
    code
}
