//! MiniOS user shell（`SH.ELF`）。
//!
//! `sh [-i] [file [arg...]]`。stdin（file引数があればそのfile）を1行ずつ読み、
//! `|`で区切った最大7個のcommandをpipelineとして起動する。最初の
//! commandには`< file`、最後のcommandには`> file`と`>&2`を付けられる。
//! どのcommandにも`2> file`か`2>&1`を一つ付けられ、redirectは左から順に効く。
//! `"…"`か`'…'`で囲んだ語は空白や演算子を含められる。
//! 1行には`;`、`&&`、`||`でpipelineを並べられる。`;`は前の結果に関係なく、
//! `&&`は直前の終了statusが0のときだけ、`||`は0以外のときだけ次を実行する
//! （3つは同じ優先度で左から順に評価する）。末尾か区切りの`&`はその
//! pipelineをbackgroundで起動して待たずに次へ進み、built-inの`wait`が
//! まとめて待つ。backgroundのcommandのstdinは、write端を閉じたpipeの
//! read端（読めばすぐEOF）にして、shellとconsoleの入力を取り合わせない。
//! 引用符で囲まない語`$?`は直前の終了statusの10進数へ、`$!`は最後に
//! backgroundで起動したprocessのpidへ置き換わる。
//! 引用符で囲まないcommandの語が最後の要素に`*`（0文字以上の任意の文字列）か
//! `?`（任意の1文字）を含めば、その要素に合うdirectoryのentryを名前順に並べた
//! 語へ展開する（`DOCS/*.TXT`）。大文字と小文字は区別せず、`.`で始まる名前は
//! patternも`.`で始まるときだけ合う。合う名前が無ければ語をそのまま残し、
//! redirectのfile名は展開しない。展開はbuilt-inの判定より先に行う。
//! `/`を含まない名前`NAME`は`/BIN/NAME.ELF`（大文字）へ、`/`を
//! 含む語はそのままpathとして解決する。built-inは`exit [code]`、`cd [dir]`、
//! `pwd`、`true`、`false`、`wait [pid...]`、`kill pid...`で、作業directoryは
//! kernelがprocessごとに持ち、spawnしたchildへ引き継がれる。stdinのEOFで
//! 0で終了する。`-i`を渡すと`$ `を出す。引用符の外で語の先頭にある`#`から
//! 行末まではcommentとして読み飛ばす。
//!
//! file引数を渡すと、そのfileをscriptとして読む。scriptのfdにはclose-on-execを
//! 立てるため、childは読まない。childのstdinはshell自身のstdinのままである。
//! EOFでは最後に実行したcommandの終了statusで終了し、`-i`は無視する。
//! 開けないfileはstderrへ1行出して127で終了する。fileの後ろの引数は
//! scriptの引数で、引用符で囲まない語`$1`から`$9`がその値へ、`$#`が個数へ、
//! `$0`がfileのpathへ置き換わる。無い番号の`$N`は語ごと消える。
//!
//! 各commandは「dup2してからspawn」で起動する。kernelは`spawn`時に
//! fd tableを複製するため、shell自身のfd 0/1/2をpipe端やredirect先へ
//! 付け替えてからspawnし、退避しておいたconsoleで戻す。shellが開くfd
//! （退避したconsole、pipeの両端、redirect先）にはclose-on-execを立てる
//! ため、childが継承するのは`dup2`で複製したfd 0/1/2だけである。
//! pipeのwrite端は書き手のchildだけが持つため書き手の終了で読み手がEOFを、
//! read端は読み手のchildだけが持つため読み手の終了で書き手が`EPIPE`を得る。
//! childは起動順に`waitpid`し、最後のcommandの終了codeを覚える。
//!
//! process tableは`MAX_PROCESSES`=8（shellを含む）なので、7段のpipelineで
//! 満杯になる。shellから`sh FILE`で起動したscriptでは子のshellも1つ使う
//! ため、pipelineは6段までになる。spawnの失敗（`ENOENT`、満杯やframe不足の
//! `ENOMEM`など）はstderrへ1行出して次の行へ進む。
//!
//! syscallを呼ばない行の組み立てと字句・構文の解析は`syntax`にあり、
//! host上の`cargo test -p minios-guest --lib`が検査する。

#![no_std]
#![no_main]

extern crate alloc;

mod syntax;

use alloc::vec::Vec;
use minios_abi::syscall::{
    EINVAL, ENOENT, ENOMEM, FD_TABLE_LEN, MAX_PATH_LEN, SPAWN_MAX_ARGC, STDERR, STDIN, STDOUT,
};
use minios_guest::{
    Args, Errno, eprintln,
    fs::{self, File},
    heap::SbrkAllocator,
    io, print, println,
    process::{self, Pid, dup2, pipe, set_cloexec, spawn, wait},
};
use syntax::{
    Connector, Dest, LINE_MAX, LineBuffer, LineTooLong, MAX_STAGES, Params, Pipeline, check_list,
    format_status, glob_matches, glob_parts, parse, parse_code, resolve, split_list, strip_comment,
};

// 展開したfile名を溜める`Vec`のheap。展開しない行は割り当てない。
#[global_allocator]
static ALLOC: SbrkAllocator = SbrkAllocator::new();

/// consoleのstdin/stdout/stderrを退避しておくfd。tableの末尾3個を使う。
const SAVED_STDIN: usize = FD_TABLE_LEN - 3;
const SAVED_STDOUT: usize = FD_TABLE_LEN - 2;
const SAVED_STDERR: usize = FD_TABLE_LEN - 1;
/// 構文errorの終了status。
const SYNTAX_STATUS: i32 = 2;
/// 起動できなかったcommandの終了status。
const SPAWN_STATUS: i32 = 127;
/// backgroundで起動して、まだ`wait`していないprocessの上限。
const MAX_JOBS: usize = 16;

/// backgroundで起動したprocessの記録。
struct Jobs {
    pids: [Pid; MAX_JOBS],
    count: usize,
    /// `$!`：最後にbackgroundで起動したpipelineの最後のpid。
    last: Option<Pid>,
    /// `-i`で起動した対話shellなら、background起動のpidを`[pid]`で知らせる。
    interactive: bool,
}

fn text(bytes: &[u8]) -> &str {
    core::str::from_utf8(bytes).unwrap_or("?")
}

fn report_spawn(name: &[u8], Errno(errno): Errno) {
    let reason = match errno {
        ENOENT => "not found",
        EINVAL => "not an executable or bad arguments",
        ENOMEM => "no free process slot (max 8 including sh) or out of memory",
        _ => "cannot spawn",
    };
    eprintln!("sh: {}: {reason} (errno {errno})", text(name));
}

/// `word`の最後の要素に合うentryを、directoryの部分を前に付けて名前順に
/// `names`の末尾へ足し、足した個数を返す。directoryを読めなければ0個である。
fn push_matches(word: &[u8], names: &mut Vec<Vec<u8>>) -> usize {
    let Some((dir, pattern)) = glob_parts(word) else {
        return 0;
    };
    let start = names.len();
    // `read_dir`の空pathは作業directoryを指す。
    for entry in fs::read_dir(dir) {
        let Ok(entry) = entry else {
            names.truncate(start);
            return 0;
        };
        let name = &entry.name[..entry.name_len as usize];
        if glob_matches(pattern, name) {
            // 名前順の位置へ挿し込む。同じdirectoryの名前どうしなので重複は無い。
            let path = [dir, name].concat();
            let position = names[start..].partition_point(|other| *other < path);
            names.insert(start + position, path);
        }
    }
    names.len() - start
}

/// pipelineの各commandで、file名へ展開する語を合う名前の並びへ置き換えた
/// pipelineを返す。合う名前の無い語はそのまま残す。展開した名前は`names`へ
/// 溜め、返すpipelineはそれを借りる。
fn expand<'a>(
    pipeline: &Pipeline<'a>,
    names: &'a mut Vec<Vec<u8>>,
) -> Result<Pipeline<'a>, &'static str> {
    let stages = &pipeline.stages[..pipeline.count];
    // 先に全ての語を展開して`names`を埋め、語ごとに足した個数を覚える。
    let mut counts = Vec::new();
    for stage in stages {
        for (index, &word) in stage.argv[..stage.argc].iter().enumerate() {
            if stage.is_glob(index) {
                counts.push(push_matches(word, names));
            }
        }
    }
    if counts.is_empty() {
        return Ok(*pipeline);
    }
    // `names`を埋め終えてから借り、各commandのargvを組み直す。
    let names: &'a [Vec<u8>] = names;
    let mut counts = counts.into_iter();
    let mut next = 0;
    let mut expanded = *pipeline;
    for (slot, stage) in expanded.stages.iter_mut().zip(stages) {
        let mut argv: [&[u8]; SPAWN_MAX_ARGC] = [&[]; SPAWN_MAX_ARGC];
        let mut argc = 0;
        for (index, &word) in stage.argv[..stage.argc].iter().enumerate() {
            let count = if stage.is_glob(index) {
                counts.next().unwrap_or(0)
            } else {
                0
            };
            let matched = &names[next..next + count];
            next += count;
            let words = matched.iter().map(Vec::as_slice);
            for word in words.chain((count == 0).then_some(word)) {
                if argc == SPAWN_MAX_ARGC {
                    return Err("too many arguments after expansion");
                }
                argv[argc] = word;
                argc += 1;
            }
        }
        *slot = stage.with_argv(argv, argc);
    }
    Ok(expanded)
}

/// shell自身だけが使うfdとして、childへ継承させない。
fn private(file: File) -> File {
    file.set_cloexec(true).unwrap();
    file
}

/// pipelineを起動して全childを待ち、最後のcommandの終了codeを返す。
/// `background`なら待たずに全childのpidを`jobs`へ記録し、起動できれば0を返す。
fn run(pipeline: &Pipeline<'_>, jobs: &mut Jobs, background: bool) -> i32 {
    if background && jobs.count + pipeline.count > MAX_JOBS {
        eprintln!("sh: too many background jobs (max {MAX_JOBS}); run wait");
        return 1;
    }
    // redirect先はspawn前に開き、失敗したら何も起動しない。
    let mut upstream = match pipeline.input.map(File::open).transpose() {
        Ok(file) => file.map(private),
        Err(Errno(errno)) => {
            let name = text(pipeline.input.unwrap_or_default());
            eprintln!("sh: {name}: cannot open (errno {errno})");
            return 1;
        }
    };
    let output = match pipeline.output.map(File::create).transpose() {
        Ok(file) => file.map(private),
        Err(Errno(errno)) => {
            let name = text(pipeline.output.unwrap_or_default());
            eprintln!("sh: {name}: cannot create (errno {errno})");
            return 1;
        }
    };
    // 各commandの`2> file`も、最初のcommandを起動する前にまとめて作る。
    let mut errors: [Option<File>; MAX_STAGES] = [const { None }; MAX_STAGES];
    for (slot, stage) in errors.iter_mut().zip(&pipeline.stages[..pipeline.count]) {
        let Some(name) = stage.error_file else {
            continue;
        };
        match File::create(name) {
            Ok(file) => *slot = Some(private(file)),
            Err(Errno(errno)) => {
                eprintln!("sh: {}: cannot create (errno {errno})", text(name));
                return 1;
            }
        }
    }

    // backgroundのcommandがconsoleの入力をshellと取り合わないよう、`< file`が
    // 無ければwrite端を閉じたpipeのread端をstdinにする。読めばすぐEOFになる。
    if background && upstream.is_none() {
        match pipe() {
            Ok((reader, writer)) => {
                drop(writer);
                upstream = Some(private(reader));
            }
            Err(Errno(errno)) => {
                eprintln!("sh: cannot create pipe (errno {errno})");
                return 1;
            }
        }
    }

    let mut pids: [Pid; MAX_STAGES] = [0; MAX_STAGES];
    let mut spawned = 0;
    let mut status = 0;
    for (index, stage) in pipeline.stages[..pipeline.count].iter().enumerate() {
        // このcommandのstdinは前段のpipeのread端か`< file`、なければconsole。
        let source = upstream.take();
        if let Some(file) = &source {
            dup2(file.as_raw_fd(), STDIN).unwrap();
        }
        // stdoutは次段へのpipeのwrite端、なければconsole。
        let mut downstream = None;
        if index + 1 < pipeline.count {
            match pipe() {
                Ok((reader, writer)) => {
                    dup2(private(writer).as_raw_fd(), STDOUT).unwrap();
                    downstream = Some(private(reader));
                }
                Err(Errno(errno)) => {
                    dup2(SAVED_STDIN, STDIN).unwrap();
                    eprintln!("sh: cannot create pipe (errno {errno})");
                    status = 1;
                    break;
                }
            }
        }
        // `>`、`>&2`、`2>`、`2>&1`の行き先へfd 1と2を向ける。行き先は構文解析で
        // 決まっている。次段があれば既定の標準出力は今のfd 1（pipeのwrite端）
        // なので、fd 1を付け替える前にfd 2を向ける。
        let fd_of = |dest: Dest| match dest {
            Dest::Stdout if index + 1 < pipeline.count => STDOUT,
            Dest::Stdout => SAVED_STDOUT,
            Dest::Stderr => SAVED_STDERR,
            Dest::OutputFile => output.as_ref().map(File::as_raw_fd).unwrap(),
            Dest::ErrorFile => errors[index].as_ref().map(File::as_raw_fd).unwrap(),
        };
        if stage.stderr() != Dest::Stderr {
            dup2(fd_of(stage.stderr()), STDERR).unwrap();
        }
        if stage.stdout() != Dest::Stdout {
            dup2(fd_of(stage.stdout()), STDOUT).unwrap();
        }

        let argv = &stage.argv[..stage.argc];
        let mut path = [0u8; MAX_PATH_LEN];
        let result = spawn(resolve(argv[0], &mut path), argv);

        // childはfd tableの複製を持つので、shell側のfd 0/1/2をconsoleへ戻す。
        // これでshellが持っていたpipeのwrite端は消え、書き手はchildだけになる。
        // spawnの失敗は、戻した後にshell自身の標準エラーへ出す。
        dup2(SAVED_STDIN, STDIN).unwrap();
        dup2(SAVED_STDOUT, STDOUT).unwrap();
        dup2(SAVED_STDERR, STDERR).unwrap();
        match result {
            Ok(pid) => {
                pids[spawned] = pid;
                spawned += 1;
                upstream = downstream;
            }
            Err(errno) => {
                report_spawn(argv[0], errno);
                status = SPAWN_STATUS;
                // 前段のpipeのread端はshellだけが持つので、ここで閉じれば
                // 前段の書き手は満杯で止まらずに`EPIPE`を受け取る。
                drop(source);
                break;
            }
        }
    }

    if background {
        jobs.pids[jobs.count..jobs.count + spawned].copy_from_slice(&pids[..spawned]);
        jobs.count += spawned;
        if spawned > 0 {
            jobs.last = Some(pids[spawned - 1]);
            if jobs.interactive {
                eprintln!("[{}]", pids[spawned - 1]);
            }
        }
        return status;
    }

    // 起動順に待つ。前段は後段より先に終わるとは限らないが、順に待てば
    // 全員を回収でき、終了codeは最後のcommandのものが残る。
    for (index, &pid) in pids[..spawned].iter().enumerate() {
        match wait(pid) {
            Ok(code) if index + 1 == pipeline.count => status = code,
            Ok(_) => {}
            Err(Errno(errno)) => {
                eprintln!("sh: wait {pid}: errno {errno}");
                status = 1;
            }
        }
    }
    status
}

/// `$0`、`$1`から`$9`、`$#`の値。起動時に決まり、行ごとには変わらない。
#[derive(Clone, Copy)]
struct Positional<'a> {
    /// `$0`。scriptのpathで、stdinを読むshellでは`sh`。
    name: &'a [u8],
    /// `$1`以降。scriptのpathの後ろに渡した引数。
    args: &'a [&'a [u8]],
    /// `$#`。`args`の個数の10進数。
    count: &'a [u8],
}

/// 1行を実行し、新しい終了statusを返す。構文errorのある行は何も実行しない。
fn execute_line(line: &[u8], status: i32, jobs: &mut Jobs, positional: Positional<'_>) -> i32 {
    let line = strip_comment(line);
    if let Err(message) = check_list(line) {
        eprintln!("sh: {message}");
        return SYNTAX_STATUS;
    }
    let mut status = status;
    let mut run_next = true;
    for item in split_list(line) {
        let Ok((segment, connector)) = item else {
            unreachable!("check_list accepted the line");
        };
        if run_next {
            let background = connector == Some(Connector::Background);
            status = execute(segment, status, jobs, background, positional);
        }
        run_next = match connector {
            None | Some(Connector::Then | Connector::Background) => true,
            Some(Connector::And) => status == 0,
            Some(Connector::Or) => status != 0,
        };
    }
    status
}

/// built-inとして扱うcommand名。backgroundでは起動できない。
const BUILTINS: [&[u8]; 7] = [b"exit", b"cd", b"pwd", b"true", b"false", b"wait", b"kill"];

/// `wait`と`kill`の引数を10進のpidとして読む。
fn parse_pid(word: &[u8]) -> Option<Pid> {
    parse_code(word)
        .filter(|code| *code >= 0)
        .map(|code| code as Pid)
}

/// built-inの`wait [pid...]`。引数が無ければbackgroundで起動した全processを
/// 起動順に待って0を返す。pidを渡せばそのprocessを順に待ち、最後に待った
/// processの終了codeを返す。待てないpidは127である。
fn wait_builtin(pids: &[&[u8]], jobs: &mut Jobs) -> i32 {
    if pids.is_empty() {
        // 既に回収されたpidや、kernelの台帳から落ちた古い終了codeは`ECHILD`に
        // なるが、終わっていることに変わりはない。
        for &pid in &jobs.pids[..jobs.count] {
            let _ = wait(pid);
        }
        jobs.count = 0;
        return 0;
    }
    let mut status = 0;
    for &word in pids {
        let Some(pid) = parse_pid(word) else {
            eprintln!("sh: wait: {}: not a pid", text(word));
            status = SYNTAX_STATUS;
            continue;
        };
        status = match wait(pid) {
            Ok(code) => code,
            Err(Errno(errno)) => {
                eprintln!("sh: wait: {pid}: cannot wait (errno {errno})");
                SPAWN_STATUS
            }
        };
        // 待ち終えたpidは記録から外し、後の`wait`で重ねて待たない。
        if let Some(index) = jobs.pids[..jobs.count].iter().position(|&job| job == pid) {
            jobs.pids.copy_within(index + 1..jobs.count, index);
            jobs.count -= 1;
        }
    }
    status
}

/// built-inの`kill pid...`。各processへ終了を要求する。終了した
/// processの終了codeは`EXIT_CODE_KILLED`（75）になり、`wait`で回収できる。
fn kill_builtin(pids: &[&[u8]]) -> i32 {
    if pids.is_empty() {
        eprintln!("usage: kill <pid>...");
        return SYNTAX_STATUS;
    }
    let mut status = 0;
    for &word in pids {
        let Some(pid) = parse_pid(word) else {
            eprintln!("sh: kill: {}: not a pid", text(word));
            status = SYNTAX_STATUS;
            continue;
        };
        if let Err(Errno(errno)) = process::kill(pid) {
            eprintln!("sh: kill: {pid}: cannot kill (errno {errno})");
            status = 1;
        }
    }
    status
}

/// 1個のpipelineを実行し、新しい終了statusを返す。`background`なら待たない。
fn execute(
    line: &[u8],
    status: i32,
    jobs: &mut Jobs,
    background: bool,
    positional: Positional<'_>,
) -> i32 {
    let mut digits = [0u8; 11];
    let mut last_digits = [0u8; 11];
    let params = Params {
        status: format_status(status, &mut digits),
        last_background: jobs
            .last
            .map(|pid| format_status(pid as i32, &mut last_digits)),
        name: positional.name,
        args: positional.args,
        count: positional.count,
    };
    let parsed = match parse(line, params) {
        Ok(Some(pipeline)) => pipeline,
        Ok(None) => return status,
        Err(message) => {
            eprintln!("sh: {message}");
            return SYNTAX_STATUS;
        }
    };
    let mut names = Vec::new();
    let pipeline = match expand(&parsed, &mut names) {
        Ok(pipeline) => pipeline,
        Err(message) => {
            eprintln!("sh: {message}");
            return SYNTAX_STATUS;
        }
    };
    let first = &pipeline.stages[0];
    if background && pipeline.count == 1 && BUILTINS.contains(&first.argv[0]) {
        eprintln!(
            "sh: {}: built-in commands cannot run in the background",
            text(first.argv[0])
        );
        return 1;
    }
    if pipeline.count == 1 && first.argv[0] == b"exit" {
        match first.argv[1..first.argc] {
            [] => process::exit(status),
            [word] => match parse_code(word) {
                Some(code) => process::exit(code),
                None => eprintln!("sh: exit: bad code {}", text(word)),
            },
            _ => eprintln!("sh: exit: too many arguments"),
        }
        return SYNTAX_STATUS;
    }
    let simple = pipeline.is_simple();
    if simple && first.argv[0] == b"cd" {
        let target: &[u8] = match first.argv[1..first.argc] {
            [] => b"/",
            [dir] => dir,
            _ => {
                eprintln!("sh: cd: too many arguments");
                return SYNTAX_STATUS;
            }
        };
        return match fs::chdir(target) {
            Ok(()) => 0,
            Err(Errno(errno)) => {
                eprintln!(
                    "sh: cd: {}: cannot change directory (errno {errno})",
                    text(target)
                );
                1
            }
        };
    }
    if simple && first.argv[0] == b"wait" {
        return wait_builtin(&first.argv[1..first.argc], jobs);
    }
    if simple && first.argv[0] == b"kill" {
        return kill_builtin(&first.argv[1..first.argc]);
    }
    if simple && first.argc == 1 && first.argv[0] == b"true" {
        return 0;
    }
    if simple && first.argc == 1 && first.argv[0] == b"false" {
        return 1;
    }
    if simple && first.argv[0] == b"pwd" && first.argc == 1 {
        let mut buffer = [0u8; MAX_PATH_LEN + 1];
        return match fs::getcwd(&mut buffer) {
            Ok(cwd) => {
                println!("{}", text(cwd));
                0
            }
            Err(Errno(errno)) => {
                eprintln!("sh: pwd: errno {errno}");
                1
            }
        };
    }
    run(&pipeline, jobs, background)
}

fn report_line_too_long() {
    eprintln!("sh: line too long (max {LINE_MAX} bytes)");
}

minios_guest::entry!(main);

fn main(args: Args) -> i32 {
    // `-i`はscriptのpathより前だけで読み、pathより後ろは全てscriptの引数にする。
    let mut rest = args.skip(1);
    let mut interactive = false;
    let mut script_path = None;
    for arg in rest.by_ref() {
        if arg == b"-i" {
            interactive = true;
        } else {
            script_path = Some(arg);
            break;
        }
    }
    // kernelはargvを`SPAWN_MAX_ARGC`個までしか渡さないため、全部収まる。
    let mut script_args: [&[u8]; SPAWN_MAX_ARGC] = [&[]; SPAWN_MAX_ARGC];
    let mut argc = 0;
    for (slot, arg) in script_args.iter_mut().zip(rest) {
        *slot = arg;
        argc += 1;
    }
    let mut count_digits = [0u8; 11];
    let positional = Positional {
        name: script_path.unwrap_or(b"sh"),
        args: &script_args[..argc],
        count: format_status(argc as i32, &mut count_digits),
    };
    // scriptのfileはmainの終わりまで開いておく。childへは渡さない。
    let script = match script_path {
        None => None,
        Some(path) => match File::open(path) {
            Ok(file) => {
                file.set_cloexec(true).unwrap();
                Some(file)
            }
            Err(Errno(errno)) => {
                eprintln!("sh: {}: cannot open (errno {errno})", text(path));
                return SPAWN_STATUS;
            }
        },
    };
    let input = script.as_ref().map_or(STDIN, File::as_raw_fd);
    let prompt = interactive && script.is_none();
    dup2(STDIN, SAVED_STDIN).unwrap();
    dup2(STDOUT, SAVED_STDOUT).unwrap();
    dup2(STDERR, SAVED_STDERR).unwrap();
    set_cloexec(SAVED_STDIN, true).unwrap();
    set_cloexec(SAVED_STDOUT, true).unwrap();
    set_cloexec(SAVED_STDERR, true).unwrap();

    let mut line = LineBuffer::new();
    let mut chunk = [0u8; LINE_MAX];
    let mut status = 0;
    let mut jobs = Jobs {
        pids: [0; MAX_JOBS],
        count: 0,
        last: None,
        interactive: prompt,
    };
    loop {
        if prompt && line.is_empty() {
            print!("$ ");
        }
        let read = io::read(input, &mut chunk).unwrap();
        if read == 0 {
            // 改行のない最終行も1行として実行し、上限を超えていれば知らせる。
            match line.finish() {
                Some(Ok(command)) => {
                    status = execute_line(command, status, &mut jobs, positional);
                }
                Some(Err(LineTooLong)) => report_line_too_long(),
                None => {}
            }
            // stdinを読むshellはEOFで0、scriptを読むshellは最後の終了statusで終わる。
            return if script.is_some() { status } else { 0 };
        }
        for &byte in &chunk[..read] {
            match line.push(byte) {
                Some(Ok(command)) => {
                    status = execute_line(command, status, &mut jobs, positional);
                }
                Some(Err(LineTooLong)) => report_line_too_long(),
                None => {}
            }
        }
    }
}
