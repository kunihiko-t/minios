//! MiniOS guestの`create`/`write(fd)`サンプル。
//!
//! `GUEST.TXT`を作成して内容を書き込み、閉じてから読み専用で開き直して
//! 内容を検証する。writable fdへの`read`とread-only fdへの`write`が
//! `EBADF`を返すこと、既存fileへの`create`が長さ0へ切り詰め、先に
//! 開いていたfdも空のfileとして読むこと、その後の書き込みが先に開いて
//! いたfdからも読めること、directoryへの`create`が`EISDIR`を返すことも
//! 確認してから42で終了する。失敗時はpanicし、70で終了する。
//! E2Eのfile-write検査が使う。

#![no_std]
#![no_main]

use minios_abi::syscall::{EBADF, EISDIR, STDOUT};
use minios_guest::{Args, Errno, fs::File, io};

/// 作成するfile名と内容。内容はframe verifierが照合する。
const PATH: &[u8] = b"GUEST.TXT";
const DIR_PATH: &[u8] = b"DOCS";
const PAYLOAD: &[u8] = b"written by guest\n";
/// 切り詰めた後に書き直す、`PAYLOAD`より短い内容。
const REWRITE: &[u8] = b"hi\n";
const BUFFER_LEN: usize = 64;

minios_guest::entry!(main);

fn main(_args: Args) -> i32 {
    // 作成して書き込む。writable fdへのreadはEBADFでなければならない。
    let mut file = File::create(PATH).unwrap();
    let mut scratch = [0u8; BUFFER_LEN];
    assert_eq!(file.read(&mut scratch[..8]), Err(Errno(EBADF)));
    assert_eq!(file.write(PAYLOAD), Ok(PAYLOAD.len()));
    file.close().unwrap();

    // 読み専用で開き直し、書いた内容がそのまま読めることを確認する。
    let mut file = File::open(PATH).unwrap();
    let mut buffer = [0u8; BUFFER_LEN];
    assert_eq!(file.read(&mut buffer), Ok(PAYLOAD.len()));
    assert_eq!(&buffer[..PAYLOAD.len()], PAYLOAD);
    // read-only fdへのwriteはEBADFでなければならない。
    assert_eq!(file.write(PAYLOAD), Err(Errno(EBADF)));
    file.close().unwrap();

    // 既存fileへのcreateは長さ0へ切り詰める。先に開いていたfdも空の
    // fileを指すようになり、解放されたclusterに残る古い内容を読まない。
    let mut earlier = File::open(PATH).unwrap();
    let mut file = File::create(PATH).unwrap();
    assert_eq!(earlier.read(&mut buffer), Ok(0));
    // 同じfileを別に開いたfdも、書き込みで作られたchainとsizeを共有し、
    // 自分のoffset（0のまま）から新しい内容を読む。
    assert_eq!(file.write(REWRITE), Ok(REWRITE.len()));
    assert_eq!(earlier.read(&mut buffer), Ok(REWRITE.len()));
    assert_eq!(&buffer[..REWRITE.len()], REWRITE);
    earlier.close().unwrap();
    file.close().unwrap();
    // 短い内容で書き直しても、古い内容の後半は残らない。
    let mut file = File::open(PATH).unwrap();
    assert_eq!(file.read(&mut buffer), Ok(REWRITE.len()));
    assert_eq!(&buffer[..REWRITE.len()], REWRITE);
    file.close().unwrap();

    // directoryのcreateはEISDIRで拒否される。
    assert_eq!(File::create(DIR_PATH).err(), Some(Errno(EISDIR)));

    // 読んだ内容をstdoutへ流し、verifierへ届ける。
    io::write_all(STDOUT, PAYLOAD).unwrap();
    42
}
