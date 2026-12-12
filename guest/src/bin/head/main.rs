//! user shellの`head`（`BIN/HEAD.ELF`）。
//!
//! `head [-n lines] [file...]`で、各fileの先頭`lines`行（既定は10行）を
//! stdoutへ書く。file引数がなければstdinを読む。fileが2個以上なら、開けた
//! 各fileの前に`==> 名前 <==`の見出しを付け、2個目からは見出しの前に空行を置く。
//! 必要な行を書いたら残りを読まずに次へ進むため、pipelineの読み手として
//! 先に終わると、前段の書き手は次の`write`で`EPIPE`を受け取る。
//! 開けないfileはstderrへ1行出して次へ進み、最後に1で終了する。引数が
//! 読めなければ使い方を出して2で終了する。引数の読み方は`tail`と共有する
//! `options.rs`に、行の切り出しは`lines.rs`にある。

#![no_std]
#![no_main]

mod lines;
mod options;

use lines::Head;
use minios_abi::syscall::{SPAWN_MAX_ARGC, STDIN};
use minios_guest::{Args, Errno, eprintln, fs::File, io, println};
use options::Usage;

const CHUNK_LEN: usize = 512;

/// `fd`の先頭`limit`行をstdoutへ写す。`limit`行に届いたら残りは読まない。
fn copy_head(fd: usize, limit: usize) -> Result<(), Errno> {
    let mut head = Head::new(limit);
    let mut chunk = [0u8; CHUNK_LEN];
    while head.wants_more() {
        let read = io::read(fd, &mut chunk)?;
        if read == 0 {
            break;
        }
        let take = head.take(&chunk[..read]);
        io::write_stdout(&chunk[..take])?;
    }
    Ok(())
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
            eprintln!("usage: head [-n lines] [file...]");
            return 2;
        }
    };
    let files = &words[first_file..count];
    if files.is_empty() {
        copy_head(STDIN, limit).unwrap();
        return 0;
    }
    let mut code = 0;
    let mut headed = false;
    for &path in files {
        let name = core::str::from_utf8(path).unwrap_or("?");
        match File::open(path) {
            Ok(file) => {
                if files.len() > 1 {
                    let gap = if headed { "\n" } else { "" };
                    println!("{gap}==> {name} <==");
                    headed = true;
                }
                copy_head(file.as_raw_fd(), limit).unwrap();
            }
            Err(Errno(errno)) => {
                eprintln!("head: {name}: cannot open (errno {errno})");
                code = 1;
            }
        }
    }
    code
}
