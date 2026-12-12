//! user shellの`grep`（`BIN/GREP.ELF`）。
//!
//! `grep [-v] pattern [file...]`で、patternを含む行（`-v`なら含まない行）を
//! stdoutへ書く。patternは正規表現ではなく、byte列としてそのまま探す。
//! file引数がなければstdinを読む。fileが2個以上なら、各行の前に`名前:`を
//! 付ける。選んだ行が1行でもあれば0、なければ1で終了する。
//! 開けないfileと`LINE_MAX`を超える行はstderrへ1行出して次のfileへ進み、
//! 最後に2で終了する。引数が読めなければ使い方を出して2で終了する。
//! 引数の読み方と行の組み立て方、選び方は`select.rs`にある。

#![no_std]
#![no_main]

mod select;

use minios_abi::syscall::{MAX_PATH_LEN, SPAWN_MAX_ARGC, STDIN};
use minios_guest::{Args, Errno, eprintln, fs::File, io};
use select::{LINE_MAX, Lines, Options, TooLong, Usage};

const CHUNK_LEN: usize = 512;

/// 選んだ行を`名前:`付きで1回のwriteにまとめるbuffer。
const OUT_LEN: usize = MAX_PATH_LEN + 1 + LINE_MAX + 1;

/// `fd`を最後まで読み、選んだ行をstdoutへ書く。1行でも選べば`Ok(true)`。
/// `name`があれば各行の前に`名前:`を付ける。
fn grep_fd(fd: usize, options: &Options<'_>, name: Option<&[u8]>) -> Result<bool, TooLong> {
    let mut lines = Lines::new();
    let mut chunk = [0u8; CHUNK_LEN];
    let mut selected = false;
    loop {
        let read = io::read(fd, &mut chunk).unwrap();
        if read == 0 {
            break;
        }
        for &byte in &chunk[..read] {
            if let Some(line) = lines.push(byte) {
                selected |= emit(line?, options, name);
            }
        }
    }
    if let Some(line) = lines.finish() {
        selected |= emit(line?, options, name);
    }
    Ok(selected)
}

/// 選ぶ行なら、`名前:`と改行を付けてstdoutへ書く。選んだかを返す。
fn emit(line: &[u8], options: &Options<'_>, name: Option<&[u8]>) -> bool {
    if !select::selects(line, options.pattern, options.invert) {
        return false;
    }
    let mut out = [0u8; OUT_LEN];
    let mut len = 0;
    let prefix: &[u8] = if name.is_some() { b":" } else { b"" };
    for part in [name.unwrap_or_default(), prefix, line, b"\n"] {
        // 名前はpathの上限、行は`LINE_MAX`までなので必ず収まる。
        out[len..len + part.len()].copy_from_slice(part);
        len += part.len();
    }
    io::write_stdout(&out[..len]).unwrap();
    true
}

fn report_too_long(name: &str) {
    eprintln!("grep: {name}: line too long (max {LINE_MAX} bytes)");
}

minios_guest::entry!(main);

fn main(args: Args) -> i32 {
    let mut words: [&[u8]; SPAWN_MAX_ARGC] = [&[]; SPAWN_MAX_ARGC];
    let mut count = 0;
    for word in args.skip(1) {
        words[count] = word;
        count += 1;
    }
    let options = match select::parse_options(&words[..count]) {
        Ok(options) => options,
        Err(Usage) => {
            eprintln!("usage: grep [-v] pattern [file...]");
            return 2;
        }
    };
    let files = &words[options.first_file..count];
    let mut selected = false;
    let mut failed = false;
    if files.is_empty() {
        match grep_fd(STDIN, &options, None) {
            Ok(found) => selected = found,
            Err(TooLong) => {
                report_too_long("(standard input)");
                failed = true;
            }
        }
    }
    for &path in files {
        let name = core::str::from_utf8(path).unwrap_or("?");
        let file = match File::open(path) {
            Ok(file) => file,
            Err(Errno(errno)) => {
                eprintln!("grep: {name}: cannot open (errno {errno})");
                failed = true;
                continue;
            }
        };
        let label = (files.len() > 1).then_some(path);
        match grep_fd(file.as_raw_fd(), &options, label) {
            Ok(found) => selected |= found,
            Err(TooLong) => {
                report_too_long(name);
                failed = true;
            }
        }
    }
    match (failed, selected) {
        (true, _) => 2,
        (false, true) => 0,
        (false, false) => 1,
    }
}
