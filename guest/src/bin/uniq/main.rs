//! user shellの`uniq`（`BIN/UNIQ.ELF`）。
//!
//! `uniq [-c] [file]`で、file（なければstdin）の続く同じ行を1行にまとめて
//! stdoutへ書く。`-c`は各行の前に、続いた回数を7桁の右寄せと空白1個で付ける。
//! 間に別の行があれば同じ行もまとめないため、全体で数えるには`sort`の後に
//! 置く。改行で終わらない最終行も1行と数え、改行を付けて出す。出力は
//! 4 KiB溜まるごとと入力の終わりにまとめて書く。1行は64 KiBまでで、超える行
//! があれば、それまでにまとめた行を書いてからstderrへ1行出して1で終了する。
//! 開けないfileも1で終了し、引数が読めなければ使い方を出して2で終了する。
//! 引数の読み方と行のまとめ方は`lines.rs`にある。

#![no_std]
#![no_main]

extern crate alloc;

mod lines;

use lines::{LINE_MAX, TooLong, Uniq, Usage};
use minios_abi::syscall::{MAX_WRITE_LEN, SPAWN_MAX_ARGC, STDIN};
use minios_guest::{Args, Errno, eprintln, fs::File, heap::SbrkAllocator, io};

#[global_allocator]
static ALLOC: SbrkAllocator = SbrkAllocator::new();

const CHUNK_LEN: usize = 512;

/// 溜まった出力をstdoutへ書いて捨てる。
fn write_pending(uniq: &mut Uniq) {
    if !uniq.output().is_empty() {
        io::write_stdout(uniq.output()).unwrap();
        uniq.clear_output();
    }
}

/// `fd`をEOFまで読んで、まとめた行を書く。長すぎる行があればそこで読むのを
/// やめ、それまでにまとめた行を書いてから`Err`を返す。
fn run(uniq: &mut Uniq, fd: usize) -> Result<(), TooLong> {
    let mut chunk = [0u8; CHUNK_LEN];
    let result = loop {
        let read = io::read(fd, &mut chunk).unwrap();
        if read == 0 {
            break Ok(());
        }
        if let Err(error) = uniq.push(&chunk[..read]) {
            break Err(error);
        }
        if uniq.output().len() >= MAX_WRITE_LEN {
            write_pending(uniq);
        }
    };
    uniq.finish();
    write_pending(uniq);
    result
}

minios_guest::entry!(main);

fn main(args: Args) -> i32 {
    let mut words: [&[u8]; SPAWN_MAX_ARGC] = [&[]; SPAWN_MAX_ARGC];
    let mut len = 0;
    for word in args.skip(1) {
        words[len] = word;
        len += 1;
    }
    let options = match lines::parse_options(&words[..len]) {
        Ok(options) => options,
        Err(Usage) => {
            eprintln!("usage: uniq [-c] [file]");
            return 2;
        }
    };
    let mut uniq = Uniq::new(options.count);
    let result = match options.file {
        None => run(&mut uniq, STDIN),
        Some(path) => match File::open(path) {
            Ok(file) => run(&mut uniq, file.as_raw_fd()),
            Err(Errno(errno)) => {
                let name = core::str::from_utf8(path).unwrap_or("?");
                eprintln!("uniq: {name}: cannot open (errno {errno})");
                return 1;
            }
        },
    };
    if result.is_err() {
        eprintln!("uniq: line exceeds {LINE_MAX} bytes");
        return 1;
    }
    0
}
