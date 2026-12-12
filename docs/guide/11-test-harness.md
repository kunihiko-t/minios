# 11. テストハーネスの仕組み

## 学習目標

`cargo xtask`をローカル開発とCIの共通入口にする理由を学びます。
読み終えると、ホスト単体テストとRISC-Vゲスト統合テストの違い、QEMUのマーカーモードと対話モード、時間切れになったプロセスの回収、対話記録の読み方を説明できるようになります。
`cargo xtask check`が実行する全段階の順序も確認します。

## 背景

カーネル本体はRV64GCとRV32IMのベアメタルターゲット向けに作る`no_std`バイナリーです。
一方、`xtask`は開発機のOS上で動く通常のRustプログラムで、CargoとQEMUを子プロセスとして起動します。
この章でいう**ホスト**は`xtask`を実行するmacOSまたはLinux、**ゲスト**はQEMUのRISC-V仮想機内で動くMiniOSです。
プロセスの終了ステータス、標準入力、標準出力、標準エラー、制限時間も使います。

## 実装

### `xtask`に開発コマンドを集める理由

Cargoは`cargo xtask ...`を、ワークスペース内の`xtask`バイナリーへ渡せます。
この小さなホスト用プログラムへ、環境診断、クロスビルド、QEMUの起動、検証順序を集約しています。
別のタスク実行ツールや、OSごとのシェルスクリプトは必要ありません。
公開しているコマンドは次の七系統です（`fuzz`は[CONTRIBUTING.md](../../CONTRIBUTING.md)で扱います）。

```text
cargo xtask setup
cargo xtask build
cargo xtask run
cargo xtask sh [--disk <path>] [--smp <1-4>]
cargo xtask bundle [--name <name>] [--arg <value>]... [--output <path>]
cargo xtask test [--smp <1-4>] [--repeat <n>] [all|boot|trap|timer|memory|vm|elf|user-entry|user-trap|user-syscall|user-exit|kernel-stack|fdt|heap|virtio|payload|payload-args|payload-stdin|file|file-fd|file-write|file-unlink|file-seek|file-rename|file-mkdir|file-spawn|file-waitpid|file-stat|file-readdir|file-exec|file-fdinherit|file-pipe|user-heap|user-sleep|user-dup|spawn-args|user-shell|sched|sched-io|sched-io-partial|irq-uart|irq-blk|net-arp|net-ping|net-udp|net-sock|proc-fault|proc-kill|stack-budget|shell|smp-boot|smp-timer|smp-ipi|smp-irq|smp-heap|smp-sched|smp-wake|smp-stack|smp-kill|smp-four]
cargo xtask check
```

`xtask`の内部から`cargo xtask`を再帰的に起動すると、検証が終わりません。
`check`は、書式、Clippy、ビルド、ホストテストなどCargoが担う操作だけをCargoの子プロセスへ渡します。
QEMUテストは`xtask`内のRust関数を直接呼びます。
この分担により、順序と失敗処理を一つの実行管理部へ集め、再帰呼び出しを防いでいます。

### ホストテストとゲストテストの役割

ハードウェアに依存しない処理は、ホスト上で速く細かく検査します。
対象は、シェルのパーサー、固定長の行バッファー、ティックから時間への変換、物理フレームアロケーター、Sv39のpage walk、ELFの検証と配置、`xtask`自身の引数解析とプロセス処理です。
通常のRustテスト名から失敗箇所を絞れるため、ロジックの不具合を調べるだけならQEMUを起動する必要はありません。

ホストtestのほかに、FAT32 volume・ELF・boot payload・Device Tree（DTB）の四つのparser、FAT32の書き込み経路、network stackの受信frame処理には`cargo xtask fuzz`の決定性fuzz経路があります。
corpusのseedを変異させた入力を逐次parserへ流し、panic、入力あたりのtimeout、allocation上限の超過だけをfindingとして報告します。
parserが返す通常のerrorはfindingに含めず、`check`にも含めません。
parserを変更したときに手動で実行するもので、詳しい手順は`CONTRIBUTING.md`に書いています。

ゲストテストは、クロスビルドだけでは分からないOpenSBI、CSR、トラップの入口、SBIタイマー、UART、SBIリセットの接続をRISC-V仮想機上で検査します。
`cargo xtask test`を引数なしで実行すると`all`となり、次の順序で進みます。

1. `cargo test -p minios-kernel --lib`
2. `cargo test -p minios-guest --lib`
3. `cargo test -p xtask`
4. QEMU起動テスト
5. QEMUトラップテスト
6. QEMUタイマーテスト
7. QEMUメモリーテスト
8. QEMU VMテスト
9. QEMU ELFテスト
10. QEMU user-entryテスト
11. QEMU user-trapテスト
12. QEMU user-syscallテスト
13. QEMU user-exitテスト
14. QEMU kernel-stackテスト
15. QEMU FDTテスト
16. QEMUヒープテスト
17. QEMU VirtIOテスト
18. QEMU payloadテスト
19. QEMU payload-argsテスト
20. QEMU payload-stdinテスト
21. QEMU fileテスト
22. QEMU file-fdテスト
23. QEMU file-writeテスト
24. QEMU file-unlinkテスト
25. QEMU file-seekテスト
26. QEMU file-renameテスト
27. QEMU file-mkdirテスト
28. QEMU file-spawnテスト
29. QEMU file-waitpidテスト
30. QEMU file-statテスト
31. QEMU file-readdirテスト
32. QEMU file-execテスト
33. QEMU file-fdinheritテスト
34. QEMU file-pipeテスト
35. QEMU user-heapテスト
36. QEMU user-sleepテスト
37. QEMU user-dupテスト
38. QEMU spawn-argsテスト
39. QEMU user-shellテスト
40. QEMU schedテスト
41. QEMU sched-ioテスト
42. QEMU sched-io-partialテスト
43. QEMU irq-uartテスト
44. QEMU irq-blkテスト
45. QEMU net-arpテスト
46. QEMU net-pingテスト
47. QEMU net-udpテスト
48. QEMU net-sockテスト
49. QEMU proc-faultテスト
50. QEMU proc-killテスト
51. QEMU stack-budgetテスト
52. QEMUシェルテスト
53. QEMU smp-bootテスト
54. QEMU smp-timerテスト
55. QEMU smp-ipiテスト
56. QEMU smp-irqテスト
57. QEMU smp-heapテスト
58. QEMU smp-schedテスト
59. QEMU smp-wakeテスト
60. QEMU smp-stackテスト
61. QEMU smp-killテスト

速いホストテストを先に実行してから、起動、トラップ、タイマー、メモリー、VM、ELF、U-mode、kernel stackの溢れ検出、FDT、ヒープ、VirtIO block、payload、payload-args、payload-stdin、file読み取り、file descriptor、file書き込み、file削除、位置指定I/O、file改名、directory作成と削除、process起動、user heap、時刻と待機、fdの複製、spawnへのargv、user shell、スケジューラー、stdin待ちprocessを含むスケジューラー、分割frame受信、UART受信割り込み、VirtIO block完了割り込み、VirtIO netのARP往復、ICMP echo往復、UDP socket往復、socket所有権と自動回収、killによるprocess終了、予算を超えたkernel stackの回収時の検出、対話シェル、`-smp 2`でのsecondary hart起動、secondary hartのtimer割り込み受信、secondary hartへのsoftware割り込み配送、secondary hart自身のPLIC contextでの外部割り込み受信、二つのhartからの同時のheap割り当て、二つのhartでの同時のprocess実行、idleのhartのIPIによる起床、もう一方のhartが別のstackで`__run_user`へ入った後のkernel stack溢れの診断、別のhartで実行中のprocessへのkillのIPIによる即時の反映、四つのhartでの同時のprocess実行という依存関係の順に、ゲストの全経路を確認します。

RV32 release buildのphaseでは、ELFの実ロード範囲からIMEMの使用量・容量・残量も表示します。
容量と起点はリンカーの`ORIGIN(IMEM)`・`LENGTH(IMEM)`由来のELFシンボルを使い、`.data`のIMEMロード分と配置の隙間を使用量に含めます。BSSのDMEM領域は含めません。
ELFを読めない場合やロード領域が容量を超える場合はphaseを失敗させます。
残量が4 KiBを割る場合もphaseを失敗させます。共有codeがlinkで落ちる寸前まで増えても気付けないため、余裕が尽きる前にgateで止める下限です。

### QEMUの三つの検証モード

起動、トラップ、タイマー、メモリー、VM、ELF、user-entry、user-trap、user-syscall、kernel-stack、FDT、ヒープ、VirtIO、net-arp、net-ping、smp-boot、smp-timer、smp-ipi、smp-irq、smp-heapのテストは**マーカーモード**です。
テストごとのCargo機能を有効にしてカーネルをビルドし、UARTの記録、終了ステータス0、次の完全一致するマーカーを要求します。

```text
[MINIOS_TEST] boot: ok
[MINIOS_TEST] trap: ok
[MINIOS_TEST] timer: ok
[MINIOS_TEST] memory: ok
[MINIOS_TEST] vm: ok
[MINIOS_TEST] elf: ok
[MINIOS_TEST] user-entry: reached
[MINIOS_TEST] user-trap: rejected
[MINIOS_TEST] user-syscall: ok
[MINIOS_TEST] kernel-stack: overflow detected
[MINIOS_TEST] fdt: ram=0x80000000..0x88000000 uart=0x10000000 timebase=10000000
[MINIOS_TEST] heap: ok
[MINIOS_TEST] net-arp: ok
[MINIOS_TEST] net-ping: ok
```

マーカーがなければ、終了ステータスが0でも成功とは見なしません。
この条件により、「QEMUは終了したが、検査対象のカーネル処理へ到達しなかった」という誤検出を防ぎます。
CRLFをLFへ変換した後の一行と完全一致することを調べるため、診断行にマーカーを含むだけの場合や、似た文字列は通りません。
`net-arp`では`-netdev user`を持つvirtio-net deviceをprobeし、guest側IPから仮想networkのgateway 10.0.2.2へARP requestを送ってreplyを受け取ります。
replyがdeadlineまでに届くことに加え、deviceのused-buffer割り込みが実際にPLIC経由でclaimされたことをguest内で検証するため、ringが動くだけの割り込み不通経路は弾けます。
`net-ping`では`net/stack.rs`のnetwork stackをkernel上で組み立て、ARP解決からICMP echo request→replyの往復をgatewayへ行います。
`kernel-stack`はuser-exitの実行窓を使い、最初のsyscallの中でkernel trap stackを再帰で使い切ります。
guard pageで止まった診断の後にマーカーが出ることを要求し、syscallから戻ったことを示す`[MINIOS_TEST] user-exit: ok code=42`は禁止します。

`user-exit`、`payload`、`payload-args`、`payload-stdin`、`file`、`file-fd`、`file-write`、`file-unlink`、`file-seek`、`file-rename`、`file-mkdir`、`file-spawn`、`file-waitpid`、`file-stat`、`file-readdir`、`file-exec`、`file-fdinherit`、`file-pipe`、`user-heap`、`user-sleep`、`user-dup`、`spawn-args`、`user-shell`、`sched`、`sched-io`、`irq-uart`、`irq-blk`、`net-udp`、`net-sock`、`proc-fault`、`proc-kill`、`stack-budget`、`smp-sched`、`smp-wake`、`smp-stack`、`smp-kill`は**control frameモード**です。
MiniContainer control protocolのframeを解析し、Ready、標準出力、標準エラー、Exit、回収診断の順序と内容を検査します。
harnessはQEMUの出力をbyte列のまま受け取り、frameはそのbyte列から読みます。
長さが128から255 byteのframeは長さのbyteが0x80以上になり、UTF-8の文字列へ直すと置換文字に変わってframe境界がずれるためです。
文字列へ直すのは、失敗時の診断と、マーカーモードの行の照合だけです。
`payload-args`ではmanifestの`name`と二つの`arg=`が、初期スタックの`argv`を通って順番どおり標準出力へ届くことを確認します。
この経路には標準エラーframeがないため、検証部はReady、三つの標準出力、Exit、回収診断だけを要求します。
`sched`ではmanifest v2の二つのimageを通常カーネルへ渡し、出力のたびに`yield`するprocessの出力`a1`と`a3`の間に短命processの`b1`が挟まること、二つの`ProcExit`frameが届くこと、回収診断が`switches`を1以上として報告することを要求します。
この順序条件は、プリエンプションを伴わない逐次実行を確実に弾きます。
2 hart以上では二つのprocessが別々のhartで同時に走れるため、交差も終了の順序も保証されません。`--smp 2`以上の`sched`は、各process内の出力順序、両方の終了code、回収診断の`processes=2`だけを要求します。
`sched-io`では三つのimageを渡し、`read`でstdin待ちするreader processの`r1`と`r2`の間に、busy-waitするprocessと短命processの出力がすべて挟まることを要求します。
入力frameは`b3`を観測してから送るため、`b3 < r2`の順序は「block中も他processが進む」ことの直接証拠です。
`sched-io-partial`では同じimageへStdin frameを分割して送り、header途中で書き込みを止めてから残りを送ります。
途中受信でもreaderが再びblockしてframeが正しく完結することを、`r2`到達と正常な`ProcExit`で検証します。
`irq-uart`では`sched-io`と同じ三つのimageをuart割り込み対応カーネルへ渡し、stdin待ちの間にPLICがUART受信割り込みをclaimしたことを示す`[MINIOS_TEST] irq-uart: ok`マーカーを要求します。
`irq-blk`では`file`と同じimageをvirtio割り込み対応カーネルとvirtio-blk diskへ渡し、disk I/Oの完了がPLIC経由のvirtio used-buffer割り込みで届いたことを示す`[MINIOS_TEST] irq-blk: ok`マーカーと、file読み取りの完了内容を要求します。
deviceが完了を返す前にpollが勝つとmarkerが出ないため、割り込み経路を通った証拠になります。
`net-udp`ではnet_udp guestのimageを通常カーネルと`-netdev user`のvirtio-net deviceとともに起動し、guestが`socket`/`sendto`/`recvfrom`でhost alias 10.0.2.2:7777のUDP echoと往復します。
harnessは`127.0.0.1:7777`でechoを返し、guestは`recvfrom`でblockしたままvirtio-netの受信割り込みで起きてから、payloadと送信元`SockAddr`を検証して終了コード42を返します。
`net-sock`では二つのimageを同じnetwork構成へ渡し、net-hog (pid 0) がsocket tableの全4 socketを開いて終了し、net-udp (pid 1) が同じtableからsocketを得てechoまで済ませます。
table獲得の順序はschedulerのdispatch次第なので、net-udpが先にslotを掴んでhogが解放を待つrunもあります。どちらの順でも、片方の終了後にもう片方が成功するにはsocketの自動回収が必須です。
開いたsocketがprocess終了時に自動回収されることが、両processの終了コード42の直接証拠になります（回収されなければ後続は`EMFILE`で失敗します）。
`stack-budget`では`payload`と同じhelloを検査用のカーネルへ渡し、`exit`のsyscallの中でkernel trap stackを予算（48 KiB）より深く、guard pageには届かない深さまで使わせます。
debug buildのカーネルはprocessの回収時に塗ったstackを走査し、予算を超えた使用量をGuestError frameで報告してから`[MINIOS_TEST] stack-budget: over budget detected`を出します。
harnessは、payloadと同じReadyからExitまでのframeに続いて、この報告とマーカーだけが届くこと、報告の使用量が予算より大きくstack（64 KiB）以下であることを要求します。
回収時に走査しない実装では、溢れないまま終わってpayloadの回収診断が届きます。
`smp-boot`は`-smp 2`で起動し、boot hartがSBI HSMの`hart_start`でsecondary hartを起こし、secondaryがS-modeへ到達してconsole lock経由でprintしてatomic flagを立てることをdeadline内に観測します。
`smp-timer`も`-smp 2`で起動し、secondary hartが自分専用の`stvec` handlerでtimer割り込み（hartごとの`stimecmp`）を受けて`sret`で復帰することを観測します。handlerは`STIP`がpendingのまま再発火しないよう`sie.STIE`を降ろしてから`stvec`をpark loopへ差し替えます。
`smp-ipi`も`-smp 2`で起動し、secondaryが`SSIE`を立てて待機したことをatomic flagで公開してから、boot hartがSBI IPIの`send_ipi`で対象hartへsoftware割り込みを送ります。secondaryのhandlerは`sip.SSIP`をクリアし、`sie.SSIE`を降ろして`sret`で復帰します。
`smp-irq`も`-smp 2`で起動し、secondary hartがFDTの`interrupts-extended`から引いた自分のS-mode contextだけにGoldfish RTCのsourceを開き、alarmを過去の時刻で発火させます。`sstatus.SIE`を0のまま`sie.SEIE`だけを立てた`wfi`で自分の`sip.SEIP`を待ち、claimしたsourceがRTCであることと、boot hartとは別のcontextであることを確かめます。
OpenSBIはどちらのhartでもkernelを起動し得るため、hart 0のcontext 1を固定で使う実装は、secondaryがhart 1になる回で割り込みが別hartへ届いて失敗します。
`smp-heap`も`-smp 2`で起動し、二つのhartが合図をそろえてから同じ負荷を同時に走らせます。各hartはroundごとに大きさの違う48個の割り当てをhart固有の値で埋めて抱え、半分を取り直してから全てを確かめて解放します。16 roundごとに初期領域より大きい割り当てを挟み、frame poolからのheapの成長と解放後の返却も他hartの割り当てと競合させます。
最後に、heapの割り当て量と大きさ、frame poolの占有が開始前へ戻ることを確かめます。heapのlockを外すと、割り当ての重なりや壊れたfree listでsecondaryが止まるか、boot hartがpage faultで失敗します。
`smp-sched`も`-smp 2`で起動し、経過時間を読む`clock`以外のsyscallを挟まずに約400 ms計算を続けてから`spin done`を出すguestを二つ、payloadとして並べます。
kernelは`__run_user`でprocessを実行中のhartの数とその最大値、hartごとのdispatch回数を数え、二つのhartが同時にU-modeでprocessを実行し、両方のhartがdispatchした場合だけ`[MINIOS_TEST] smp-sched: ok harts=2 parallel=2`で始まるマーカーを出します。
harnessはマーカーに加えて、二つの`ProcExit`が終了コード0で届くこと、`spin done`が二回出ること、回収診断が`processes=2`を報告することを要求します。
secondary hartがschedulerへ参加しない実装では、二つのprocessが一つのhartで交互に走るため、同時実行数が1のままで`ok`のマーカーが出ません。
`smp-wake`も`-smp 2`で起動し、stdin待ちへ入るvictim三つと、それらを一つずつkillするkillerをpayloadとして並べます。
killerは`procinfo`で三つのvictimのstdin待ちを確かめてから、もう一方のhartが選べるprocessを失ってidleの`wfi`で眠るのに十分な約30 msずつ計算を挟んでkillします。最後のkillの後も約100 ms計算を続け、その間は`clock`以外のsyscallを挟みません。
kernelは、idleのhartが次のtickより先にIPIで起きた回数を数えます。起きたときに`sip`のSSIPが立ち、STIPが立っていない回です。1回以上なら`[MINIOS_TEST] smp-wake: ok harts=2`で始まるマーカーを出します。
IPIで起きた直後にtickが重なると、どちらで起きたかを見分けられません。最初のIPIによる起床は1 ms前後かかり（QEMUがその経路のcodeを初めて翻訳するためと考えられます）、この重なりが起きやすくなります。そのためkillを三回に分けています。
harnessはマーカーに加えて、三つのvictimの`ProcExit`（終了コード75）が全てkillerの`ProcExit`（終了コード0）より先に届くこと、`killer done`が一回出ること、回収診断が`processes=4`を報告することを要求します。
IPIを送らない実装でも、眠っていたhartは次のtick（10 ms）で起き、killerのhartもtimerのpreemptでloopへ戻ったときに回収できます。回収の順序だけではIPIの有無を区別できないため、起床の経路はマーカーで確かめます。
`smp-stack`も`-smp 2`で起動し、`b1`から`b3`を出して`exit`する`sched_b`と、`yield`を繰り返すpartnerをpayloadとして並べます。
test用のkernelは、`sched_b`の`exit`のsyscallでBKLを取る前に、もう一方のhartがpartnerを`__run_user`で2回dispatchするまで待ち、それからsyscallの中でkernel trap stackを再帰で使い切ります。
kernelは溢れたhart自身のstack topからguard pageを求めて診断し、もう一方のhartが別のstack topで`__run_user`へ入っていたことを確かめてから`[MINIOS_TEST] smp-stack: overflow detected`を出します。
harnessは、溢れの診断とマーカーがGuestError frameで届くこと、`b1`から`b3`が届くこと、`MiniOS kernel trap`が出ないこと、どのprocessの`ProcExit`も届かないことを要求します。
stack topを全hartで一つの変数に置く実装では、溢れがもう一方のhartのstackと照合され、`MiniOS kernel trap`として報告されます。
溢れの診断のframeは133 byteあり、長さのbyteが0x80以上になるframeの例です。
`smp-kill`も`-smp 2`で起動し、引数の時間だけ眠ってからsyscallを挟まずに計算を続けるvictim三つと、それらを一つずつkillするkillerをpayloadとして並べます。
victimはそれぞれ100 ms、250 ms、400 ms眠ってから計算を始め、killerはそれぞれの約50 ms後にkillします。killerは`clock`以外のsyscallを挟まずに計算しながら待つため、計算中のvictimはもう一方のhartで実行されています。killerは最後のkillの後も約100 ms計算を続けます。
kernelは、killの対象が別のhartで実行中なら、そのhartへIPIを送ります。victimのhartがU-modeから次のtickより先にIPIで戻った回数を数え、1回以上なら`[MINIOS_TEST] smp-kill: ok harts=2`で始まるマーカーを出します。数えるのは、戻ったときに`sip`のSTIPが立っていない回です。
harnessはマーカーに加えて、三つのvictimの`ProcExit`（終了コード75）が全てkillerの`ProcExit`（終了コード0）より先に届くこと、`killer done`が一回出ること、回収診断が`processes=4`を報告することを要求します。
IPIを送らない実装でも、victimは次のtick（10 ms）でkernelへ戻ってkillを見つけるため、回収の順序は同じです。戻った経路はマーカーで確かめます。
`smp-four`は`-smp 4`で起動し、`smp-sched`と同じguestを四つ並べます。
kernelは`smp-sched`と同じtest用のbuildで、secondary hartを三つ起こし、四つのhartで同じdispatch loopを回します。
harnessは`[MINIOS_TEST] smp-sched: ok harts=4 parallel=4`で始まるマーカー、四つの`ProcExit`が終了コード0で届くこと、`spin done`が四回出ること、回収診断が`processes=4`を報告することを要求します。
secondary hartを一つしか起こさない実装では、kernel自身の判定は`ok harts=2 parallel=2`になりますが、harnessが4 hartのマーカーを要求するため失敗します。
secondary hartに一つのstackを共有させる実装も、2 hartの`smp-*`は全て通り、この検査で初めて失敗します。

`cargo xtask test --smp 2 net-udp`のように`--smp 2`を付けると、`smp-*`以外のQEMU testも2 hartのQEMU `virt`で起動します。
`--smp`には1から4を指定でき、`--smp 4`なら4 hartで起動します。
`smp-*`は元から決まったhart数（`smp-four`は4、他は2）で起動し、`--smp 1`は付けない場合と同じです。
payloadを走らせるtestでは、kernelがsecondary hartを起こし、全てのhartが同じdispatch loopでprocessを実行します。
marker modeのtestではsecondary hartはSBI HSMで止まったまま残るため、kernelは1 hartのときと同じ経路を通ります。
違いは、FDTにhartの数だけcpu nodeが載ることと、OpenSBIが抽選でどのhartからkernelへ入るかを決めることです。
hart 0以外から起動した回では、PLICのcontextやhart番号をhart 0に固定した実装が失敗します。
`check`の最後の段階（QEMU tests on two harts）は、1 hartで通した全QEMU testを同じ順に2 hartでもう一度実行し、testごとの結果とOpenSBIが起動したhartを1行ずつ表示します。
どのhartから起動するかは回ごとに変わるため、hart 1からの起動は実行を重ねて覆います。
`--repeat <n>`を付けると、選んだtestの計画全体をn回（1から1000）続けて実行し、最初の失敗で止まります。
`cargo xtask test --smp 2 --repeat 10 boot`のように使うと、hart 1から起動する回を含めて同じtestを確かめられます。各回の出力には、OpenSBIのbannerの`Boot HART ID`が含まれます。
optionは`--smp`と`--repeat`のどちらもtest名の前後どちらにも置けますが、それぞれ一回までです。
`file`ではfile_read guestのimageをpayload loaderとvirtio-blk diskの両方とともに起動し、guestが`read_file` syscallで`DOCS/NOTE.TXT`を読んで内容を標準出力へ出し、終了コード42を返すことを要求します。
`file-fd`ではfile_fd guestが同じfileを`open`して分割`read`でoffsetを進め、EOF、二重`close`と未割り当てfdの`EBADF`、存在しないfileの`ENOENT`を確かめてから終了コード42を返すことを要求します。
`file-write`ではfile_write guestが`GUEST.TXT`を`create`して内容を`write`し、閉じてから`open`で読み直して内容を往復させます。
writable fdへの`read`とread-only fdへの`write`の`EBADF`、directoryへの`create`の`EISDIR`も確かめます。
既存の`GUEST.TXT`への`create`が長さ0へ切り詰め、先に開いていたfdの`read`が0を返すこと、短い内容で書き直すと古い内容の後半が残らず、先に開いていたfdからも新しい内容を読めることも確かめてから、最初に書いた内容を標準出力へ出し終了コード42を返すことを要求します。
`file-unlink`ではfile_unlink guestが`UNLINK.TXT`を作成して`unlink`し、削除したentryを指すfdが`EBADF`で失効すること、再`open`と再`unlink`が`ENOENT`、directoryへの`unlink`が`EISDIR`を返すことを確かめます。
その後、同名で作り直して新しい内容を読み戻し、標準出力へ出して終了コード42を返すことを要求します。
`file-seek`ではfile_seek guestが`pread`/`pwrite`がfdのoffsetを動かさないこと、`lseek`のSET/CUR/ENDとEOF越えseek、負になる結果や未知のwhenceの`EINVAL`、方向性fdへの`pread`/`pwrite`の`EBADF`、consoleを指すfdへの`lseek`の`ESPIPE`を確かめます。
最後に`lseek`で先頭へ戻して上書きしたfileを読み戻して照合し、標準出力へ出して終了コード42を返すことを要求します。
`file-rename`ではfile_rename guestが`rename`後も開いているfdが有効なまま内容を読めること、旧名の`open`が`ENOENT`、同名へのrenameが成功、既存fileへのrenameが置き換えとなり置き換えられたfileを指すfdが`EBADF`で失効することを確かめます。
不在のsourceが`ENOENT`、dir→fileが`ENOTDIR`、file→dirが`EISDIR`、FATが禁じる`?`を含む名前が`EINVAL`であることも確かめます。
8.3へ正規化できない名前へのrenameはLFNで成功し、開いていたfdが新しい位置へ追従して8.3名へ戻した後も内容を読めることも確かめます。
directoryのrenameについては、`mkdir`したdirを改名して中のfileが新dir名で読めること、dir→非空dirが`ENOTEMPTY`、dir→空dirが置き換えになること、片付けに`rmdir`が使えることを確かめます。
cross-directory moveについては、fileをdirへ移して旧名が`ENOENT`・新名で読める往復、開いているwritable fdを持つfileを移してfd経由の追記が新しいdir entryへwrite-backされること、別dir内の既存fileへの移動が置き換えとなりtargetのfdが`EBADF`で失効すること、fileをdirごと別のdirの中へ移して中身を新pathで読みrootへ戻すこと（`..`の更新）、dirを自身や子孫の中へ移す指定が`EINVAL`、不在の親dirへの移動が`ENOENT`であることを確かめてから、標準出力へ出して終了コード42を返すことを要求します。
`file-mkdir`ではfile_mkdir guestが`mkdir`でdirectoryを作ってその中へfileを`create`/`write`し、再作成が`EEXIST`、非空directoryへの`rmdir`が`ENOTEMPTY`、fileへの`rmdir`が`ENOTDIR`、既存directory内へのnested作成が成功することを確かめます。
fileを`unlink`してから`rmdir`が成功し、中のfileもdirectoryも`ENOENT`になること、削除跡へ同名で作り直したdirectory内のfileを読み戻して照合することを確かめます。
8.3へ正規化できない`long name`をLFNのdirectoryとして作り、中のLFN fileを大小文字違いのpathで読み戻すこと、FATが禁じる`:`を含む名前が`EINVAL`であることも確かめてから、標準出力へ出して終了コード42を返すことを要求します。
`file-spawn`ではfile_spawn guestが`getpid`で自分のpid 0を受け取り、`spawn`で`DOCS/CHILD.ELF`を起動してchildのpid 1を受け取ることを確かめます。
disk image内の`CHILD.ELF`は最小限のELF64で、起動したchild processが`spawn-child`を標準出力へ書き、`getpid`で得たpidに41を足した42で終了します。
不在pathの`ENOENT`、directoryの`EISDIR`、非ELF fileの`EINVAL`、空pathの`EINVAL`も確かめます。
childは親の残りの実行とどちらが先に進んでもよいため、検証部はframe順ではなく、二つのstdout markerと二つのExit(42) frameが揃うことを要求します。
`file-waitpid`ではfile_waitpid guestが同じ`DOCS/CHILD.ELF`を`spawn`し、`waitpid`でchildの終了code 42を回収することを確かめます。
reap済みpid・自分自身・存在しないpidへの`waitpid`が`ECHILD`を返すことも確かめます。
親が`waitpid`でblockするため、childの`spawn-child`とExit(42) frameは必ず親の`waitpid verified`とExit(42)より先に出ます。
この確定的な順序をexact照合で検査することが、親が本当にblockしていたことの直接証拠です。
`file-stat`ではfile_stat guestが`stat`で`DOCS/NOTE.TXT`と`DOCS/CHILD.ELF`のsizeとfile kind、fixtureが固定した更新日時（1980-01-01 00:00:00）、`DOCS`のdirectory kindを確かめます。
不在pathの`ENOENT`、fileを途中要素に持つpathの`ENOTDIR`、書き込めないout pointerの`EFAULT`、`open`したfdへの`fstat`が`stat`と同じmetadataを返すこと、stdoutへの`fstat`がsize 0の`STAT_KIND_CONSOLE`を返すことも確かめてから、標準出力へ出して終了コード42を返すことを要求します。
`file-readdir`ではfile_readdir guestが`readdir`でrootの3件（HELLO.TXT、DOCS、`Long File Name.txt`）と`DOCS`の4件（NOTE.TXT、CHILD.ELF、FDCHILD.ELF、PIPECH.ELF）をindex順に確かめ、`.`/`..`が列挙に含まれないこととkindが`STAT_KIND_*`と一致すること、各entryの`mtime`がfixtureの日時で、rootのentryの`size`が`stat`と一致することを確認します。
index超過の0、fileへの指定の`ENOTDIR`、不在pathの`ENOENT`、書き込めないout pointerの`EFAULT`も確かめてから、標準出力へ出して終了コード42を返すことを要求します。
`file-exec`ではfile_exec guestが`exec`のerrno経路（不在pathの`ENOENT`、directoryの`EISDIR`、非ELFの`EINVAL`、読めないpath pointerの`EFAULT`）を確かめてから`DOCS/CHILD.ELF`へexecします。
execに成功するとguest imageは置き換わるため戻らず、差し替え後のCHILD.ELFが`spawn-child`を標準出力へ出し、`getpid()+41`で終了します。
pid 0を保持したまま差し替わったことの証明として終了コード41を要求します。
`file-fdinherit`ではfile_fdinherit guestが`DOCS/NOTE.TXT`を`open`して`lseek`でoffset 4へ進めてから`DOCS/FDCHILD.ELF`を`spawn`します。
disk image内のFDCHILD.ELFは継承したfd 3からoffset 4以降の13 byte（`" inside docs\n"`）を読んで標準出力へ写し、42で終了します。
parentは`waitpid`でblockしてchildのexitを回収し、継承したfdが共有するoffsetをchildのreadがfile末尾の17まで進め、parentの続きの`read`が0を返すことを確かめてから、offset 4へ戻して同じ13 byteを再読します。
続けてparentはfd 3へclose-on-execの印を立てて同じFDCHILD.ELFをもう一度`spawn`し、fd 3を継承しなかったchildが`exit(70)`することを`waitpid`で確かめます。
親がblockするためchildのframe列は親の`fd-inherit verified`より必ず先に出る、確定的なexact照合を要求します。
`file-pipe`ではfile_pipe guestが`pipe`でread/write両端のfdを得て、`spawn`した`DOCS/PIPECH.ELF`へ両端を継承させ、parent→childへ11 byteを流します。
disk image内のPIPECH.ELFは継承したfd 3から読んだbyteを標準出力へ写して42で終了します。
書き込めないout pointerの`EFAULT`、pipe fdの`fstat`（kind=PIPE・size=0）、`lseek`の`ESPIPE`、read端への`write`とwrite端への`read`の`EBADF`、write端全閉後のEOF(0)、read端全閉後の`write`の`EPIPE`、両端を閉じたslotの再利用も確かめてから、標準出力へ出して終了コード42を返すことを要求します。
parentが`waitpid`でblockするため、childのstdoutとExit frameはparentの`pipe verified`より必ず先に出る、確定的なexact照合を要求します。
同じphaseは、read端を保持したまま満杯のpipeへもう1 byte書く`deadlock` guestを通常kernelで起動し、run loopが`MiniOS payload: deadlock:`を出して異常終了することも確認します。
`user-heap`ではuser_heap guestが`SbrkAllocator`をglobal allocatorとして登録し、`sbrk(0)`の初期breakがpage境界かつ`USER_START`以上であることを確かめます。
4,096個の`u32`を`Vec`へ積んで複数pageへまたがるheapの中身を検証します。
8 KiBの確保と解放を繰り返してもbreakが動かないこと（解放した領域の再利用）と、256 KiBの解放でbreakが戻ること（heap末尾の空きの返却）も確かめ、`alloc::format!`で組んだ`heap vec len=4096 sum=25163776`を標準出力へ出します。
heap先頭より下へ戻す`EINVAL`と巨大な要求の`ENOMEM`がbreakを動かさないこと、2 page伸ばして書いたheapを負のincrementで戻してから再び伸ばすとzeroに戻っていることも確かめてから、`heap verified`を出して終了コード42を返すことを要求します。
diskを使わない単一processの経路なので、exact照合で検査します。
`user-sleep`ではuser_sleep guestが`clock`を読み、`sleep(50)`の後にもう一度読んで差が50以上であることを確かめます。
`yield`と`sleep(0)`がどちらも0を返すことも確かめます。
harnessはQEMUへ`-rtc base=2001-02-03T04:05:06`を渡し、guestは`realtime`がその起点から10分以内にあってUTCの暦で2001-02-03の4時台になること、`sleep`の前後で50 ms以上進むことも確かめてから、`sleep verified`を出して終了コード42を返すことを要求します。
測った差は実行ごとに変わるため標準出力へは出さず、frame列のexact照合で検査します。
processが一つだけなので、sleep中はrun loopのidle待ちがtimer tickを進めて起こす経路も通ります。
`user-dup`ではuser_dup guestが`pipe`のwrite端を`dup2`でfd 1へ移してから`DOCS/CHILD.ELF`を`spawn`し、退避しておいたconsoleでfd 1を戻します。
childの`spawn-child`はpipeへ入るため、parentは`waitpid`の後にread端から読んで照合し、自分の標準出力へ写します。
複製したwrite端がすべて閉じるまでEOFにならないこと、`dup2`で複製したfileのfdへ交互に書いた`ab`と`cd`が上書きし合わずに`abcd`と並ぶこと、fd 2の`close`、範囲外や未割り当てのfdへの`dup2`の`EBADF`、同じfdへの`dup2`、16個目までの`open`と17個目の`EMFILE`も確かめてから、`dup verified`を出して終了コード42を返すことを要求します。
childのExit frameが写した`spawn-child`より先に来る順序のexact照合が、childの出力がconsoleを通らなかったことの直接証拠です。
`spawn-args`ではspawn_args guestが、build済みの`minios-guest`をharnessがdisk imageへ置いた`DOCS/ECHO.ELF`をargv付きで`spawn`します。
`argc`の上限超過と長すぎる文字列の`EINVAL`、読めないargvの`EFAULT`がchildを作らないことを確かめてから、`argc`が0のspawnと`echoargs`、`alpha`、`beta gamma`を渡したspawnを順に`waitpid`します。
childがbasenameの`ECHO.ELF`と渡した3個の文字列をこの順で標準出力へ書き、失敗したspawnがpidを消費していないことも確かめてから、`spawn args verified`を出して終了コード42を返すことを要求します。
frame列のexact照合と最後のdiagnosticで、argvの中身と順序、frameの回収を検査します。
`user-shell`ではuser shellの`SH.ELF`をboot payloadにし、harnessがbuildした`cat`、`wc`、`echo`、`ls`、`mkdir`、`rmdir`、`rm`、`mv`、`cp`、`date`、`sleep`、`ps`、`head`、`tail`、`sort`、`uniq`、`grep`、`sh`をdisk imageの`BIN`へ置きます。
toolの数が1 clusterのdirectory recordに収まらないため、`BIN`はclusterを複数つないだdirectoryとして作ります。
`DOCS`には、`head`と`tail`で先頭と末尾だけを読む100行の`LINES.TXT`と、`sh DOCS/DEMO.SH`で実行するscriptの`DEMO.SH`も置きます。
QEMUへは`-rtc base=2001-02-03T04:05:00`を渡し、scriptが作ったfileの更新日時を`2001-02-03 04:05`へ揃えます。
fixtureのentryの日時は1980-01-01 00:00に固定されています。
Ready frameの後にscriptをStdin frameとして送り、最後に長さ0のStdin frameでEOFを伝えます。
scriptは`echo hello world`、`cat HELLO.TXT`、`cat HELLO.TXT | wc`、小文字だけの8.3名として作り一覧にも小文字で出る`echo redirected > out.txt`とその`cat`、fixtureのfileと作ったfileのsize・更新日時を出す`ls -l HELLO.TXT out.txt DOCS/NOTE.TXT`、`wc < HELLO.TXT`、二つのfileの合計を出す`wc HELLO.TXT DOCS/NOTE.TXT`、`-l`・`-w`・`-c`で出す数を選ぶ`wc`と`BIN`のtoolを数える`ls /BIN | wc -l`、読めない引数の`wc -x`の終了code 2と`--`の後ろの`-l`をfileの名前として開けない`wc`の終了code 1、`echo a b c | cat | wc`、shellを含めてprocess上限の8個を使い切る7段のpipeline、上限を越える8段のpipeline、`head`による先頭の行の表示と複数fileの見出し、読み手の`head`が先に終わって書き手の`cat`と`ls`が`EPIPE`を受け取り141で終わるpipeline、読めない行数を渡した`head -n x`、最後の10行を出す`tail`とEOFを待ってから書くpipelineの`tail -n 2`、開けたfileごとの見出しと開けないfileの終了status 1を出す`tail`、何も書かない`tail -n 0`と行数の無い`tail -n`、1回の`write`の上限を超える4,500 byteを分けて書く`tail -n 500`、`grep`によるfileとstdinからの行の選択と複数fileの`名前:`、`-v`で1行も選ばない場合の終了status 1、`grep`を先頭に置いた`grep 05 DOCS/LINES.TXT | wc`、開けないfileとpatternの無い`grep`の終了code 2、fileの順に関係なく行を並べる`sort`と逆順の`sort -r`、stdinの同じ行をまとめる`sort -u`、200行を100行にまとめて逆順に並べ、書き切る前に`head`が終わって`EPIPE`の141で終わる`sort -ru`、64 KiBを超える入力と開けないfileで何も出さずに2で終わる`sort`と読めない引数の`sort -x`、続く同じ行だけをまとめる`uniq`と回数を付ける`uniq -c`、`sort`の後に置いて書き切る前に`head`が終わり`EPIPE`の141で終わる`uniq -c`、4 KiBを超える出力を途中で書く`uniq`、開けないfileの終了status 1と2個のfileを渡した`uniq`の使い方、`2> file`でpipelineの最初のcommandのerrorだけをfileへ書く行、`2>&1`でerrorの行をpipeへ流して`wc`で数える行、`>&2`でStderr frameになる`echo`、redirectが左から順に効くため`2>&1 > out2.txt`のerrorがStdout frameで出る行、`*`と`?`を合う名前へ名前順に展開する`ls *.txt`・`echo DOCS/*.TXT`・`cat DOCS/N?TE.TXT`、引用符で囲んだ語と合う名前の無い語が残る`echo '*.TXT' *.xyz`とbuilt-inの引数も展開する`cd D*`、展開で語が上限を超える`echo /BIN/* /BIN/*`、commentだけの行と語の途中の`#`を残す`echo a#b # trailing comment`、`exit 3`で終わる`DEMO.SH`とEOFで最後の終了statusを返すscriptを実行して`echo $?`で確かめる`sh FILE`、scriptの全commandの出力がredirect先のfileへ順に残ることを`cat`で確かめる`sh DOCS/DEMO.SH > demo.txt`、存在しないscriptを渡した`sh nosuch.sh`、`$0`、`$#`、`$1`から`$3`を出すscriptと`$1`へredirectするscriptへの引数渡し、redirect先の`$1`が無いときのambiguous redirect、8.3へ正規化できないためLFNで作る`echo saved > notes.backup`とその`cat`、引用符で囲んだ空白入りの名前へのredirectと`cat`・`rm`、引用符の中の`|`、閉じていない引用符、日本語の名前`メモ.txt`へのredirectと`ls`・`cat`・`rm`、`cp`によるfileの複製と同じfileへの`cp`で内容が残ること、directoryへの`cp`、開けないfileを渡した`cp`の終了status 1と引数の無い`cp`の使い方、`mkdir`・LFN名への`mv`・`cd`と`pwd`・作業directoryでの`ls`・`cat`・`rm`・`cd ..`・`rmdir`・rootの`ls`によるfile操作、存在しないdirectoryへの`cd`、不在fileへの`rm`、その終了statusを出す`echo $?`、`;`・`&&`・`||`で並べたcommand、引用符の中の`;`と`$?`、`&`で起動した`sleep 1`を`wait`で待つ行、stdinが閉じたpipeになるbackgroundの`cat`、backgroundで起動できないbuilt-inの`cd`、`$!`へのbuilt-inの`kill`と`wait $!`が残す終了code 75、存在しない`nosuch`の順です。
8段の行は何も起動されず、`too many commands`の標準エラー1行だけになります。
1 frameに2行を詰めた送り方と、1行を2 frameへ分けた送り方も含めます。
shellは行ごとにchildを起動順に`waitpid`し、pipelineでconsoleへ書くのは最後のcommandだけです。
最後のcommandは前段が全員終了してからEOFを読んで出力するため、並行に走るpipelineでもframe列は確定し、exact照合できます。
`nosuch`の標準エラー1行と、EOFで終了したshellのExit(0)と`ok code=0`の回収診断までを要求します。

シェルテストは**対話モード**です。
通常のカーネルが最初の`minios> `を出すまで待ち、`help`、`info`、`uptime`、`memory`、`ls`、`ls DOCS`、`cat DOCS/NOTE.TXT`、`cat Long File Name.txt`、`rm Long File Name.txt`、`ls`、`cat Long File Name.txt`、`mkdir NEWDIR`、`ls`、`rmdir DOCS`、`rmdir NEWDIR`、`ls`、`mv HELLO.TXT WORLD.TXT`、`ls`、`mv WORLD.TXT HELLO.TXT`、`mv DOCS NOTESD`、`ls`、`cat NOTESD/NOTE.TXT`、`mv NOTESD DOCS`、`mv HELLO.TXT DOCS/MOVED.TXT`、`ls`、`cat DOCS/MOVED.TXT`、`mv DOCS/MOVED.TXT HELLO.TXT`、`not-a-command`、`shutdown`を標準入力へ送ります。
検証部は、各コマンドのエコー、毎回の新しいプロンプト、安定した応答、稼働時間とティックとメモリー統計の数値形式、最後の終了ステータス0を要求します。
`info`の`hart id`は、OpenSBIのbannerが示したboot hartと一致することを要求します（1 hartでは常に`hart id: 0`）。
`rm`後の`ls`が削除したfileを列挙しないこと、再`cat`が`virtio: file not found`を返すことも、逐行照合で確認します。
`mkdir`後の`ls`が新しいdirectoryを列挙し、中身のある`DOCS`への`rmdir`が`virtio: directory not empty`を返し、`rmdir`後の`ls`がそのdirectoryを列挙しないことも同じく確認します。
`mv`はfileとdirectoryの両方を改名し、file改名後の`ls`が新名を列挙し、dir改名後は新しいdir名のまま`cat`で中身へ到達できること、fileをdirectoryの中へ移して新pathで読みrootへ戻せることを確認します。
最初のプロンプト以降を順序付きの記録として読み、`help`が返す十二行を含めて各行の位置を検査します。
応答の並べ替え、プロンプトの重複、`minios> helper`のような前方一致、途中の予期しない行は失敗です。
末尾の空行だけは許可します。
この記録から、UARTの送受信、パーサー、タイマー、アロケーター、SBIリセットを同じQEMUセッション内で検査できます。

### 時間切れと失敗時の記録

各QEMUテストの制限時間は10秒です（`TestKind::deadline`）。
`xtask`は標準出力と標準エラーを起動直後から別々のスレッドで読み、パイプのバッファーが埋まってゲストが停止することを防ぎます。
制限時間を超えるとQEMUを終了し、必ず`wait`で回収するため、子プロセスを残しません。
エラーには、シェルで安全に再実行できるよう引用したQEMUプログラム、カーネルのパス、全オプション、制限時間、受信済みの標準出力と標準エラーを含めます。
プロセスの回収自体が失敗した場合は、その診断も残ります。
QEMU起動前にビルドが失敗した場合も、Cargoコマンドにはテスト用機能が残るため、準備していたゲストイメージを追跡できます。

マーカー不足、シェル出力不足、0以外の終了ステータスでも、対話記録を省略しません。
失敗した段階の見出しと、最後に見えた初期化行やマーカーを照合すると、ビルド失敗、ゲスト内の明示的な失敗、停止を区別できます。
Cargoの子プロセスが失敗した場合も、実行コマンド、終了ステータス、標準出力、標準エラーを表示します。

### `check`が実行する段階

`cargo xtask check`は、次の段階をこの順に実行し、最初の失敗で停止します。
書式検査の直後に教材のリンクと章構造を調べ、その後でコンパイラーを動かします。
静的検査より前にQEMUを起動しないことと、検査していないバイナリーをゲストテストへ渡さないことが、この順序を固定する理由です。

```text
1. cargo fmt --all -- --check
2. check local Markdown links
3. check guide chapter structure
4. check public publication files
5. cargo clippy -p xtask --all-targets --locked -- -D warnings
6. cargo clippy -p minios-abi --all-targets --locked -- -D warnings
7. cargo clippy -p minios-guest --target riscv64gc-unknown-none-elf --release --locked -- -D warnings
8. cargo clippy -p minios-kernel --lib --tests --locked -- -D warnings
9. cargo clippy -p minios-kernel --bin minios-kernel --target riscv64gc-unknown-none-elf --locked -- -D warnings
10. cargo clippy -p minios-kernel --bin minios-kernel --target riscv32im-unknown-none-elf --release --locked -- -D warnings
11. cargo build -p minios-kernel --bin minios-kernel --target riscv64gc-unknown-none-elf --locked
12. cargo build -p minios-kernel --bin minios-kernel --target riscv32im-unknown-none-elf --release --locked
13. cargo test -p minios-abi --locked
14. cargo test -p minios-kernel --lib --locked
15. cargo test -p minios-guest --lib --locked
16. cargo test -p xtask --locked
17. QEMU boot test
18. QEMU trap test
19. QEMU timer test
20. QEMU memory test
21. QEMU VM test
22. QEMU ELF test
23. QEMU user-entry test
24. QEMU user-trap test
25. QEMU user-syscall test
26. QEMU user-exit test
27. QEMU kernel-stack test
28. QEMU fdt test
29. QEMU heap test
30. QEMU virtio test
31. QEMU payload test
32. QEMU payload-args test
33. QEMU payload-stdin test
34. QEMU file test
35. QEMU file-fd test
36. QEMU file-write test
37. QEMU file-unlink test
38. QEMU file-seek test
39. QEMU file-rename test
40. QEMU file-mkdir test
41. QEMU file-spawn test
42. QEMU file-waitpid test
43. QEMU file-stat test
44. QEMU file-readdir test
45. QEMU file-exec test
46. QEMU file-fdinherit test
47. QEMU file-pipe test
48. QEMU user-heap test
49. QEMU user-sleep test
50. QEMU user-dup test
51. QEMU spawn-args test
52. QEMU user-shell test
53. QEMU sched test
54. QEMU sched-io test
55. QEMU sched-io-partial test
56. QEMU irq-uart test
57. QEMU irq-blk test
58. QEMU net-arp test
59. QEMU net-ping test
60. QEMU net-udp test
61. QEMU net-sock test
62. QEMU proc-fault test
63. QEMU proc-kill test
64. QEMU stack-budget test
65. QEMU shell test
66. QEMU smp-boot test
67. QEMU smp-timer test
68. QEMU smp-ipi test
69. QEMU smp-irq test
70. QEMU smp-heap test
71. QEMU smp-sched test
72. QEMU smp-wake test
73. QEMU smp-stack test
74. QEMU smp-kill test
75. QEMU smp-four test
76. QEMU tests on two harts
```

各見出しは`[現在/総数]`、各段階の結果は経過時間を表示します。
全段階に成功すると、最後に`summary: PASSED all`で始まる要約行を表示します。
失敗時には、停止した段階の番号、成功数、失敗数、全体の経過時間を表示します。

### 関係するソースファイル

- `xtask/src/cli.rs`：公開コマンドとテスト対象の引数構文
- `xtask/src/lib.rs`：段階の順序、最初の失敗で止まる実行管理、結果の要約
- `xtask/src/cargo.rs`：Cargoの子プロセスと、コマンド、終了ステータス、出力の診断
- `xtask/src/qemu.rs`：QEMUの引数、マーカーと対話の検証、制限時間、プロセスの終了と回収、対話記録
- `xtask/src/disk.rs`：QEMU virtio検査用のFAT32 disk imageの生成
- `xtask/src/docs.rs`：ローカルのMarkdownリンクと第1章から第25章までの必須構造
- `kernel/src/main.rs`：テスト用機能ごとのマーカーとシェルの起動
- `.github/workflows/ci.yml`：Linux上で同じ`setup`と`check`を呼ぶCI

## 実行と確認

最初に、ツールチェーン、RISC-Vターゲット、QEMU、`fsck.fat`を診断します。

```console
$ cargo xtask setup
Rust: rustc 1.98.0 (...)
Rust target: riscv64gc-unknown-none-elf
QEMU: 11.1.0
fsck.fat: /opt/homebrew/sbin/fsck.fat
```

この教材はQEMU 11.1.0で動作を確認しています。
`setup`は、Rustが接尾辞のない安定版1.98.0と完全に一致することを要求し、別の安定版と`nightly`または`dev`の接尾辞を拒否します。
QEMUの最低バージョンは8.2.0です。
Ubuntu 24.04が提供する保守対象のQEMU 8.2系と、長期的に互換性がある`virt`、UART、OpenSBI、プロセス制御用のインターフェースをCIの互換境界にしています。

次に、全検査の入口を実行します。
QEMUのバージョンと各段階の秒数は環境によって変わります。

```console
$ cargo xtask check
[1/76] cargo fmt --all -- --check
phase 1/76 passed (elapsed: ...s)
...
[76/76] QEMU tests on two harts
phase 76/76 passed (elapsed: ...s)
summary: PASSED all 76 phases (elapsed: ...s)
```

この実行例の段階数と上の段階一覧は、`xtask`が組み立てた検査計画と一致するか文書検査で確認します。
検査段階を追加または削除したときは、教材の古い実行例や一覧を残したままにできません。
段階数を書く場所はこの実行例だけにしており、他の文書へ段階数を数字で手書きすると文書検査が失敗します。

一つの経路だけを繰り返す場合は、たとえば`cargo xtask test trap`を使います。
最終確認では`cargo xtask check`へ戻り、ホストとゲストの全経路を検査してください。

### Linux CIとローカル検証の対応

GitHub Actionsは`ubuntu-24.04`へ`qemu-system-misc`と`dosfstools`を導入し、Rust 1.98.0、RV64GCとRV32IMのベアメタルターゲット、rustfmt、Clippyを固定します。
CIはpull requestの作成・更新時と、`main`へのpush時に実行します。
リポジトリ内のPRブランチへpushしてもpull request側の実行だけが始まるため、同じコミットを二重に検査しません。
キャッシュするのはCargoのレジストリーとGitデータ、ワークスペースの`target`だけです。
その後に実行するプロジェクト固有のコマンドは、ローカルと同じ`cargo xtask setup`と`cargo xtask check`だけです。
CI専用の検証スクリプトを持たないため、開発者が手元で通した入口とCIの判定がずれにくくなります。

## よくある失敗

- `missing Rust target`：`rustup target add riscv64gc-unknown-none-elf --toolchain 1.98.0`を実行し、`cargo xtask setup`を再実行します。
- `qemu-system-riscv64`がない：macOSでは`brew install qemu`、Ubuntuでは`sudo apt-get install qemu-system-misc`を使います。
- `fsck.fat`がない：macOSでは`brew install dosfstools`、Ubuntuでは`sudo apt-get install dosfstools`を使います。
- `fsck.fat reported problems in the disk image`：guestの検査が通っても、kernelが書いたFAT32の構造が壊れています。
  メッセージが示すimageを`fsck.fat -n -v`で読み、最後に書き込んだ経路から疑います。
- Clippyで停止する：結果の要約直前にある段階のコマンドを単独で実行し、最初の警告を修正します。
  `#[allow]`でまとめて抑制せず、原因を取り除きます。
- QEMUが時間切れになる：保存されたUART記録の最後の初期化行を探します。
  QEMUが残っていないことも確かめ、同じ`cargo xtask test <filter>`で再現します。
- マーカーがない：終了ステータス0だけを見ず、期待するマーカー、実際の記録、対応するカーネル機能を照合します。
- シェルの出力が足りない：`minios> <command>`というエコーと各応答の順を追い、毎回プロンプトへ戻っているか確認します。

## 演習

`cargo xtask test memory`を実行し、段階の見出し、メモリーマーカー、経過時間、成功の要約を探してください。
次に、`xtask/src/qemu.rs`のメモリーマーカーを一時的に一文字だけ変えます。
終了ステータスが0でも、検証部が記録付きで失敗することを確認してください。
確認後は変更を戻し、`cargo xtask check`で全経路を再検証します。

## 次の章

[第10章「UART対話シェル」](10-shell.md)へ戻ると、対話検証部が観測するコマンド処理を読み直せます。
次は[第12章「次に作るもの」](12-next-steps.md)で、現在のU-mode実行をschedulerや複数processへ広げる場合の境界を確認します。
