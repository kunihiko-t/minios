//! proc-kill検査用guest。errno契約を確認した後、stdin待ちのvictim
//! 二つへkillを送り、正常終了する。
//!
//! killの前には`procinfo`でprocess tableを読み、waiter（pid 0）が`waitpid`、
//! victim二つ（pid 1と2）がstdin待ち、自分（pid 3）が実行中として、この順に
//! 並ぶことを確かめる。killの後は、victimが回収待ち（`killed`）として残るか、
//! 既に回収されて一覧から消えていることを確かめる。
#![no_std]
#![no_main]

use minios_abi::syscall::{
    ECHILD, EINVAL, PROC_STATE_KILLED, PROC_STATE_RUNNABLE, PROC_STATE_STDIN, PROC_STATE_WAITING,
};
use minios_guest::{
    Args, Errno, println,
    process::{getpid, kill, processes, yield_now},
};
minios_guest::entry!(main);

/// killの前のprocess table。pidの小さい順に並ぶ。
const BEFORE_KILL: [(u32, u32, &[u8]); 4] = [
    (0, PROC_STATE_WAITING, b"waiter"),
    (1, PROC_STATE_STDIN, b"blocked1"),
    (2, PROC_STATE_STDIN, b"blocked2"),
    (3, PROC_STATE_RUNNABLE, b"killer"),
];

/// 他のprocessが待ちへ入るまで順番を譲る回数の上限。preemptされた
/// processは1回譲れば待ちへ入るので、届くのは待ちへ入れない不具合だけである。
const YIELDS_BEFORE_KILL: usize = 64;

/// process tableが`expected`と同じ順・同じ状態・同じ名前で、余りがないか。
fn table_is(expected: &[(u32, u32, &[u8])]) -> bool {
    let mut listed = processes();
    expected.iter().all(|&(pid, state, name)| {
        listed.next().is_some_and(|info| {
            info.is_ok_and(|info| {
                (info.pid, info.state) == (pid, state)
                    && &info.name[..info.name_len as usize] == name
            })
        })
    }) && listed.next().is_none()
}

fn main(_args: Args) -> i32 {
    // waiterは`waitpid`へ、victimは"r1"を書いてからstdin待ちへ入る。その前に
    // timerでpreemptされた相手は、killerが先に走るとrunnableのまま残るため、
    // 全員が待ちへ入るまで順番を譲る。
    for _ in 0..YIELDS_BEFORE_KILL {
        if table_is(&BEFORE_KILL) {
            break;
        }
        yield_now();
    }
    // 揃わなかった場合は、最初に食い違った行をassertが報告する。
    let mut listed = processes().map(|info| {
        let info = info.unwrap();
        (info.pid, info.state, info.name, info.name_len)
    });
    for (pid, state, name) in BEFORE_KILL {
        let (seen_pid, seen_state, seen_name, len) = listed.next().unwrap();
        assert_eq!((seen_pid, seen_state), (pid, state));
        assert_eq!(&seen_name[..len as usize], name);
    }
    assert!(listed.next().is_none());

    // 自分自身へのkillは`exit`の役目としてEINVAL、不在pidはECHILD。
    assert_eq!(kill(getpid()), Err(Errno(EINVAL)));
    assert_eq!(kill(99), Err(Errno(ECHILD)));
    // stdin待ちで止まっているvictim二つへ終了要求。tableに残る間の
    // 二度目のkillもidempotentに0を返す。二つのkillの間にrun loopが回収を
    // 済ませることもあり（timerで順番を失ったときや、2 hartでもう一方の
    // hartが回収したとき）、そのときpidは不在としてECHILDになる。
    for pid in [1, 2] {
        assert_eq!(kill(pid), Ok(()));
        assert!(matches!(kill(pid), Ok(()) | Err(Errno(ECHILD))));
    }
    // victimはrun loopが回収するまで`killed`で残る。回収済みなら一覧に無い。
    for info in processes() {
        let info = info.unwrap();
        if matches!(info.pid, 1 | 2) {
            assert_eq!(info.state, PROC_STATE_KILLED);
        }
    }
    println!("kill syscalls verified");
    7
}
