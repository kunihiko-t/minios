# 23. spawn、waitpid、exec、kill

## 学習目標

`spawn`がFAT32上のELFを読み込み、単調に採番したpidでprocess tableへ登録する流れを説明できるようになります。
`waitpid`が終了codeの台帳と`BlockedOnPid`を使い、対象の終了まで呼び出し側を止める仕組みを追います。
`kill`が対象を`Killed`へmarkし、run loopがdispatchの外で回収する形で、trap窓が生きているpointerを壊さずにprocessを終了できることを確認します。
`exec`がpid、kernel trap stack、fd tableを保ったままimageだけを差し替える手順と、旧imageの解放を遅らせる理由を確認します。

## 背景

[第22章](22-file-descriptors-and-pipes.md)までのguestは、manifestに並べたimageをkernelが起動するだけで、guest自身は新しいprogramを始められませんでした。
shellのように別のprogramを起動して結果を待つには、process生成、終了待ち、image置き換えの三つをsystem callとしてguestへ渡す必要があります。

UNIXでは`fork`でaddress spaceを複製してから`exec`で置き換えますが、MiniOSは`fork`を持ちません。
`spawn`はpathを受け取り、そのELFから新しいaddress spaceを一から作ります。

`waitpid`は`read`と同じく、条件が満たされるまで`sepc`をecallへ戻して呼び出し側をblockし、再開時に同じsystem callをやり直す規約に従います。

## 実装

### 番号とdispatch

[`dispatch_syscall`](../../kernel/src/user/syscall/dispatch.rs)は`a7`の番号（[`abi/src/syscall.rs`](../../abi/src/syscall.rs)の`SyscallNumber::Getpid`、`Spawn`、`Waitpid`、`Exec`、`Kill`）を`dispatch_getpid`、`dispatch_spawn`、`dispatch_waitpid`、`dispatch_exec`、`dispatch_kill`へ振り分けます。

`dispatch_spawn`と`dispatch_exec`は、process生成やimage差し替えの前に`copy_user_path`でpathを検証します。
長さ0か`MAX_PATH_LEN`（256）超は`EINVAL`、読めないuser rangeは`EFAULT`、UTF-8でないpathは`EINVAL`です。
検証を通ったpathだけが`ControlSource`の`spawn`や`exec`へ渡り、kernel側の実装は[`kernel/src/control.rs`](../../kernel/src/control.rs)にあります。

### spawnとpid採番

`spawn`の実装は、storage sessionの`open_file`でfileを開き、`FatElfSource`としてloaderへ渡します。
`FatElfSource`は[`ElfSource`](../../kernel/src/elf/load.rs)を実装し、loaderが求めたoffsetを`read_range`で読みます。
loaderはheader、program header表、`PT_LOAD`のbyteだけを1 pageずつ読むため、debug情報を含めて約100 KBあるguest ELFのうち、kernel heapに置くのは数KBのbufferだけです。
不在pathは`ENOENT`、directoryは`EISDIR`となり、`fat_errno`がFAT32のerrorをerrnoへ写します。
読み込み中のdisk I/Oが完了待ち（`WouldBlock`）になった場合は、組みかけのimageを回収してから`EAGAIN`でcallerを`BlockedOnIo`へ移し、syscallのやり直しでimageを最初から組み直します。
process名はargvを渡せば`argv[0]`、渡さなければpathのbasenameです。
どちらも`Process`が所有する`String`として確保し、processのdropで解放します。

ELFからprocessを組み立てるのは[`Process::spawn`](../../kernel/src/process/mod.rs)です。
user imageの読み込み、kernel trap stackの確保、`argv`の書き込み、初期`UserContext`の構築を順に行い、途中で失敗すれば確保済みのframeをすべて返します。
ELFとして受理できないfileは`SpawnError::Load`として`EINVAL`、frame不足などそれ以外の失敗は`ENOMEM`になります。
組み立てたprocessは`Box`に入れて返し、tableへの登録から回収まで同じheap上の位置に置いたまま受け渡します。

組み立てたprocessは[`ProcessTable::insert`](../../kernel/src/process/mod.rs)で登録され、ここで初めてpidが決まります。
`insert`は`next_pid`を返してから1増やすだけで、終了したpidを再利用しません。
live processが`MAX_PROCS`（8）に達していると`insert`はprocessをそのまま返し、呼び出し側が`reclaim`でframeを回収してから`ENOMEM`を返します。

`getpid`は[`kernel/src/main.rs`](../../kernel/src/main.rs)の`current_pid`で、trap中のprocessのpidを返します。
単一imageのmanifestでは最初のprocessがpid 0、そこから`spawn`したchildがpid 1になります。

### spawnへのargv

`spawn`は`a2`と`a3`でchildのargvも受け取ります。
`a2`は`a3`個のentryの配列を指し、各entryは`SPAWN_ARG_LEN`（16）byteの`[pointer: u64, length: u64]`です。
文字列はpathと同じくpointerと長さの組で渡すため、user memory上でNUL終端する必要はありません。

`dispatch_spawn`はpathの次に`copy_spawn_argv`を呼び、entry配列と全文字列をkernelのheapへcopyしてから`ControlSource`の`spawn`へ`&[&str]`として渡します。
上限はmanifest経路と同じ`ARG_MAX_COUNT`と`ARG_MAX_LEN`から決まり、`argc`は`SPAWN_MAX_ARGC`（17）以下、各文字列は256 byte以下です。
上限超過、NULを含む文字列、UTF-8でない文字列は`EINVAL`、読めないentry配列や文字列は`EFAULT`です。
検証もcopyもprocess生成より前に終えるため、失敗したspawnはframeもpidも消費しません。

kernel側の`spawn`は`argv[0]`を`Process::spawn`の`name`へ、残りを`arguments`へ渡します。
`Process::spawn`はmanifest経路と同じ`write_initial_argv`で初期スタックを組むため、childから見た`a0`と`a1`の形はmanifestで起動したprocessと区別できません。
`a3`が0なら`a2`は読まず、childは以前と同じくpathのbasenameだけを`argv[0]`に持ちます。
argv導入前のguestは`a2`と`a3`へ0を渡していたため、そのまま同じ結果になります。

### fd tableの継承

`spawn_process`は、呼び出し側processの`file_fds_snapshot`を取り、childの初期fd tableとして`Process::spawn`へ渡します。
`FileFdTable`はfd 0、1、2のconsole entryを含む`Copy`な固定長配列（slotは19個）であり、snapshot後の`close`は親子で独立します。
file entryは`ProcessTable`のopen file tableを指すidだけを持つため、copy先も同じ`FileFd`を指し、offsetは親子で共有されます（[第22章](22-file-descriptors-and-pipes.md)のfd table）。
shellが`sh SCRIPT > FILE`でscriptを起動すると、script内のcommandはどれもこの共有された`FileFd`へ書くため、出力は前のcommandの続きに並びます。
親が`dup2`でfd 1をpipeへ差し替えてから`spawn`すれば、childの標準出力もそのpipeを指します。
pipe端もcopy先が同じpipe idを指すため、bufferは親子で共有されます。

`fcntl(fd, F_SETFD, FD_CLOEXEC)`で印を立てたslotは、snapshotへ写りません。
印は`FileFdTable`のslotごとのbit集合`cloexec`として持ち、entryには付けないため、`dup2`の複製先や再利用されたslotは印のない普通のfdとして始まります。
同じ印は`exec`の成功時にも使い、`exec_current_process`が新imageへ切り替えた後で`close_on_exec`が印のslotを閉じ、閉じたpipe端の待ち手を起こします。

### waitpidと終了台帳

manifest v2で複数のimageを実行する場合、ユーザー命令のfatal trapは対象タスクだけを終了code `70`（guestのpanicと同じ）で終了させます。
`ProcExit`で通知し、終了台帳への記録、待機タスクの起床、ページとfdの回収を行うため、`waitpid`は`70`を一度だけ返します。
単一imageのfatal trapは従来どおり`GuestError`とpayload全体の異常終了になります。kernelの入出力・timerの失敗も全体の失敗として扱います。
`cargo xtask test proc-fault`は不正命令と未割り当てアドレスへのstore、待機後の`ECHILD`、正常タスクの継続とメモリ回収、および単一imageの異常終了をQEMUで確認します。


processが`exit`すると、run loopは`ProcessTable::record_exit`で`(pid, code)`を台帳へ記録し、`wake_on_exit`で待っているprocessを起こしてから、そのprocessを回収します。
台帳の上限は`MAX_PROCS`件で、超えると最古の記録を捨てます。

`waitpid`の本体は`wait_pid`です。
台帳に対象pidの記録があれば`take_exit`で消費してcodeを返し、なければ`ProcessTable::block_waitpid`へ進みます。
`block_waitpid`は自分自身と不在pidを`ECHILD`、wait連鎖が呼び出し側へ戻るcycleを`EINVAL`で拒否し、それ以外では呼び出し側を`BlockedOnPid(target)`へ移します。

blockした場合、`dispatch_waitpid`は`sepc`を4 byte戻して`SyscallFlow::Blocked`を返します。
対象が終了して`wake_on_exit`がprocessを`Runnable`へ戻すと、同じecallが再実行され、今度は台帳からcodeを得ます。
run loopは`Blocked`を受けると`block_on_stdin`を呼びますが、この関数はrunnableのときだけ遷移するため、`BlockedOnPid`は上書きされません。
MiniOSのprocessには親子関係の記録がなく、liveなpidであれば自分以外のどのprocessでも待てます。
manifest v2で起動したtask同士が互いの終了codeを回収できるのは、この仕様によるものです。

### killと`Killed` mark

`kill(pid)`は対象の`ProcessState`を`Killed`へ書き換えるだけで戻り、呼び出し側はblockしません。
自分自身への`kill`は`exit`の役目として`EINVAL`、存在しないpidは`ECHILD`、tableに残る間の再`kill`は冪等に0を返します。

trap窓の内側で`Vec::remove`すれば要素がずれて、dispatch中のprocessを指す`CURRENT_PROC`やfd走査中のpointerが別要素を指します。
そのため`ProcessTable::mark_killed`はmarkだけを行い、run loopは各巡回の先頭で`killed_pids`を集めてから`complete_process`を呼びます。
回収は`exit`やfatal trapと同じ経路を通るため、終了code`EXIT_CODE_KILLED`（75、`'K'`）の台帳記録、`ProcExit` frame、`wake_on_exit`での`BlockedOnPid`とpipe waiterの起床、pageとfdの解放がすべて既存どおりに働きます。
`Killed`は`is_runnable`を満たさないためpick対象外であり、stdin・pid・pipe・timer待ちのprocessでも回収できます。
`cargo xtask test proc-kill`は、stdin待ちで止まった二つのvictimへのkill、waitpidでのcode75の回収と`ECHILD`、errno契約（self`EINVAL`・不在`ECHILD`・再kill`Ok`）をQEMUで確認します。
killerはkillの前に`procinfo`でprocess tableを読み、waiterが`waitpid`、victim二つがstdin待ち、自分が実行中としてpid順に並ぶことも確かめます。
waiterが`waitpid`を呼ぶ前や、victimが`r1`を書いてからstdin待ちへ入る前にtimerでpreemptされると、killerが先に走ってもその相手はrunnableのまま残ります。
そのためkillerは、全員が待ちへ入るまで`yield`で順番を譲ってから表を確かめます（上限64回）。

### exec

[`Process::exec`](../../kernel/src/process/mod.rs)は、新しいimageの読み込みと`argv`の書き込みをすべて終えてから旧imageと交換します。
交換前に失敗すれば旧imageには触れず、呼び出し側はerrnoを受けて元のprogramのまま動き続けます。
成功時はpid、kernel trap stack、fd tableを引き継ぎ、address space、`user_satp`、process名だけを新しくします。
引き継いだtrap stackのguard pageは、新しいaddress spaceのidentity mappingからも外します。

trap handlerの実行窓ではまだ旧imageのpage tableが`satp`に載っているため、旧imageはその場では解放できません。
`exec`は旧imageを`retired_image`へ退避し、`dispatch_exec`はtrap slotの`UserContext`を新imageの初期contextで上書きして`SyscallFlow::Exec`を返します。
run loopはkernel `satp`へ戻った後に`take_retired_image`で旧imageを取り出して`destroy`し、processはrunnableのまま次のdispatchで新imageのELF entryから走ります。

### user shellのpipeline

ここまでのsystem callを組み合わせると、kernelを変えずにuser modeのshellを書けます。
[`guest/src/bin/sh/main.rs`](../../guest/src/bin/sh/main.rs)は、FAT32 diskへ置く`SH.ELF`としてstdinを1行ずつ読みます。
syscallを呼ばない行の組み立てと字句・構文の解析は[`syntax.rs`](../../guest/src/bin/sh/syntax.rs)へ分けてあり、host上の`cargo test -p minios-guest --lib`が検査します。
`|`で区切った最大7個のcommandをpipelineとして起動し、最初のcommandには`< file`、最後のcommandには`> file`を付けられます。
どのcommandにも、標準エラーのredirectを一つ付けられます。
`2> file`はそのcommandの標準エラーをfileへ書き、`2>&1`は標準出力と同じ行き先へ向けます。
`grep x nosuch.txt 2>&1 | wc`では、`grep`のerrorの行がpipeを通って`wc`に数えられます。
最後のcommandには、標準出力を標準エラーへ向ける`>&2`も付けられ、scriptからerrorの行を出すのに使えます。
`1>`と`1>&2`は、`>`と`>&2`と同じ意味です。
fd番号として読むのは語の先頭にある`1>`と`2>`だけで、`2 > x`のように空白を挟んだ`2`や、`a2>x`の`a2`は語のままです。
`&`を伴う形は`2>&1`と`>&2`（`1>&2`）だけで、`>&1`のような形は構文errorです。
redirectは左から順に効きます。
`grep x f > out.txt 2>&1`は両方を`out.txt`へ書きますが、`grep x f 2>&1 > out.txt`の標準エラーは、`2>&1`の時点の標準出力であるconsoleへ出ます。
構文解析は`2>&1`と`>&2`を見た時点で、もう一方のfdの行き先（`Dest`）を写し取るため、この違いが生まれます。
commandを起動できなかったときのshell自身のerror（`not found`など）は、`2>`に関係なくshellの標準エラーへ出ます。
`/`を含まないcommand名`NAME`は`/BIN/NAME.ELF`（大文字）へ、`/`を含む語はそのままpathとして解決します。
built-inは`exit [code]`、`cd [dir]`、`pwd`、`true`、`false`、`wait [pid...]`、`kill pid...`の7つです。
1行には`;`、`&&`、`||`でpipelineを並べられます。
`;`は前の結果に関係なく、`&&`は直前の終了statusが0のときだけ、`||`は0以外のときだけ次のpipelineを実行し、3つは同じ優先度で左から順に評価します（`false && echo no || echo yes`は`yes`を出します）。
`split_list`が引用符の外の区切りで行を分け、`check_list`が全部を構文検査してから実行するため、構文errorのある行は1つも起動しません。
`2>&1`と`>&2`のように`>`の直後にある`&`は区切りとして扱わないため、`cmd 2>&1 &`は`2>&1`を付けたpipelineのbackground起動になります。
引用符で囲まない語`$?`は直前の終了statusの10進数へ置き換わり、`'$?'`は文字のまま残ります。
引用符の外で語の先頭（行頭か、空白、tab、`;`、`&`、`|`、`<`、`>`の直後）にある`#`から行末まではcommentとして読み飛ばします。
`echo a#b`のように語の途中にある`#`と、引用符の中の`#`は文字のまま残ります。

末尾か区切りの位置の`&`は、そのpipelineをbackgroundで起動して待たずに次へ進みます（`sleep 1 & echo now`）。
shellは起動したpidを`Jobs`へ記録し、built-inの`wait`が起動順にまとめて`waitpid`します。
引用符で囲まない語`$!`は最後にbackgroundで起動したpidへ置き換わり、`wait $!`はそのprocessだけを待って終了codeを`$?`に残します。
built-inの`kill`は`kill` syscallで終了を要求するため、`sleep 5 & kill $!; wait $!; echo $?`は`EXIT_CODE_KILLED`の`75`を出します。
`kill`をshellのbuilt-inにしているのは、別processのtoolにすると、killされたprocessの回収とtoolの終了のどちらが先にframeへ並ぶかがscheduleで変わるためです。
`ps`は`procinfo`でprocess tableを読み、pid・状態・名前を1行ずつ出します。
状態は読んだ瞬間のものなので、`ps`がshellより先に走れば、shellはまだ`waitpid`へ入っておらず`run`と表示されます。
`-i`の対話shellは、起動したpipelineの最後のpidを`[pid]`としてstderrへ出します。
backgroundのcommandがconsoleを読むと、shellと次の行を取り合ってしまいます。
そこで`< file`の無いbackground pipelineには、write端を閉じたpipeのread端をstdinとして渡し、読めばすぐEOFになるようにします（Unixのshellが`/dev/null`を渡すのと同じ目的です）。
`cd`のようなbuilt-inはshell自身の状態を変えるため、backgroundでは起動できません。
MiniOSには`waitpid`のnon-blockingな形が無いので、終わったbackground processも`wait`までは記録に残り、記録できるのは16個までです。
作業directoryはkernelがprocessごとに持ち（`Process::cwd`）、`chdir`と`getcwd`で読み書きします。
pathを受けるsyscallは[`kernel/src/path.rs`](../../kernel/src/path.rs)の`resolve`で相対pathを作業directoryと連結し、`.`と`..`を解決してからFAT32 layerへ渡します。
`spawn`したchildは呼び出し側の作業directoryを引き継ぐため、`cd work`の後の`ls`や`cat a.txt`は`work`の中で動きます。
shellはcommandを`/BIN/NAME.ELF`という絶対pathへ解決するので、作業directoryを変えてもtoolは見つかります。
`cd`と`pwd`は1段のcommandでredirect（`2>`や`>&2`も含む）がない場合だけbuilt-inとして扱います。
起動されるtoolは[`cat.rs`](../../guest/src/bin/cat.rs)、[`wc/main.rs`](../../guest/src/bin/wc/main.rs)、[`echo.rs`](../../guest/src/bin/echo.rs)と、file操作の[`ls.rs`](../../guest/src/bin/ls.rs)、[`mkdir.rs`](../../guest/src/bin/mkdir.rs)、[`rmdir.rs`](../../guest/src/bin/rmdir.rs)、[`rm.rs`](../../guest/src/bin/rm.rs)、[`mv.rs`](../../guest/src/bin/mv.rs)、[`cp/main.rs`](../../guest/src/bin/cp/main.rs)、実時刻を出す[`date.rs`](../../guest/src/bin/date.rs)、指定した秒数だけ待つ[`sleep.rs`](../../guest/src/bin/sleep.rs)、process一覧を出す[`ps.rs`](../../guest/src/bin/ps.rs)、先頭の行だけを出す[`head/main.rs`](../../guest/src/bin/head/main.rs)、末尾の行だけを出す[`tail/main.rs`](../../guest/src/bin/tail/main.rs)、行を並べ替える[`sort/main.rs`](../../guest/src/bin/sort/main.rs)、続く同じ行をまとめる[`uniq/main.rs`](../../guest/src/bin/uniq/main.rs)、文字列を含む行を選ぶ[`grep/main.rs`](../../guest/src/bin/grep/main.rs)です。
`wc [-l] [-w] [-c] [file...]`は引数のfile（なければstdin）の行数、単語数、byte数の合計を1行で出します。単語はfileの境界をまたがないため、合計はfileごとの数の和です。
`-l`、`-w`、`-c`を付けると、行数、単語数、byte数のうち選んだ数だけを出します。
`-cw`のように1語へまとめても構わず、flagを書いた順に関係なく、数は行数、単語数、byte数の順に並びます。
引数の読み方と数え方は[`count.rs`](../../guest/src/bin/wc/count.rs)へ分けてあり、`syntax.rs`と同じくhost上の`cargo test -p minios-guest --lib`が検査します。
`head [-n lines] [file...]`は引数のfile（なければstdin）の先頭`lines`行（既定は10行）を出し、fileが2個以上なら各fileの前に`==> 名前 <==`の見出しを付けます。必要な行を出したら残りは読みません。引数の読み方は`tail`と共有する[`options.rs`](../../guest/src/bin/head/options.rs)へ、行の切り出しは[`lines.rs`](../../guest/src/bin/head/lines.rs)へ分けてあり、どちらも`cargo test -p minios-guest --lib`が検査します。
`tail [-n lines] [file...]`は同じ引数を取り、最後の`lines`行を出します。
最後の行は入力の終わりまで決まらないため、`head`と違って入力をEOFまで読みます。
読みながらその時点の最後の`lines`行より前を捨てるので、残す量は最後の行と1回のreadの分に収まります。
残す行の合計が64 KiBを超えたときは、超えた分を先頭から捨てて先頭が欠けたことを覚えておき、後の行が来て欠けた行が最後の`lines`行から外れれば元に戻ります。
EOFでもまだ欠けていれば、最後の`lines`行は出せないため、stderrへ1行出してそのfileを飛ばします。
行の残し方は[`tail/lines.rs`](../../guest/src/bin/tail/lines.rs)にあり、`Vec`を使うため`tail`は`SbrkAllocator`をglobal allocatorにします。
`sort [-r] [-u] [file...]`は、引数の全てのfile（なければstdin）の行をつなぎ、byte順に並べて出します。
`-r`は逆順に並べ、`-u`は並べた後に同じ行を1行にまとめます。`-ru`のように1語へまとめても構いません。
行は改行を除いた中身で比べるため、`a`は`a b`より前に来ます。
改行で終わらないfileの最終行も1行と数え、次のfileの先頭の行とはつながりません。出力では改行を付けます。
並べるには全ての行が要るため、`tail`と違って入力を捨てられず、合計は64 KiBまでに限ります。
上限を超える入力と開けないfileは、何も出さずにstderrへ1行出して2で終わります。
引数の読み方と行の並べ方は[`sort/lines.rs`](../../guest/src/bin/sort/lines.rs)にあり、これも`cargo test -p minios-guest --lib`が検査します。
`uniq [-c] [file]`は、file（なければstdin）の続く同じ行を1行にまとめて出し、`-c`なら各行の前に続いた回数を7桁の右寄せと空白1個で付けます。
間に別の行があれば同じ行でもまとめないため、入力全体で同じ行を数えるには`sort`の後に置きます。
行が続くかは次の行を見るまで決まらないため、出力は入力より1行遅れます。
`sort`と違って持つのはまとめている行と読みかけの行だけなので、上限は入力の合計ではなく1行ごとの64 KiBです。
出力は4 KiB溜まるごとと入力の終わりに書きます。
1行が上限を超えたときは、それまでにまとめた行を書いてからstderrへ1行出して1で終わります。
開けないfileも1で終わり、2個目のfileのような読めない引数には使い方を出して2で終わります。
引数の読み方と行のまとめ方は[`uniq/lines.rs`](../../guest/src/bin/uniq/lines.rs)にあり、これも`cargo test -p minios-guest --lib`が検査します。
`grep [-v] pattern [file...]`は、引数のfile（なければstdin）からpatternを含む行を選んで出し、`-v`なら含まない行を選びます。
patternは正規表現ではなく、byte列としてそのまま探します。
fileが2個以上なら各行の前に`名前:`を付けます。
選んだ行があれば0、なければ1で終わり、開けないfileや512 byteを超える行があれば2で終わります。
readの区切りにまたがる行の組み立てと行の選び方は[`select.rs`](../../guest/src/bin/grep/select.rs)へ分けてあり、これも`cargo test -p minios-guest --lib`が検査します。
`cp <from> <to>`はfileの内容を写し、`<to>`が既存のdirectoryなら、その中へ`<from>`と同じ名前で写します。
内容は複製先と同じdirectoryの一時file（`CP<pid>.TMP`）へ書き、最後に`rename`で複製先を置き換えます。
複製先を直接`create`すると、`cp a.txt ./a.txt`のように`<from>`と同じfileを指していた場合に、`create`の切り詰めで読む前の内容を失うからです。
MiniOSの`Stat`はinode番号のようなfileの同一性を持たず、`./`を含むpathや8.3 aliasもあるため、名前を比べても同じfileかどうかは確かめられません。
途中で失敗したときは一時fileを消すので、複製先は元のまま残ります。
置き換えは`rename`なので、複製先を開いていたfdは`unlink`と同じく失効します。
pathの組み立ては[`paths.rs`](../../guest/src/bin/cp/paths.rs)へ分けてあり、これも`cargo test -p minios-guest --lib`が検査します。
file操作のtoolはそれぞれ`readdir`、`mkdir`、`rmdir`、`unlink`、`rename`を1回ずつ呼ぶだけの薄いprogramで、`ls`はdirectoryの名前に`/`を付けます。
`ls -l`は`DirEnt`の`size`と`mtime`から`- 18 1980-01-01 00:00 HELLO.TXT`の形の行を作り、fileを指す引数には`stat`の値を使います。
`"…"`か`'…'`で囲んだ語は、中の空白や`|`、`<`、`>`を文字として含む1語になるため、LFNの`"my notes.txt"`のような名前もtoolへ渡せます。
escapeはなく、引用符は語の全体を囲む必要があります。閉じていない引用符や`a"b"`のような語の途中の引用符は構文errorで、何も起動しません。

引用符で囲まないcommandの語の最後の要素が`*`（0文字以上の任意の文字列）か`?`（任意の1文字）を含めば、shellはその要素に合うdirectoryのentryを名前順に並べた語へ展開します。
`echo DOCS/*.TXT`は`echo DOCS/LINES.TXT DOCS/NOTE.TXT`になり、`ls *.txt`は空白を含む`Long File Name.txt`も1語のまま`ls`へ渡します。
FAT32の名前の照合に合わせて大文字と小文字は区別せず、`.`で始まる名前はpatternも`.`で始まるときだけ合います。
合う名前が無い語はそのまま残り、`D*/NOTE.TXT`のように最後の要素より前にある`*`と`?`と、redirectのfile名は展開しません。
引用符で囲んだ語は`parse`の後では見分けられないため、`parse`が語ごとに展開するかどうかの印（`Stage::is_glob`）を付けます。
引用符で囲まない`$1`の値が`*`を含む場合も、置き換えた後の語に印が付きます。
directoryを読んで名前を集めるのはshellのbinの`expand`で、built-inの判定より前に展開するため、`cd D*`は`cd DOCS`として動きます。
集める名前の数は前もって分からないため、shellはここだけguest libraryの`SbrkAllocator`のheapから`Vec`を使います。
展開でcommandの語が`SPAWN_MAX_ARGC`（17個）を超えれば、何も起動せずに`sh: too many arguments after expansion`を出して2を返します。
patternを照合する`glob_matches`も`syntax.rs`にあり、`cargo test -p minios-guest --lib`が検査します。

MiniOSには`fork`がないため、childのfd 0、1、2を差し替える場所はshell自身のfd tableです。
shellは起動時にconsoleのfd 0、1、2を`dup2`でtable末尾の3個へ退避し、各commandを次の手順で起動します。
redirect先のfileは、最初のcommandを起動する前にまとめて開くため、一つでも開けなければ何も起動しません。

1. 前段のpipeのread端か`< file`のfdがあれば、`dup2`でfd 0へ付け替えます。
2. 後段があれば`pipe`を作り、write端を`dup2`でfd 1へ付け替えてから元のwrite端のfdを閉じます。
3. `2> file`か`2>&1`があればfd 2を、最後のcommandで`> file`か`>&2`があればfd 1を、構文解析で決めた行き先へ`dup2`で付け替えます。
4. `spawn`し、childへこの時点のfd tableの複製を渡します。
5. 退避しておいたconsoleでfd 0、1、2を戻します。この`dup2`がshellの持っていたpipeのwrite端を閉じるため、write端を持つのは書き手のchildだけになります。

pipeのEOFは全processのfd tableからwrite端が消えたときに決まるため、手順2と5でshellのwrite端を残さないことが必須です。
一つでも残っていれば、読み手のchildは書き手が終了してもEOFを得られず、shellの`waitpid`とともに止まります。
`2>&1`で次段へのpipeをfd 2にも付けた場合は、手順5でfd 2も戻さなければwrite端が残ります。
shellは退避したconsole、pipeの両端、redirect先のfdへclose-on-execの印を立てるため、childへ渡るのは手順1から3で付け替えたfd 0、1、2だけです。
印がなければ、書き手のchildは次段へのpipeのread端も3以上のfdで継承し、読み手が先に終了しても自分のread端が残るため`EPIPE`を受け取れません。

読み手が先に終わる例が`head`です。
`cat DOCS/LINES.TXT | head -n 2`では、`head`は2行を書いた時点で残りを読まずに終了します。
`LINES.TXT`は900 byteあり、pipeの容量（256 byte）に`head`が1回のreadで受け取る量（最大256 byte）を足しても収まりません。
このため`cat`は書き終える前に、満杯のpipeでblockするか、`head`の終了後の`write`で`EPIPE`を受け取ります。
blockしていた場合も、`head`の終了で`wake_on_exit`が`cat`を起こし、やり直した`write`が`EPIPE`になります。
Unixではこの書き手を`SIGPIPE`の既定動作が終わらせますが、MiniOSにはsignalがありません。
代わりにguest libraryの`print!`系macroと`io::write_stdout`が、`EPIPE`を受け取るとpanicせずに`BROKEN_PIPE_EXIT`で静かに終了します。
値の141は、Unixのshellが`SIGPIPE`で終わったprocessへ付ける128+13に合わせています。
`cat`もstdoutへは`io::write_stdout`で書くため、stderrへpanicの内容を出さずに141で終わります。
pipelineの終了statusは最後のcommandの終了codeなので、続けて`echo $?`を実行すると`head`の`0`が出ます。

全員を起動してから、shellは起動順にpidを`waitpid`し、最後のcommandの終了codeを覚えます。
前段が後段より先に終わるとは限りませんが、終了したprocessの記録は台帳に残るため、順に待てば全員を回収できます。
pipelineの段数はshellを含めて`MAX_PROCS`（8）に収まる7個までで、8個以上の行は何も起動せずに構文errorとして拒否します。
1行は改行を除いて`LINE_MAX`の256 byteまでです。超えた行は改行（改行のない最終行ならEOF）まで読み捨て、何も起動せずに標準エラーへ1行出します。
`spawn`の失敗は、不在pathの`ENOENT`を`not found`、table満杯やframe不足の`ENOMEM`をprocess枠かmemoryの不足として標準エラーへ1行出し、次の行へ進みます。
2段目以降で失敗した場合、前段のpipeのread端を持つのはshellだけなので、shellはそのfdを閉じてから待ちます。
前段の書き手はbufferが満杯になっても止まらず、次の`write`で`EPIPE`を受け取ります。

`sh FILE`は、stdinの代わりに`FILE`を1行ずつ読んで実行します。
shell自身も`BIN/SH.ELF`としてdiskに置くため、user shellで`sh DOCS/DEMO.SH`と打つと、子のshellがscriptを実行します。
子のshellはscriptのfdにclose-on-execを立てるので、scriptから起動したcommandはscriptのfdを継承せず、stdinは子のshell自身のstdin（ここではconsole）のままです。
fileの終わりでは最後の終了statusで終了するため、scriptの結果は親のshellの`$?`に残ります。
stdinを読むshellがEOFで常に0を返すのとはここが違います。
`exit`の行に来れば、その後ろの行は読まずに終了します。
開けないfileは`sh: nosuch.sh: cannot open (errno -2)`のように標準エラーへ1行出し、`not found`と同じ127で終わります。
directoryを渡した場合も`open`が`EISDIR`（-21）で失敗するため、同じ形で終わります。
子のshellもprocess tableを1つ使うため、shellから起動したscriptのpipelineは6段までです。

`sh FILE arg...`のようにfileの後ろへ置いた引数は、scriptの中で引用符で囲まない語`$1`から`$9`に、その個数は`$#`に、fileのpathは`$0`に置き換わります。
stdinを読むshellでは`$0`は`sh`、`$#`は`0`です。
`-i`はfileより前に置いた場合だけoptionとして読み、fileより後ろの語は全てscriptの引数です。
無い番号の`$N`は、値の無い`$!`と同じく語ごと消えます。
ただし`echo hi > $1`のredirect先が消えると書き込み先が決まらないため、その行は何も起動せずに`sh: ambiguous redirect`を出して2を返します。
構文検査の`check_list`は、どの特殊parameterにも値がある`CHECK_PARAMS`で行を解析するため、実行時の値で検査の結果は変わりません。

## 実行と確認

guestは[`guest/src/bin/file_spawn.rs`](../../guest/src/bin/file_spawn.rs)、[`file_waitpid.rs`](../../guest/src/bin/file_waitpid.rs)、[`file_exec.rs`](../../guest/src/bin/file_exec.rs)、[`file_fdinherit.rs`](../../guest/src/bin/file_fdinherit.rs)です。
これらのguestがchildとして起動するELFは、[`xtask/src/disk.rs`](../../xtask/src/disk.rs)がdisk imageへ書く手書きの最小ELFです。
`DOCS/CHILD.ELF`は`spawn-child`を書いてから`getpid`の値に41を足した値で`exit`し、`DOCS/FDCHILD.ELF`はfd 3から13 byteを読んでstdoutへ写します。

`spawn`と`getpid`のend-to-end実行は次のコマンドです。

```console
$ cargo xtask test file-spawn
...
MiniOS payload: ok code=42
...
summary: PASSED all 1 phases (elapsed: ...)
```

guestは`getpid`が0、`spawn("DOCS/CHILD.ELF")`が1を返すことと、不在path、directory、非ELF file、長さ0のerrnoを確かめます。
host harnessはstdoutに`spawn-child`と`spawn verified`の両方があること、Exit codeが42と42の二つであることを検証します。

`waitpid`の実行は次のコマンドです。

```console
$ cargo xtask test file-waitpid
...
MiniOS payload: ok code=42
...
summary: PASSED all 1 phases (elapsed: ...)
```

親は`waitpid(1)`でblockするため、childの`spawn-child`とExit(42)が必ず親の`waitpid verified`とExit(42)より先に出ます。
harnessはReadyからdiagnosticまでのframe列を完全一致で照合し、順序そのものをblockingの証拠にします。

`exec`の実行は次のコマンドです。

```console
$ cargo xtask test file-exec
...
MiniOS payload: ok code=41
...
summary: PASSED all 1 phases (elapsed: ...)
```

guestは`ENOENT`、`EISDIR`、`EINVAL`、null pointerの`EFAULT`、長さ0の`EINVAL`を確かめてから`DOCS/CHILD.ELF`へ`exec`します。
差し替え後のimageが`spawn-child`を出し、pid 0を保ったまま`getpid()+41`の41で終了します。
終了codeが42ではなく41であることが、`exec`がpidを引き継いだ証拠です。

fd継承の実行は次のコマンドです。

```console
$ cargo xtask test file-fdinherit
...
MiniOS payload: ok code=42
...
summary: PASSED all 1 phases (elapsed: ...)
```

親は`DOCS/NOTE.TXT`をfd 3で開き、`lseek`でoffset 4へ進めてから`DOCS/FDCHILD.ELF`を`spawn`します。
childはfd 3から` inside docs\n`の13 byteを読んでstdoutへ写し、harnessはこのframeが親の`fd-inherit verified`より先に出る列を完全一致で照合します。
親は`waitpid`の後に同じfdから同じ13 byteを読み直し、childのreadが親のoffsetを動かしていないことを確かめます。
続けて親はfd 3へ`FD_CLOEXEC`を立てて同じchildをもう一度`spawn`し、fd 3を継承しなかったchildが`read`に失敗して70で終わることを`waitpid`で確かめます。

argvの受け渡しは次のコマンドで確かめます。

```console
$ cargo xtask test spawn-args
...
MiniOS payload: ok code=42
...
summary: PASSED all 1 phases (elapsed: ...)
```

guestは[`guest/src/bin/spawn_args.rs`](../../guest/src/bin/spawn_args.rs)です。
childの`DOCS/ECHO.ELF`は手書きではなく、argvを順にstdoutへ書く`minios-guest`をbuildしたELFで、harnessがdisk imageの連続clusterへ置きます。
親はまず`argc`の上限超過と長すぎる文字列の`EINVAL`、null pointerのentry配列と読めない文字列の`EFAULT`を確かめます。
続いて`argc`が0のspawnでchildが`ECHO.ELF`だけを書くこと、`echoargs`、`alpha`、`beta gamma`を渡したspawnでその3個が順に届くことを示します。
失敗したspawnがpidを消費していれば2個のchildはpid 1と2にならず、親は70で終了します。
harnessはframe列を完全一致で照合し、最後のdiagnosticで全frameの回収も確かめます。

user shellは次のコマンドで確かめます。

```console
$ cargo xtask test user-shell
...
MiniOS payload: ok code=0
...
summary: PASSED all 1 phases (elapsed: ...)
```

harnessは`SH.ELF`をboot payloadにし、build済みのtool（`xtask/src/guest.rs`の`SHELL_TOOLS`）をdisk imageの`BIN`へ置いてから、次のscriptをStdin frameで送り、最後にEOFを送ります。

```text
echo hello world
cat HELLO.TXT
cat HELLO.TXT | wc
echo redirected > out.txt
cat out.txt
ls -l HELLO.TXT out.txt DOCS/NOTE.TXT
wc < HELLO.TXT
wc HELLO.TXT DOCS/NOTE.TXT
wc -l DOCS/LINES.TXT; wc -cw HELLO.TXT; wc -c -l < DOCS/NOTE.TXT
ls /BIN | wc -l
wc -x; echo $?; wc -- -l; echo $?
echo a b c | cat | wc
echo a b c | cat | cat | cat | cat | cat | wc
echo a | cat | cat | cat | cat | cat | cat | wc
head -n 2 DOCS/LINES.TXT
head < HELLO.TXT
head -n 1 HELLO.TXT DOCS/NOTE.TXT
cat DOCS/LINES.TXT | head -n 2; echo $?
ls -l DOCS BIN | head -n 1
head -n x
tail DOCS/LINES.TXT; cat DOCS/LINES.TXT | tail -n 2
tail -n 1 DOCS/LINES.TXT DOCS/NOTE.TXT nosuch.txt; echo $?
tail -n 0 HELLO.TXT; tail -n
cat DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT | tail -n 500 | wc
grep note DOCS/NOTE.TXT
grep vir < HELLO.TXT
grep o HELLO.TXT DOCS/NOTE.TXT
grep -v line DOCS/LINES.TXT; echo $?
grep 05 DOCS/LINES.TXT | wc
grep x nosuch.txt; echo $?
grep
sort DOCS/NOTE.TXT HELLO.TXT; sort -r HELLO.TXT DOCS/NOTE.TXT
cat DOCS/NOTE.TXT HELLO.TXT DOCS/NOTE.TXT | sort -u
sort -ru DOCS/LINES.TXT DOCS/LINES.TXT | head -n 2
cat DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT > big.txt
sort big.txt big.txt big.txt big.txt big.txt big.txt big.txt big.txt big.txt big.txt; echo $?
sort HELLO.TXT nosuch.txt; echo $?; rm big.txt; sort -x
cat DOCS/NOTE.TXT DOCS/NOTE.TXT HELLO.TXT DOCS/NOTE.TXT | uniq
cat DOCS/NOTE.TXT DOCS/NOTE.TXT HELLO.TXT DOCS/NOTE.TXT | uniq -c
sort DOCS/LINES.TXT DOCS/LINES.TXT | uniq -c | head -n 2
cat DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT DOCS/LINES.TXT | uniq | wc
uniq -c HELLO.TXT; uniq nosuch.txt; echo $?; uniq a b; echo $?
grep x nosuch.txt 2> err.txt | wc; cat err.txt
grep x nosuch.txt 2>&1 | wc
echo to stderr >&2
grep x nosuch.txt 2>&1 > out2.txt; cat out2.txt; rm err.txt out2.txt
ls *.txt; echo DOCS/*.TXT; cat DOCS/N?TE.TXT
echo '*.TXT' *.xyz; cd D*; pwd; cd /
echo /BIN/* /BIN/*; echo $?
# comment only
echo a#b # trailing comment
sh DOCS/DEMO.SH; echo $?
sh DOCS/DEMO.SH > demo.txt; cat demo.txt; rm demo.txt
echo false > f.sh
sh f.sh; echo $?
rm f.sh
sh nosuch.sh
echo 'echo $0 $# $2 $3 $1' > a.sh
sh a.sh x 'y z'
echo 'echo hi > $1' > b.sh
sh b.sh got.txt; cat got.txt
sh b.sh; echo $?
rm a.sh b.sh got.txt
echo saved > notes.backup
cat notes.backup
echo "quoted words" > "my notes.txt"
cat 'my notes.txt'
rm "my notes.txt"
echo "a | b"
echo "oops
cd /（後ろを空白で埋めて256 byteにした行）
x…x（xを257個並べた行）
echo こんにちは > メモ.txt
ls
cat メモ.txt
rm メモ.txt
cp HELLO.TXT copy.txt; cp copy.txt ./copy.txt; cat copy.txt
cp copy.txt DOCS; cat DOCS/copy.txt; rm copy.txt DOCS/copy.txt
cp nosuch.txt copy.txt; echo $?
cp
mkdir work
mv notes.backup work/saved.notes
cd work
pwd
ls
cat saved.notes
rm saved.notes
cd ..
pwd
rmdir work
ls
cd nosuchdir
rm nosuch.txt
echo $?
false && echo no || echo yes
echo a; echo b
echo "a;b && c" '$?'
sleep 1 & echo now
wait
cat &
wait
cd / &
sleep 5 & kill $!; wait $!; echo $?
nosuch
x…x（xを257個並べ、改行のないままEOFになる最終行）
```

標準出力には`hello world`、`hello from virtio`、`1 3 18`、`redirected`、`ls -l`の3行、`1 3 18`、`2 6 35`が順に届きます。
続いて`wc -l`が`LINES.TXT`の行数の`100`を、`wc -cw`が単語数とbyte数の`3 18`を、`wc -c -l`が行数とbyte数の`1 17`を出します。
flagを書いた順に関係なく、数は行数、単語数、byte数の順に並びます。
`ls /BIN | wc -l`は`BIN`のtoolの数の`18`を出し、読めない引数の`wc -x`と、開けないfileを渡した`wc -- -l`の後の`echo $?`は`2`と`1`を出します。
その後に、pipelineの`wc`が出す`1 3 6`と`1 3 6`が届きます。
続いて`head`が出す`line 001`と`line 002`、`hello from virtio`、見出しを付けた`hello from virtio`と`note inside docs`、pipelineの`head`が出す`line 001`と`line 002`、`echo $?`の`0`、`ls -l DOCS BIN`の1行目が届きます。
`tail`は`line 091`から`line 100`までの10行、pipelineの`tail -n 2`が出す`line 099`と`line 100`、見出しを付けた`line 100`と`note inside docs`を出し、開けないfileがあった後の`echo $?`は`1`を出します。
出す行が無い`tail -n 0`は、長さ0のStdout frameも書かずに終わります。
`LINES.TXT`を5回つないだ入力から最後の500行を出す`tail -n 500`は、kernelが1回の`write`で受け取る4,096 byteを超える4,500 byteを分けて書き、後段の`wc`が`500 1000 4500`を出します。
`grep`は`note inside docs`、stdinから選んだ`hello from virtio`、名前を付けた`HELLO.TXT:hello from virtio`と`DOCS/NOTE.TXT:note inside docs`を出し、1行も選ばない`grep -v line`の後の`echo $?`は`1`を出します。
`grep 05 DOCS/LINES.TXT | wc`は、`line 005`と`line 050`から`line 059`までの11行を数えた`11 22 99`を出します。
`sort`は、fileの順に関係なく`hello from virtio`、`note inside docs`の順に出し、`-r`ではその逆順に出します。
`NOTE.TXT`を2回含むstdinの`sort -u`も、同じ2行を出します。
`sort -ru`は`LINES.TXT`を2回つないだ200行を100行にまとめて逆順に並べ、後段の`head -n 2`が`line 100`と`line 099`を出します。
900 byteの出力を書き切る前に`head`が終わるため、`sort`は`EPIPE`を受け取って141で終わります。
7,200 byteの`big.txt`を10回つないだ72,000 byteの入力は64 KiBを超えるため、`sort`は何も出さず、続く`echo $?`が`2`を出します。
開けないfileを含む`sort`も何も出さずに2で終わり、`echo $?`が`2`を出します。
`NOTE.TXT`、`NOTE.TXT`、`HELLO.TXT`、`NOTE.TXT`の順につないだ入力の`uniq`は、続く2行だけをまとめた`note inside docs`、`hello from virtio`、`note inside docs`を出します。
`uniq -c`は同じ3行の前に`      2`、`      1`、`      1`を付けます。
`sort`で`LINES.TXT`の同じ行を隣り合わせた`uniq -c`は各行を2回と数え、後段の`head -n 2`が`      2 line 001`と`      2 line 002`を出します。
1,700 byteの出力を書き切る前に`head`が終わるため、`uniq`は`EPIPE`を受け取って141で終わります。
`LINES.TXT`を5回つないだ入力では、各copyの最後の`line 100`と次の先頭の`line 001`が違う行なので500行が全て残ります。
`uniq`は4 KiBを超えた時点で1回書いてから残りを書き、後段の`wc`が`500 1000 4500`を出します。
`uniq -c HELLO.TXT`は`      1 hello from virtio`を出し、開けないfileの後と2個のfileを渡した後の`echo $?`は`1`と`2`を出します。
`2> err.txt`を付けた`grep`のerrorはfileへ入るためpipeには何も流れず、`wc`の`0 0 0`の後に`cat err.txt`がそのerrorの行を出します。
`2>&1`でerrorをpipeへ流した`wc`は`1 6 41`を出し、`2>&1 > out2.txt`の`grep`のerrorは元の標準出力であるconsoleへ出ます。
`ls *.txt`は`HELLO.TXT`、`Long File Name.txt`、`out.txt`を1行ずつ出し、`echo DOCS/*.TXT`は`DOCS/LINES.TXT DOCS/NOTE.TXT`を、`cat DOCS/N?TE.TXT`は`note inside docs`を出します。
`echo '*.TXT' *.xyz`は`*.TXT *.xyz`を出し、`cd D*`の後の`pwd`は`/DOCS`を出します。
展開で語が上限を超えた`echo /BIN/* /BIN/*`は何も起動せず、続く`echo $?`は`2`を出します。
commentだけの行は何も起動せず、`echo a#b # trailing comment`は`a#b`を出します。
`DOCS/DEMO.SH`は`script start`、`1 3 18`、`recovered`を出してから`exit 3`で終わり、`echo $?`が`3`を出します。
出力を`demo.txt`へredirectした2回目の実行では、続く`cat demo.txt`が同じ3行をまとめて出します。
`false`だけのscriptはEOFで`false`の終了statusを返すため、続く`echo $?`は`1`を出します。
引用符で囲んだ`'echo $0 $# $2 $3 $1'`は外のshellでは置き換わらずにそのまま`a.sh`へ書かれ、`sh a.sh x 'y z'`は無い`$3`を除いた`a.sh 2 y z x`を出します。
`$1`へredirectする`b.sh`は、`got.txt`へ書いた`hi`を続く`cat`で読み戻させ、`$1`の無い実行では`echo $?`が`2`を出します。
その後に`saved`、`quoted words`、`a | b`が順に届き、日本語の名前で作った`メモ.txt`を含むrootの一覧と`こんにちは`、`cp`で写した`copy.txt`と`DOCS/copy.txt`がそれぞれ出す`hello from virtio`、`cp nosuch.txt`の後の`echo $?`の`1`、続いて`pwd`の`/work`、作業directoryを一覧する`ls`の`saved.notes`、`saved`、`cd ..`の後の`pwd`の`/`、片付け後の`ls`が出すrootの一覧、`rm`の終了statusを出す`echo $?`の`1`、`yes`、`a`、`b`、`a;b && c $?`、backgroundの`sleep`より先に終わる`now`、killした`sleep`の終了code`75`が届きます。
標準エラーには、読めない引数の`wc -x`への`usage: wc [-l] [-w] [-c] [file...]`（終了code 2）、`--`の後ろの`-l`をfileの名前として開けなかった`wc`への`wc: -l: cannot open (errno -2)`（終了code 1）、8段のpipelineへの`sh: too many commands in a pipeline (max 7)`、`head -n x`への`usage: head [-n lines] [file...]`（終了code 2）、開けないfileを渡した`tail`への`tail: nosuch.txt: cannot open (errno -2)`（終了code 1）、行数の無い`tail -n`への`usage: tail [-n lines] [file...]`（終了code 2）、`grep x nosuch.txt`への`grep: nosuch.txt: cannot open (errno -2)`（終了code 2）、patternの無い`grep`への`usage: grep [-v] pattern [file...]`（終了code 2）、上限を超える入力への`sort: input exceeds 65536 bytes`（終了code 2）、開けないfileを渡した`sort`への`sort: nosuch.txt: cannot open (errno -2)`（終了code 2）、読めない引数の`sort -x`への`usage: sort [-r] [-u] [file...]`（終了code 2）、開けないfileを渡した`uniq`への`uniq: nosuch.txt: cannot open (errno -2)`（終了code 1）、2個のfileを渡した`uniq a b`への`usage: uniq [-c] [file]`（終了code 2）、`>&2`を付けた`echo`の`to stderr`、展開で語が上限を超えた`echo /BIN/* /BIN/*`への`sh: too many arguments after expansion`、存在しないscriptへの`sh: nosuch.sh: cannot open (errno -2)`（終了code 127）、redirect先の`$1`が無い`sh b.sh`への`sh: ambiguous redirect`（終了code 2）、閉じていない引用符への`sh: unterminated quote`、257 byteの行への`sh: line too long (max 256 bytes)`、`cp nosuch.txt copy.txt`への`cp: nosuch.txt: cannot open (errno -2)`（終了code 1）、引数の無い`cp`への`usage: cp <from> <to>`（終了code 2）、存在しないdirectoryへの`sh: cd: nosuchdir: cannot change directory (errno -2)`、`rm nosuch.txt`の`rm: nosuch.txt: cannot remove (errno -2)`（終了code 1）、`cd / &`への`sh: cd: built-in commands cannot run in the background`、`sh: nosuch: not found (errno -2)`、改行のないままEOFになる257 byteの最終行への2回目の`sh: line too long (max 256 bytes)`が届きます。
pipelineでconsoleへ書くのは最後のcommandだけで、そのcommandは前段が全員終了してwrite端が消えた後にEOFを読んでから出力します。
このため前段のExit frameは必ず最後のcommandの出力より前に並び、harnessはframe列を完全一致で照合できます。
前段より先に終わる`head`では順序が逆になり、`head`の出力とExit frameの後に、`EPIPE`を受け取った書き手の終了code 141のExit frameが並びます。
書き手は`head`のread端が消えた後にしか`EPIPE`を受け取れないため、この順序も2 hartで変わりません。
`tail`は`head`と違ってEOFを読んでから書くため、`cat DOCS/LINES.TXT | tail -n 2`は前段のExit frameが先に並ぶ通常の順になります。
`grep`も`head`と同じく、行を選ぶたびにEOFを待たずに書きます。
`echo a b c | grep b`のように`grep`を後段に置くと、`grep`の出力と前段のExit frameのどちらが先に並ぶかがscheduleで変わるため、scriptでは`grep`をpipelineの先頭に置くか、`<`でfileを読ませています。
EOFを読んだshellは0で終了します。

`cargo xtask run`は従来どおりkernel shellを起動します。
user shellを手元で対話的に試すには`cargo xtask sh`を使います。

```console
$ cargo xtask sh
MiniOS sched: spawned pid=0 name=sh
$ echo hi there
hi there
$ cat HELLO.TXT | wc
1 3 18
$ exit
```

`cargo xtask sh`はtestと同じ`SH.ELF`のboot payloadとdisk imageでQEMUを起動し、shellへ`-i`を渡してpromptを出させます。
[`xtask/src/console.rs`](../../xtask/src/console.rs)が端末から読んだbyte列を`Stdin` frameへ包み、UARTから届く`Stdout`と`Stderr` frameのpayloadを端末へ書き戻します。
端末でCtrl-Dを押すと長さ0の`Stdin` frame（EOF）が届き、shellは0で終了します。
Ready frameより前のfirmwareとkernelのboot logは表示せず、起動に失敗したときだけ標準エラーへ出します。

`cargo xtask sh`は既定で毎回新しいdisk imageを作り、終了時に消します。
`cargo xtask sh --disk work.img`のようにpathを渡すと、そのpathにimageが無ければ作り、あればそのimageを使い、どちらの場合も終了後に残します。
shellで作ったfileやdirectoryは、同じpathを渡した次の起動でも読めます。
大きさがMiniOSのimageと違うfileは、別のfileを壊さないよう使わずにerrorにします。
imageの`BIN`にあるtoolは作ったときのものなので、toolを作り直したら新しいpathを使うかimageを消してください。

`cargo xtask sh --smp 2`は同じshellを2 hartのQEMU `virt`で起動します（`--smp`には4までを指定できます）。
secondary hartもschedulerへ参加するため、pipelineの各commandやbackground jobが別々のhartで同時に走ります（[第24章](24-smp.md)）。
`--disk`と`--smp`は、どちらの順でも一緒に渡せます。

## よくある失敗

- `insert`の前にpidを使う：`Process::spawn`が返すprocessのpidは仮の`usize::MAX`で、実際のpidは`ProcessTable::insert`が採番します。
- table満杯の`Err`でprocessを捨てる：`insert`は拒否したprocessを返すため、`reclaim`でframeを回収してから`ENOMEM`を返します。
- `waitpid`のblock時に`sepc`を戻し忘れる：再開後にecallの次の命令へ進み、`a0`に終了codeが入らないまま続行します。
- 同じpidを二回`waitpid`する：台帳の記録は`take_exit`で一回だけ消費され、二回目は`ECHILD`です。
- `exec`の中で旧imageを`destroy`する：trap窓では旧page tableが`satp`に載っているため、解放はrun loopがkernel `satp`へ戻った後に行います。
- pipelineでshellのwrite端を残す：`spawn`の後にfd 1をconsoleへ戻さないと、shellがwrite端を持ち続けるため、読み手のchildはEOFを得られません。
- 継承したfdのoffsetが親子で独立すると考える：fd tableのslotはcopyですが、file entryは同じ`FileFd`を指すため、childの`read`や`write`は親のoffsetも進めます。親が同じ位置から読み直すには、`waitpid`の後に`lseek`で戻します。
- 行のどこにある`#`もcommentとして切る：`echo a#b`が`a`だけを出し、`echo "a # b"`は閉じていない引用符の構文errorになります。`#`がcommentを始めるのは、引用符の外で語の先頭にあるときだけです。
- 構文検査に実行時の特殊parameterを使う：`$1`の無い対話shellと同じ値で`check_list`を通すと、`echo hi > $1`のようなscriptの行は引数を渡しても構文errorになります。検査はどのparameterにも値がある`CHECK_PARAMS`で行い、値が無いときの扱いは実行時の`parse`に任せます。
- 引用符を外した後で展開する語を選ぶ：`parse`が返す語では`'*.TXT'`と`*.TXT`の区別が消えているため、引用符で囲んだ語まで展開されます。展開する語の印は、引用符の有無が分かる`parse`の中で付けます。
- `cp`で複製先を直接`create`する：`<from>`と同じfileだった場合、切り詰めで読む前の内容が消え、空のfileが残ります。一時fileへ写してから`rename`で置き換えます。
- pipelineの書き手で`write`の`EPIPE`を`unwrap`する：読み手が先に終わると、panicの内容がstderrへ出て70で終わります。stdoutへは`print!`系macroか`io::write_stdout`で書きます。

## 演習

[`kernel/src/process/tests/table.rs`](../../kernel/src/process/tests/table.rs)のhost testへ、`MAX_PROCS`件のprocessを`insert`した後の`insert`が`Err`でprocessを返し、空きを作った後の`insert`が以前より大きいpidを採番するtestを追加してください。
試験後は`cargo test -p minios-kernel process::tests --locked`を実行します。

[`guest/src/bin/file_exec.rs`](../../guest/src/bin/file_exec.rs)を変え、`DOCS/NOTE.TXT`を`open`してから`DOCS/FDCHILD.ELF`へ`exec`させてください。
`exec`がfd tableを引き継ぐなら、差し替え後のimageはfd 3の先頭13 byteである`note inside d`をstdoutへ出して42で終了します。
期待frame列と合わなくなるため`cargo xtask test file-exec`は失敗しますが、失敗時の診断に含まれる受信出力でこのstdout frameを確認できます。

[`guest/src/bin/cat.rs`](../../guest/src/bin/cat.rs)の`io::write_stdout`を`io::write_all(STDOUT, ...)`へ戻したとき、`cargo xtask test user-shell`の`cat DOCS/LINES.TXT | head -n 2`のframe列がどう変わるかを予想してください。
`write_all`は`EPIPE`を`Err`で返すだけで、`copy`の`?`と`main`の`unwrap`がそれをpanicへ変える点が手がかりです。
予想をtestの失敗時の診断で確かめてから、`io::write_stdout`へ戻します。

[`xtask/src/disk.rs`](../../xtask/src/disk.rs)の`DEMO_SH`から`exit 3`の行を消したとき、`sh DOCS/DEMO.SH; echo $?`の出力がどう変わるかを予想してください。
scriptを読むshellはEOFで最後に実行したcommandの終了statusを返し、最後の行は`echo not reached`になる点が手がかりです。
予想を`cargo xtask test user-shell`の失敗時の診断で確かめてから、元へ戻します。

[`guest/src/bin/sh/main.rs`](../../guest/src/bin/sh/main.rs)の`run`から、`spawn`の後にfd 2を戻す`dup2(SAVED_STDERR, STDERR)`を消したとき、`cargo xtask test user-shell`の`grep x nosuch.txt 2>&1 | wc`がどうなるかを予想してください。
`wc`がEOFを得るには、pipeのwrite端が全processのfd tableから消える必要がある点が手がかりです。
予想を確かめてから、元へ戻します。

[`guest/src/bin/sh/main.rs`](../../guest/src/bin/sh/main.rs)の`push_matches`で、名前順の位置へ挿し込む`names.insert`を`names.push`へ変えたとき、`cargo xtask test user-shell`のどの行の出力が変わるかを予想してください。
`readdir`はdirectoryのentryをdisk上の並び順に返し、fixtureの`DOCS`では`NOTE.TXT`が`LINES.TXT`より前に並ぶ点が手がかりです。
予想を確かめてから、元へ戻します。

## 次の章

[第24章「複数のhartでprocessを実行する」](24-smp.md)では、ここまでのprocessを複数のhartで同時に実行するため、secondary hartの起動、hartごとの状態、big kernel lock、IPIによるidleのhartの起床を追います。
