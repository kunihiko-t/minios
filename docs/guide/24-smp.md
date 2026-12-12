# 24. 複数のhartでprocessを実行する

## 学習目標

SBI HSMの`hart_start`でsecondary hartを起こし、boot hartと同じdispatch loopへ参加させる流れを説明できるようになります。
hartごとに異なる実行状態を`tp`が指す`HartLocal`へ分け、複数のhartがuser processを同時に実行しても値を上書きし合わない仕組みを追います。
kernelの共有状態をbig kernel lock（BKL）一つで直列化し、trap handlerが`Resume`と`ReturnToKernel`でlockを手放す位置を変える理由を確認します。
実行中のprocessを`on_cpu`で守る規約と、選べるprocessのないhartを`wfi`で眠らせて別のhartがIPIで起こす仕組みを、`smp-sched`と`smp-wake`のQEMU testで確かめます。
syscall中にkernel stackが溢れたとき、どちらのhartでも溢れたstackとして診断できることを、`smp-stack`のQEMU testで確かめます。
別のhartで計算中のprocessを`kill`したとき、IPIでそのhartをkernelへ戻らせ、次のtickを待たずに止めることを、`smp-kill`のQEMU testで確かめます。
secondary hartを三つまで起こし、四つのhartで四つのprocessが同時に走ることを、`smp-four`のQEMU testで確かめます。

## 背景

第19章のschedulerは、一つのhartでprocessを切り替えました。
QEMU `virt`へ`-smp 2`を渡すとhartは二つ、`-smp 4`なら四つになりますが、OpenSBIがkernelへ入れるのは抽選で選んだ一つだけです。
残りのhartは、SBI HSM（Hart State Management）の停止状態に留まります。
残りのhartにもprocessを実行させるには、次の五つを解く必要があります。

1. 停止しているhartを起こし、stack、address space、trap入口を与える。
2. 実行中のprocessやquantumの開始時刻のように、hartごとに異なる値を分ける。
3. process tableやfile storageのように、全てのhartが共有する状態を守る。
4. 同じprocessを複数のhartが同時に実行しないようにする。
5. 選べるprocessがなくて眠ったhartを、仕事が生まれたときに起こす。

MiniOSは3を、kernelの共有状態全体を一つのlockで守るbig kernel lock（BKL）で解きます。
syscallの処理はhartの間で並行しなくなりますが、U-modeでの計算は並行します。
lockを細かく分けるより並行性は低いものの、第23章までのkernel codeをほぼそのまま使えます。
LinuxやFreeBSDも、SMP対応の最初の段階ではkernel全体を一つのlockで守っていました。

MiniOSが扱うhartは、boot hartとsecondary hart三つの四つ（`hart::MAX_HARTS`）までです。
`-smp 5`以上で起動しても、五つ目以降のhartは停止状態のまま残ります。
この章の説明は二つのhartを基本にし、hartが三つ以上になると変わる点はその都度述べます。

## 実装

### secondary hartを起こす

[`kernel/src/smp.rs`](../../kernel/src/smp.rs)の`start_all`は、SBI HSMの`hart_start`（EID `0x48534D`）でboot側でないhartを一つずつ起こします。
OpenSBIはどのhartからでもkernelを起動し得るため、`start_all`はhart id 0から順にboot hartを飛ばして試し、`hart_start`が存在しないhartとして拒んだ最初のidで止めます。
QEMU `virt`のhart idは0から続くため、これで`-smp`で与えたhartを全て見つけられます。
起こすのは三つまでで、戻り値は起こしたsecondary hartの数です。
`hart_start`は、指定したhartを`satp`が0（bare mode）、`sstatus.SIE`が0のS-modeで`start_addr`から走らせ、`a0`へhart id、`a1`へ`opaque`の値を渡します。
MiniOSは`start_addr`へentry stubの`secondary_entry`を、`opaque`へそのhart専用のstackの上端を渡します。
stackは一つ64 KiBのbss領域で、`SECONDARY_STACKS`へsecondary hartの数だけ並べ、`u128`の配列にして16 byte整列を保ちます。
secondary hartを一つだけ使うmarker modeの検査（`smp-boot`など）は、`secondary_of`がboot hartのidから決めた一つを`start`で起こします。

`secondary_entry`はnaked functionで、Rustのcodeへ入る前に次の三つを行います。

1. `stvec`をstub内のpark loop（`wfi`を繰り返すだけ）へ向け、`sp`を立てる前のfaultが不定な番地へ飛ばないようにする。
2. `a1`の値を`sp`へ移す。
3. `start_all`が`hart_start`の前に書いた`SECONDARY_MAIN`を読み、`a0`のhart idを保ったまま飛ぶ。

飛び先の[`secondary_main`](../../kernel/src/payload.rs)は、dispatch loopへ入るための残りの準備をします。

1. `hart::init_secondary`で`tp`を自分の`HartLocal`へ向ける（次節）。
2. `sscratch`を0にし、`stvec`をuser trap入口の`__user_trap_entry`へ向ける。第15章のとおり、入口は`sscratch`が0のtrapをS-mode実行中のtrapとして扱います。
3. `sie`へtimer割り込み（STIE）とsoftware割り込み（SSIE）だけを立てる。PLICの割り込みはboot hartのcontextへ集めるため、external割り込み（SEIE）は立てません。
4. BKLを取り、boot hartが公開した`SCHEDULER`を読んで、kernel address spaceを`satp`へ載せる。
5. `time::start_secondary`で自分の最初のtickを予約し、`schedule`でdispatch loopを回す。

`SCHEDULER`は、boot hartの`run_boot_payload`のframeに置いた`Scheduler`（process table、switch数など）を指すpointerです。
boot hartが`hart_start`の前にReleaseで書き、secondary hartがAcquireで読みます。
boot hartはBKLを取ってから`smp::start_all`を呼び、最初のprocessを`__run_user`へ送り出す直前に初めて手放します。
そのため、secondary hartがprocessを選ぶのは、boot hartが一つ目を選んだ後です。
secondary hartどうしは、BKLを待ち始めた順に選びます。
`-smp 1`ではSBIが存在しないhartとして`hart_start`を拒むため、boot hartだけで同じloopを回します。
tableが空になると、secondary hartはBKLを手放し、`sie`を0にした`wfi`で眠り続けます。
boot hartは全processの回収を確かめてから、SBIの`system_reset`でmachineを止めます。

### hartごとの状態

hartが一つなら、実行中のprocess、quantumの開始時刻、`ReturnToKernel`の理由（outcome）は、dispatch loopとtrap handlerの間で大域変数一組としてやり取りできます。
複数のhartが同時にuser processを実行すると、この一組を互いに上書きします。
[`kernel/src/hart.rs`](../../kernel/src/hart.rs)の`HartLocal`はこれらをhartごとにまとめ、`HARTS`へ`MAX_HARTS`（4）個並べます。
slot 0がboot hart、slot 1から3がsecondary hartで、SBIが渡したhart id、dispatchの回数、直前にdispatchしたpidも持ちます。
secondary hartのslotは、boot hartが`hart_start`の前に`reserve_secondary`でhart idを書いて割り当てます。
起きたhartの`init_secondary`は、自分のhart idが書かれたslotを探して使います。
slotの番号とhart idは一致するとは限りません。boot hartがhart 2なら、slot 1から3はhart 0、1、3です。

各hartは自分の`HartLocal`を`tp`（thread pointer）で指します。
RISC-VのABIは`tp`をcompilerに割り当てさせないため、hartの入口で一度書けば（`init_boot`と`init_secondary`）、kernelのcodeが書き換えることはありません。
`hart::current`は`tp`を読み、`HARTS`のどれかのslotを指していることを確かめてから返します。

ただし、U-mode実行中の`tp`はguestの値です。
[`__run_user`](../../kernel/src/arch/riscv64/user.S)はkernelの`tp`をkernel trap stack上端の固定headerへ保存し、`__user_trap_entry`はhandlerを呼ぶ前にheaderから`tp`を読み戻します。
handlerが`Resume`を返せばcontextからguestの`tp`を戻し、`ReturnToKernel`を返せば`__user_run_leave`がheaderからkernelの`tp`を戻します。

kernel stackの溢れの診断も、hartごとの値を使います。
handlerの実行中にS-mode trapが起きると、`__user_trap_entry`はそれを専用stackへ移して`rust_kernel_trap_in_user_window`へ渡し、`stval`がguard page内ならkernel stackの溢れとして報告します（第15章）。
guard pageの位置は、[`run_user`](../../kernel/src/user_trap.rs)が`__run_user`へ入る前に`HartLocal`へ記録したkernel stack topから求めます。
この値を全hartで一つの変数に置くと、一方のhartのsyscall中に別のhartが別のprocessで`__run_user`へ入ったとき、値はそのprocessのstackを指します。
溢れたhartの診断はguard pageを見つけられず、`MiniOS kernel trap`という別の失敗として報告されます。
専用stackも全hartで一つなので、owner wordを`amoswap`で0から1へ最初に替えたhartだけが使います。後から来たhartは、最初のhartがmachineを止めるまで`wfi`で待ちます。

時間には、hartごとの部分と共有の部分があります。
timerの期限はhartごとにあり、SBIの`set_timer`は呼んだhartのtimerだけを予約するため、各hartは自分のtick割り込みで自分の次のtickを予約します。
一方、`clock`と`sleep`が使う`TICKS`は、[`time::handle_interrupt`](../../kernel/src/time.rs)の中でboot hartだけが進めます。
全てのhartが数えると、経過時間がhartの数の倍の速さで進んでしまいます。
quantumの開始時刻は`HartLocal`が`time` CSRの値で持つため、各hartは自分のquantumを`TICKS`に依らず測れます。

### big kernel lock

[`smp.rs`](../../kernel/src/smp.rs)の`BigKernelLock`はticket lockです。
`lock`は`next_ticket`を`fetch_add`して自分の番号を取り、`now_serving`がその番号になるまでspinします。
`unlock`は`now_serving`を一つ進めて、次の番号のhartへ渡します。
`now_serving`の読み込みはAcquire、加算はReleaseなので、前の持ち主がlockの中で書いた値を次の持ち主が必ず読めます。
待ち始めた順にlockが渡るため、あるhartが取り直し続けても、待っている他のhartは飢えません。
`owner`には持っているhartのslot番号に1を足した値を置き、同じhartの二重取得や、持っていないhartの解放を、黙って止まる代わりに診断して停止します。

BKLは、process table、file storage、network stack、stdinのstagingなど、kernelの共有状態を守ります。
取る場所と手放す場所は次のとおりです。

- user trap handler（[`kernel/src/user_trap.rs`](../../kernel/src/user_trap.rs)の`rust_user_trap_handler_impl`）は、入口で取ります。
- syscallやexternal割り込みを処理して同じprocessへ戻る（`Resume`）なら、U-modeへ戻る直前に手放します。
- processをkernelへ返す（`ReturnToKernel`）なら、持ったまま`__run_user`の呼び出し元へ戻ります。dispatch loopは、trap窓で記録されたoutcomeの後始末と次のprocessの選択を、他のhartに割り込まれずに続けます。
- dispatch loopは、次の`__run_user`へ入る直前と、idleの`wfi`で眠る直前に手放します。

kernelのcodeがBKLを持たずに走るのは、lockを待つspinの間と`wfi`で眠る間だけです。
syscallの処理はhartの間で並行しませんが、U-modeの実行は並行します。
[`guest/src/bin/smp_spin.rs`](../../guest/src/bin/smp_spin.rs)が`clock`を読む間隔を空けているのは、syscallのたびにBKLを奪い合わず、各hartがU-modeで並ぶようにするためです。
UART出力、kernel heap、frame poolは、BKLとは別の`SpinLock`でも直列化しています。
BKLを使わないmarker modeの検査（`smp-heap`など）でも、複数のhartから安全に使えるようにするためです。

### 実行中のprocessを守る

dispatch loop（[`kernel/src/payload.rs`](../../kernel/src/payload.rs)の`schedule`と`dispatch`）は、BKLを持ったまま`pick_next`でprocessを選び、`set_on_cpu(true)`で印を付けてからBKLを手放して`__run_user`へ入ります。
`on_cpu`が立っている間、他のhartの`pick_next`はそのprocessを選ばず、`take`もtableから取り出しません。
複数のhartが同じprocessのcontextとkernel trap stackを同時に使うことを、この印が防ぎます。
`ReturnToKernel`で戻ったhartは、BKLを持ったまま`reload_context`で中断contextを回収してから`on_cpu`を下ろします。

`kill`には別の注意が要ります。
hart Aで動くprocessが、hart Bで実行中のprocessを`kill`したとします。
hart Aのtrap窓で対象を回収すると、hart Bがまだ使っているkernel trap stackとaddress spaceを解放してしまいます。
そこで`kill`は、[`ProcessTable::mark_killed`](../../kernel/src/process/mod.rs)で対象を`Killed`へmarkするだけで、回収はdispatch loopへ任せます。

- 対象が実行中でなければ、次にloopを回したhartが`killed_pids`で見つけ、`complete_process`で終了code `EXIT_CODE_KILLED`（75）の記録、`ProcExit` frameの送信、`waitpid`で待つprocessの起床、資源の回収を行います。
- 対象が実行中なら、`killed_pids`は`on_cpu`のprocessを返しません。`kill`は対象を実行中のhartへIPIを送り（次の節の最後で説明します）、対象はそのsoftware割り込みでtrapします。IPIがなくても、遅くとも次のtimer割り込みでtrapします。handlerは`current_process_killed`で自分のprocessがkillされたことを知ります。`user_trap_killed`はsyscallもfaultも処理せず、IPIのpendingを下ろす、timerを再予約する、PLICのclaimを済ませるといった割り込みの後始末だけを行って`ReturnToKernel`で戻り、`on_cpu`を下ろした後のloopが回収します。

handlerが`current_process`のpointerを解参照できるのは、`on_cpu`のprocessがtableから取り出されず、`Box`の確保先もtableの詰め直しで動かないからです。

### idleのhartを眠らせ、IPIで起こす

`pick_next`が`None`を返し、deadlockでもなければ、dispatch loopは`idle`で眠ります。
dispatch loopは`sstatus.SIE`を落としたまま回るため、timer割り込みもexternal割り込みもtrapせず、`sip`のpending bitが立つだけです。
`wfi`は`sstatus.SIE`に依らず、`sie`で許可した割り込みがpendingになれば起きます。
起床源は次のtick、別のhartのIPI、boot hartではUART受信などのexternal割り込みです。
`idle`は起きるとBKLを取り直し、timer割り込みがpendingなら`handle_interrupt`でtickを進めて戻ります。
tableを見直すのは、loopの先頭です。

眠る前には必ずBKLを手放します。
別のhartで実行中のprocessがstdinのbyteを読むのを待つ間、lockを持ったまま眠ると、そのprocessのsyscallがlockを取れずに止まり、byteはいつまでも読まれません。

眠っている間にも仕事は生まれます。
別のhartで動くprocessが`kill`、`spawn`、pipeへの書き込みなどで別のprocessを起こした場合や、sleepの期限が来た場合です。
次のtickで起きるのを待つと、最大10 msのあいだ仕事が拾われません。
そこで[`smp.rs`](../../kernel/src/smp.rs)は、hartごとの`IDLE`印と`wake_idle_hart`で、仕事を見つけたhartが眠っているhartをSBI IPI（EID `0x735049`）で起こします。

- `idle`は、BKLを持ったまま`enter_idle`で自分の印を立て、BKLを手放して`wfi`へ入ります。起きてBKLを取り直したら、`leave_idle`で印を下ろし、届いていたIPIのpending（`sip.SSIP`）を下ろします。
- `wake_idle_hart`はBKLを持つhartが呼びます。自分以外に印の立ったhartがあり、引数の`has_work`が`true`を返せば、そのうちslotの若い一つの印を下ろしてから`sbi::send_ipi`でsupervisor software割り込みを送ります。印を先に下ろすのは、同じ眠りへ二度送らないためです。眠っているhartがなければ`has_work`を呼ばず、tableの走査を省きます。
- SBIの`send_ipi`は、hart maskの基点（`hart_mask_base`）とbit列を受けます。MiniOSは基点を送り先のhart idに置いたmask 1で、そのhartだけを指します。
- 仕事の判定は[`ProcessTable::has_waiting_work`](../../kernel/src/process/mod.rs)です。どのhartも実行していないprocessのうち、runnableなもの、回収を待つ`Killed`、期限の来た`BlockedUntil`のどれかがあれば`true`を返します。

`wake_idle_hart`を呼ぶのは次の三か所です。

1. `dispatch`がprocessを選んだ直後。選んだ後も仕事が残っていれば、眠っているhartの一つに拾わせます。
2. user trap handlerが`Resume`で戻る直前（[`kernel/src/proc_runtime.rs`](../../kernel/src/proc_runtime.rs)の`wake_idle_hart_for_waiting_work`）。syscallがprocessを起こしたりspawnしたりして増えた仕事を拾わせます。
3. external割り込みのtrap。stdinやdeviceの完了を待つprocessはloopの先頭でしか起きないため、条件を付けずに起こします。

一度に起こすhartは一つです。
起きたhartもprocessを選んだ直後に1の確認を通るため、仕事が残る限り、次に眠っているhartへ起床がつながります。
仕事が一つしかないのに眠っているhartを全て起こすと、拾えなかったhartは空振りして眠り直すだけです。

印の読み書きはどれもBKLを持つ間に行うため、起こし損ねは起きません。
眠ろうとするhartは、`pick_next`の失敗から印を立てるまでを一つのlock区間で行います。
別のhartが仕事を作ったのがその区間より前なら、`pick_next`がその仕事を見つけるので眠りません。
区間より後なら、印が立っているのでIPIが送られます。
IPIが`wfi`より先に届いても、`sip.SSIP`がpendingのまま残り、`sie.SSIE`が立っているので、`wfi`はすぐに戻ります。

IPIは、U-modeでprocessを実行中のhartをkernelへ戻すのにも使います。
[`kernel/src/proc_runtime.rs`](../../kernel/src/proc_runtime.rs)の`kill_pid`は、killした対象が`on_cpu`なら、[`smp.rs`](../../kernel/src/smp.rs)の`kick_hart_running`で対象を実行中のhartへIPIを送ります。
`kill`を呼んだprocessはこのhartで実行中なので、実行中の対象は必ず別のhartにいます。
送り先は、`HartLocal`の実行中process（`current_process`）が対象と同じaddressのhartです。
processはspawnから回収まで同じ`Box`の中にあり、実行中は回収されないため、addressでhartを特定できます。
IPIを受けたhartは計算の途中でtrapし、`user_trap_killed`が`sip.SSIP`を下ろして`ReturnToKernel`で戻ります。
IPIを送らなければ、syscallを挟まずに計算を続ける対象は次のtickまで走り続け、killから回収まで最大10 msかかります。
対象を実行中のhartが`__run_user`の出入りの途中でkernelにいた場合、IPIは`sip.SSIP`のpendingとして残ります。そのhartは今のtrapの処理でkillを見つけるか、次にU-modeへ入った直後にsoftware割り込みでtrapし、同じ確認を通ります。
SBIがIPIを拒んでも対象は次のtickで止まるため、`kick_hart_running`は`send_ipi`の結果を確かめません。

QEMUとOpenSBIでは、SBIのIPIはM-modeを経由して届きます。
OpenSBIは送り先のhartのM-mode software割り込み（CLINTの`msip`）を立て、送り先で動くOpenSBIのhandlerが`sip.SSIP`を立ててから戻ります。
`wfi`で眠っているhartは、このM-modeの割り込みで起きます。
S-modeのcodeから見えるのは`sip.SSIP`だけです。

## 実行と確認

`smp-sched` testは、[`guest/src/bin/smp_spin.rs`](../../guest/src/bin/smp_spin.rs)を二つ並べたbundleを`-smp 2`で実行します。
各processは、`clock`以外のsyscallを挟まずに約400 ms計算を続けてから`spin done`を出します。
次の出力ではcontrol frameのheader byteを取り除き、payloadのtextだけを残しています。

```console
$ cargo xtask test smp-sched
...
MiniOS sched: spawned pid=0 name=spin0
MiniOS sched: spawned pid=1 name=spin1
spin done
spin done
[MINIOS_TEST] smp-sched: ok harts=2 parallel=2 dispatches=26,29
MiniOS payload: ok processes=2 switches=0
phase 1/1 passed (elapsed: ...)
summary: PASSED all 1 phases (elapsed: ...)
```

markerの`harts=2`はsecondary hartを起こせたこと、`parallel=2`は`__run_user`の中にいたhartの数が最大で2に達したことを示します。
`dispatches`は、boot hartとsecondary hartがそれぞれ`__run_user`でprocessを実行した回数で、実行ごとに変わります。
`switches`（hartが直前と別のprocessを選んだ回数）は、この実行では0でした。
preemptされたhartがloopへ戻っても、もう一方のprocessは別のhartで実行中で選べないため、同じprocessを選び直すからです。
secondary hartがschedulerへ参加しない実装では、二つのprocessが一つのhartで交互に走るため、`parallel=1`のまま`smp-sched: failed`になります。

`smp-four` testは、同じ`smp_spin`を四つ並べたbundleを`-smp 4`で実行します。
kernelは`smp-sched`と同じtest用のbuildで、harnessは4 hartのmarkerを要求します。

```console
$ cargo xtask test smp-four
...
MiniOS sched: spawned pid=0 name=spin0
MiniOS sched: spawned pid=1 name=spin1
MiniOS sched: spawned pid=2 name=spin2
MiniOS sched: spawned pid=3 name=spin3
spin done
spin done
spin done
spin done
[MINIOS_TEST] smp-sched: ok harts=4 parallel=4 dispatches=24,23,23,23
MiniOS payload: ok processes=4 switches=0
phase 1/1 passed (elapsed: ...)
summary: PASSED all 1 phases (elapsed: ...)
```

`harts=4`は`start_all`がsecondary hartを三つ起こせたこと、`parallel=4`は四つのhartが同時に`__run_user`の中にいたことを示します。
`dispatches`はslotの順に並べた各hartのdispatch回数で、kernelはどれも0でないことを確かめてから`ok`を出します。
secondary hartを一つしか起こさない実装では、kernelの判定は`ok harts=2 parallel=2`になりますが、harnessが`harts=4 parallel=4`を要求するため失敗します。

`smp-wake` testは、[`guest/src/bin/smp_wake.rs`](../../guest/src/bin/smp_wake.rs)のkiller（pid 0）と、第19章の`sched_r`を使うvictim三つ（pid 1から3）を実行します。

```console
$ cargo xtask test smp-wake
...
MiniOS sched: spawned pid=0 name=killer
MiniOS sched: spawned pid=1 name=victim1
MiniOS sched: spawned pid=2 name=victim2
MiniOS sched: spawned pid=3 name=victim3
r1
r1
r1
killer done
[MINIOS_TEST] smp-wake: ok harts=2 ipi_wakes=3
MiniOS payload: ok processes=4 switches=4
phase 1/1 passed (elapsed: ...)
summary: PASSED all 1 phases (elapsed: ...)
```

victimは`r1`を出してstdin待ちに入り、killerは`procinfo`で三つともstdin待ちに入ったことを確かめます。
すると、killerを実行していない方のhartは選べるprocessを失い、idleで眠ります。
killerは約30 msずつ計算を挟みながら、victimを一つずつkillします。
`kill`の後、killerのhartのtrap handlerは`Resume`で戻る直前に回収待ちの`Killed`を見つけ、眠っているhartへIPIを送ります。
起きたhartはloopの先頭でvictimを回収し、終了code 75の`ProcExit`を送ってから再び眠ります。

kernelの`leave_idle`は、起きたときに`sip.SSIP`が立ち、`sip.STIP`が立っていない回を、次のtickより先にIPIで起きた回として数えます。
両方が立っていれば、どちらで起きたかを見分けられないため数えません。
1回以上ならmarkerが`ok`になり、harnessはmarkerに加えて、三つのvictimの終了が全てkillerの終了（終了code 0）より先に届くことと、`processes=4`を確かめます。
IPIを送らない実装でも、眠っていたhartは次のtickで起き、killerのhartもpreemptでloopへ戻ったときに回収できるため、victimは遅くとも約10 ms後に回収されます。
終了の順序だけではIPIの有無を区別できないため、起床の経路はmarkerで確かめます。
`ipi_wakes`は通常3ですが、最初のIPIによる起床は1 ms前後かかってtickと重なりやすく、2になる回もあります。

`smp-stack` testは、第19章の`sched_b`（pid 0）と、[`guest/src/bin/smp_yield.rs`](../../guest/src/bin/smp_yield.rs)の`yield`を繰り返すpartner（pid 1）を実行します。
test用のkernelは、`sched_b`の`exit`のsyscallでBKLを取る前に、もう一方のhartがpartnerを2回dispatchするまで待ちます。
2回目のdispatchが数えられた時点で、もう一方のhartはpartnerのstackで`__run_user`を少なくとも一回通っています。
その後、`exit`の処理はkernel stackを再帰で使い切り、guard pageでpage faultを起こします。

```console
$ cargo xtask test smp-stack
...
MiniOS sched: spawned pid=0 name=trigger
MiniOS sched: spawned pid=1 name=partner
b1
b2
b3

MiniOS kernel stack overflow: sepc=0x00000000802281ea stval=0x0000000080308ef8 sp=0x0000000080308ee0 stack_top=0x0000000080319000
[MINIOS_TEST] smp-stack: overflow detected
phase 1/1 passed (elapsed: ...)
summary: PASSED all 1 phases (elapsed: ...)
```

`stack_top`は溢れたprocessのkernel stackの上端で、`stval`はその下のguard pageにあります。
kernelはmarkerを出す前に、もう一方のhartが記録したstack topが0でなく、溢れたhartのものと異なることを確かめます。
同じなら、全hartで一つの値を使う実装でも同じ診断になり、testの前提を満たさないため失敗にします。
harnessは、溢れの診断とmarkerに加えて、`b1`から`b3`が届くことと、`MiniOS kernel trap`も`ProcExit`も届かないことを確かめます。
stack topを全hartで一つの変数に置く実装では、同じ溢れが`MiniOS kernel trap: scause=0x000000000000000f ...`と報告され、testは失敗します。

`smp-kill` testは、[`guest/src/bin/smp_kill.rs`](../../guest/src/bin/smp_kill.rs)のkiller（pid 0）と、[`guest/src/bin/smp_victim.rs`](../../guest/src/bin/smp_victim.rs)のvictim三つ（pid 1から3）を実行します。
victimは引数の時間（100 ms、250 ms、400 ms）だけ眠ってから、syscallを挟まずに計算を続けます。
killerは`clock`以外のsyscallを挟まずに計算しながら待ち、各victimが計算を始めてから約50 ms後にkillします。
killerが自分のhartで計算を続けるため、計算中のvictimはもう一方のhartで実行されています。

```console
$ cargo xtask test smp-kill
...
MiniOS sched: spawned pid=0 name=killer
MiniOS sched: spawned pid=1 name=victim1
MiniOS sched: spawned pid=2 name=victim2
MiniOS sched: spawned pid=3 name=victim3
killer done
[MINIOS_TEST] smp-kill: ok harts=2 kicks=3
MiniOS payload: ok processes=4 switches=6
phase 1/1 passed (elapsed: ...)
summary: PASSED all 1 phases (elapsed: ...)
```

kernelの`user_trap_killed`は、killされたprocessのsoftware割り込みのtrapのうち、`sip.STIP`が立っていない回を、次のtickより先にIPIで戻った回として数えます。
`kicks`はその回数で、1回以上ならmarkerが`ok`になります。
harnessはmarkerに加えて、三つのvictimの終了（終了code 75）が全てkillerの終了（終了code 0）より先に届くことと、`killer done`が一回出ること、`processes=4`を確かめます。
IPIを送らない実装でも、victimは次のtickでkernelへ戻ってkillを見つけるため、終了の順序は同じです。戻った経路はmarkerで確かめます。

testのpayloadではなく手で操作して確かめるには、`cargo xtask sh --smp 2`で第23章のuser shellを2 hartで起動します（`--smp 4`なら4 hart）。
pipeline、background job、`kill`を組み合わせて、複数のhartが同時にprocessを実行し、回収する経路を対話的に試せます。

## よくある失敗

- BKLを持ったまま`wfi`で眠る：他のhartのtrap handlerがlockを取れないため、それらのhartで実行中のprocessはsyscallからも割り込みからも戻れず、payloadが止まります。
- `enter_idle`を、BKLを手放した後に呼ぶ：手放してから印を立てるまでの間に別のhartが仕事を作ると、印がまだないためIPIは送られず、仕事は次のtickまで残ります。窓が狭いため`smp-wake`はほとんどの回で通り、testでは見つけにくい誤りです。
- `on_cpu`を立てる前にBKLを手放す：別のhartが同じprocessを選び、二つのhartが同じcontextとkernel trap stackを同時に使って壊します。
- `kick_hart_running`で、IPIの送り先のmaskをslotの番号で作る：OpenSBIはどちらのhartからでもkernelを起動し得るため、slotとhart IDは一致するとは限りません。boot hartがhart 1になった回は、IPIが`kill`を呼んだhart自身へ届き、対象は次のtickまで止まりません。boot hartがhart 0の回は通るため、`cargo xtask test --repeat 10 smp-kill`のように繰り返して確かめます。
- 実行中のprocessを`kill`のtrap窓で回収する：対象のhartがまだ使っているkernel trap stackとaddress spaceを解放し、そのhartの次のtrapは解放済みのmemoryへcontextを保存します。
- 全てのhartで`TICKS`を進める：`clock`が実時間のhartの数の倍の速さで進み、2 hartなら`sleep`が指定の半分ほどの時間で戻ります。
- `sie.SSIE`を立て忘れる：眠っているhartはM-modeの割り込みで起きるため、QEMUでは`smp-wake`が通ります。しかし`wfi`へ入る前にIPIが届いた回は、SSIEのない`wfi`が残った`sip.SSIP`で戻らず、次のtickまで眠ります。SBIの仕様が約束するのはsupervisor software割り込みであり、M-modeを経由しない実装では、IPIで起きる保証そのものがなくなります。
- 溢れの診断が使うkernel stack topを全hartで一つの変数に置く：一方のhartのsyscall中に別のhartが`__run_user`へ入ると値が上書きされ、kernel stackの溢れが`MiniOS kernel trap`という別の失敗に見えます。1 hartの`kernel-stack`は通るため、`smp-stack`で見つけます。
- secondary hartで`sscratch`を0にし忘れる：HSMは`sscratch`の値を決めないため、S-modeで例外が起きると、入口はそれをU-modeからのtrapと取り違え、不定な値をstackとして使います。
- secondary hartに一つのstackを共有させる：二つ目以降のhartが同じstackの上端から`sp`を立て、先に起きたhartのframeを上書きします。secondary hartが一つの`-smp 2`では全ての検査が通るため、`smp-four`で見つけます。壊れ方は回ごとに変わり、markerが`parallel=2`に留まる回も、期限切れになる回もあります。

## 演習

[`kernel/src/smp.rs`](../../kernel/src/smp.rs)の`wake_idle_hart`で`send_ipi`の呼び出しをcomment outし、`cargo xtask test smp-wake`を実行してください。
markerは`smp-wake: failed harts=2 ipi_wakes=0`になり、testは失敗します。
それでもvictimは回収され、`killer done`とmarkerまで出力が進むことを、失敗時の診断に含まれる受信出力で確かめてください。
確認後は呼び出しを元に戻します。

同じように、[`kernel/src/proc_runtime.rs`](../../kernel/src/proc_runtime.rs)の`kill_pid`で`kick_hart_running`の呼び出しをcomment outし、`cargo xtask test smp-kill`を実行してください。
markerは`smp-kill: failed harts=2 kicks=0`になり、testは失敗します。
victimは次のtickでkernelへ戻ってkillを見つけるため、payloadは最後まで進みます。
確認後は呼び出しを元に戻します。

[`kernel/src/process/tests/table.rs`](../../kernel/src/process/tests/table.rs)の`waiting_work_counts_only_what_no_hart_is_running`は、最後にprocess 0の`on_cpu`を下ろし、`has_waiting_work`が`true`になることを確かめます。
この`true`はrunnableへ戻ったprocess 0によるもので、killされたprocess 1の扱いは確かめていません。
process 0を実行中のまま残し、process 1の`on_cpu`だけを下ろしたときに`true`になるassertを追加してください。
試験後は`cargo test -p minios-kernel process::tests --locked`を実行します。

`cargo xtask test --smp 2 sched`を実行し、第19章の1 hartの出力と比べてください。
二つのprocessが別々のhartで同時に走るため、1 hartでの`a1 < b1 < a3`という順序は保たれず、実行例では`b1 a1 b2 b3 a2 a3`の順になりました。
2 hartの`sched`の検査が、各process内の出力順序と終了codeだけを要求するのはこのためです。

## 次の章

[第25章「外部割り込みとUDP通信」](25-interrupts-and-network.md)では、この章でboot hartのcontextへ集めたdevice割り込みが、PLICのclaimとcompleteを通って待っているprocessを起こすまでを追います。
その上で、virtio-netの上に組んだ小さなnetwork stackと、guestが使うUDP socketのsystem callを扱います。
前の章は[第23章「spawn、waitpid、exec」](23-process-syscalls.md)、全章の索引は[学習ガイド](README.md)です。
