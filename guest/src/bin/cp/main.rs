//! user shellの`cp`（`BIN/CP.ELF`）。
//!
//! `cp <from> <to>`で、fileの内容を別のfileへ写す。`<to>`が既存のdirectory
//! なら、その中へ`<from>`と同じ名前で写す。既存のfileは置き換える。
//! 内容は複製先と同じdirectoryの一時file（`CP<pid>.TMP`）へ書き、最後に
//! `rename`で複製先へ置き換える。複製先を直接`create`すると、`<from>`と
//! 同じfile（`cp a.txt ./a.txt`など）だった場合に、読む前の内容を切り詰めで
//! 失うためである。途中で失敗したら一時fileを消し、複製先は元のまま残す。
//! 失敗はstderrへ1行出して1で、引数の数が違えば使い方を出して2で終了する。
//! pathの組み立ては`paths.rs`にある。

#![no_std]
#![no_main]

mod paths;

use minios_abi::syscall::STAT_KIND_DIR;
use minios_guest::{
    Args, Errno, eprintln,
    fs::{File, rename, stat, unlink},
    io,
    process::getpid,
};

const CHUNK_LEN: usize = 512;

/// `from`をEOFまで読み、`to`へ書く。
fn copy(from: &mut File, to: &File) -> Result<(), Errno> {
    let mut chunk = [0u8; CHUNK_LEN];
    loop {
        let read = from.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        io::write_all(to.as_raw_fd(), &chunk[..read])?;
    }
}

fn text(bytes: &[u8]) -> &str {
    core::str::from_utf8(bytes).unwrap_or("?")
}

minios_guest::entry!(main);

fn main(args: Args) -> i32 {
    let mut words = args.skip(1);
    let (Some(from), Some(to), None) = (words.next(), words.next(), words.next()) else {
        eprintln!("usage: cp <from> <to>");
        return 2;
    };
    let to_is_dir = stat(to).is_ok_and(|stat| stat.kind == STAT_KIND_DIR);
    let paths = paths::target(from, to, to_is_dir)
        .and_then(|target| Some((paths::temp_path(target.as_bytes(), getpid())?, target)));
    let Some((temp, target)) = paths else {
        eprintln!("cp: {}: path too long", text(to));
        return 1;
    };
    let (temp, target) = (temp.as_bytes(), target.as_bytes());

    let mut source = match File::open(from) {
        Ok(file) => file,
        Err(Errno(errno)) => {
            eprintln!("cp: {}: cannot open (errno {errno})", text(from));
            return 1;
        }
    };
    let copied = match File::create(temp) {
        Ok(file) => {
            let copied = copy(&mut source, &file);
            let _ = file.close();
            copied
        }
        Err(Errno(errno)) => {
            eprintln!("cp: {}: cannot create (errno {errno})", text(target));
            return 1;
        }
    };
    // 置き換えは複製先を指すfdを失効させるため、`from`と同じfileでも
    // 失効した番号を後でdropしないよう、先に閉じておく。
    let _ = source.close();
    if let Err(Errno(errno)) = copied {
        let _ = unlink(temp);
        eprintln!("cp: {}: cannot copy (errno {errno})", text(from));
        return 1;
    }
    if let Err(Errno(errno)) = rename(temp, target) {
        let _ = unlink(temp);
        eprintln!("cp: {}: cannot replace (errno {errno})", text(target));
        return 1;
    }
    0
}
