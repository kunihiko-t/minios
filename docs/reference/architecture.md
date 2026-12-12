# MiniOSの全体構成

MiniOSは、ハードウェアに依存する処理を小さい境界へ閉じ込め、純粋なロジックをホストでテストできるライブラリーへ分けています。
静的RISC-V 64 ELFをMiniBundle boot payloadから検証し、U-modeで`write`と`exit`を実行して所有frameを回収します。
user ELFはRust製guest crateからbuildし、`cargo xtask bundle`でMiniBundleへ格納します。
NEORV32向けRV32IMカーネルは、M-modeで起動してUARTシェルを実行する別の小さな経路です。
依存方向はシェルとカーネルの入口から型の付いたAPIへ向かいます。
上位モジュールがCSR、SBIのレジスター、UARTのoffset、PTEのbit列を直接操作することはありません。

[Sv39と実行前ELFロードの構成図](../assets/sv39-loaded-image-architecture.html)は、起動後にactiveになるカーネルアドレス空間と、ELF loaderが構築するinactiveな`LoadedImage`を一枚で示します。
図は全体の責務と所有権に絞り、Sv39の三段page walkとELFの全拒否分岐を[第13章](../guide/13-sv39.md)と[第14章](../guide/14-elf-loading.md)へ残しています。

## カーネルのモジュール境界

### バイナリーの入口とリンク

- `kernel/linker.ld`：`_start`、ページ境界へそろえたELFセクション、BSS、64 KiBの起動用スタック、`__kernel_end`を定義します。
- `kernel/src/arch/riscv64/entry.S`：OpenSBIの`a0/a1`を保持し、スタックとBSSを準備して`kernel_main`へ渡します。
- `kernel/linker_neorv32.ld`：NEORV32の内蔵IMEMとDMEMへRV32のセクションを分け、`.data`の格納元と実行先を定義します。
- `kernel/src/arch/riscv32/entry.S`：スタックを設定し、`.data`をIMEMからDMEMへコピーしてBSSをゼロ化した後、`kernel_main32`を呼びます。
- `kernel/src/main.rs`：ハートID、トラップ、物理フレームアロケーター、カーネルアドレス空間、Sv39、タイマー、U-mode test、boot payload、シェルを順に接続します。
  RV32ではUARTを初期化し、対話シェルへ直接進みます。

### `arch/riscv64`

- `mod.rs`：RISC-V専用のassembly codeと`csr`、`sbi`、`trap`をまとめる境界です。
- `csr.rs`：`scause`、`sepc`、`stval`、`time`、`sstatus`、`sie`、`sip`の読み取りと、S-modeや各bitの不変条件を要求する`unsafe`な書き込みを提供します。
  `activate_sv39`はroot PPNから`MODE=8`の`satp`値を作り、`csrw satp`の直後に`sfence.vma`を実行します。
- `sbi.rs`：`set_timer(deadline)`、型の付いたreset種別と理由、`system_reset`、割り込みを無効にした`wfi`、SBI HSMの`hart_start`、SBI IPIの`send_ipi`を提供します。
  共通の`SbiRet`と`SbiError`には、ホストでテストできるlibrary型を再利用します。
- `user.S`：`sscratch`と`sp`を交換して専用kernel trap stackへ全registerを保存し、`sret`でU-modeと往復します。
  trap入口は、`__run_user`がkernel stackの固定headerへ保存したkernelの`tp`を読み戻してからhandlerを呼びます。
- `trap.S`：S-modeで発生したtimerなどのtrapを保存し、既存のS-mode handlerへ渡します。
- `trap.rs`：`scause`を`Interrupt`と`Exception`へ分け、Direct modeの`stvec`初期化、timerとexternal割り込みの振り分け、breakpointの受け入れテスト、予期しないtrapの診断を担当します。
  external割り込みはPLICの`claim`でsourceを確定し、UART sourceは`drivers::uart`の受信処理へ、virtio sourceは`drivers::virtio_mmio`のinterrupt ackへ渡してから`complete`で締めます。

### 機器とコンソール

- `drivers/goldfish_rtc.rs`：QEMU `virt`のGoldfish RTCからUnix時刻をnanosecondで読みます。kernelは起動時のbare modeで1回だけ呼び、以後は`time` CSRで時刻を進めます。得た時刻はFAT32のentryの作成・更新日時にも使い、Unix時刻からUTCの暦への変換はguestの`date`と共有する`minios_abi::time::DateTime`が行います。
- `drivers/plic.rs`：QEMU `virt`のPLICを初期化し、contextごとのthreshold・優先度・enable・claim/completeを提供します。
  boot hartのS-mode context番号はFDTの`interrupts-extended`から引き（`MachineSpec::plic_s_context`）、`-smp 2`でOpenSBIがhart 1からkernelを起動した場合もそのhartのcontext（QEMU `virt`では3）で受け取ります。
  UART受信とvirtio used-buffer完了の二系統のsourceをdispatchし、FDTにPLICが無いか、boot hartのcontextを記述しないmachineでは無効のままpolling経路へ退避します。
- `drivers/uart.rs`：QEMU `virt`の16550互換UARTについて、`write_byte`、`read_byte`、`has_byte`、`fmt::Write`だけを公開します。
  文字列の扱いとcommand処理は持ちません。
- `drivers/neorv32_uart.rs`：NEORV32のUART0について、ボーレート設定、送信FIFO待ち、受信確認を提供します。
- `console.rs`：書式付き出力macroの実装、待機する1 byte入力、1 byte出力、lockを使わない緊急出力を提供します。
  RV64ではUART送信を`SpinLock`で直列化し、secondary hartからの`println!`やcontrol frame送信がboot hartの出力と混ざらないようにします（緊急出力はpanic/fatal時にspin待ちできないため素通りします）。
  ターゲットに応じたUARTを選ぶため、機器のregister配置は上位モジュールから見えません。

### hartごとの状態

- `hart.rs`：hartごとのuser実行状態（実行中imageのaddress spaceとprocess、quantumの開始時刻、`ReturnToKernel`の理由と終了code）を`HartLocal`へまとめます。
  各hartは`tp`で自分の`HartLocal`を指し、dispatch loopとtrap handlerは`hart::current()`から読み書きするため、複数のhartがuser processを実行しても互いの値を上書きしません。
  slot 0はboot hart、slot 1から3はsecondary hartで（`MAX_HARTS`は4）、SBIが渡したhart id、dispatchの回数、直前にdispatchしたpidも持ちます。secondary hartのslotは、boot hartが`hart_start`の前にhart idを書いて割り当て、起きたhartは自分のhart idが書かれたslotを使います。
- `smp.rs`：複数のhartでkernelを動かす仕組みです。process table、file storage、network stack、stdinのstagingなど、kernelの共有状態は一つのticket lock（big kernel lock、BKL）で直列化します。
  user trap handlerは入口でBKLを取り、`Resume`でU-modeへ戻る直前に手放します。`ReturnToKernel`では持ったまま`__run_user`の呼び出し元へ戻り、dispatch loopが次の`__run_user`かidleの`wfi`の前に手放します。
  このためsyscallの処理はhartの間で並行しませんが、U-modeの実行は並行します。`start_all`は、boot側でないhartをhart idの小さい順にSBI HSMの`hart_start`で三つまで起こし、それぞれに専用の64 KiB bss stackとentry stubを与えます。
  選べるprocessのないhartは、BKLを手放す前にidleの印を立てて`wfi`で眠ります。別のhartがsyscallの後やdispatchで、どのhartも手を付けていない仕事（runnableのprocess、回収待ちの`killed`、期限の来たsleep）を見つけると、SBI IPIのsupervisor software割り込みで眠っているhartを一つ起こします。起きたhartもprocessを選んだ後に同じ確認をするため、仕事が残る限り次のhartへ起床がつながります。実行中のprocessを`kill`したときは、`HartLocal`の実行中processが対象と同じhartへIPIを送ります。

### 時刻

- `time.rs`：FDTの`/cpus`から発見したtimebaseと100 Hzのティック周波数、`ticks_to_millis`、`ticks`、`uptime_millis`をホストとゲストへ公開します。
  RISC-V側では、最初のSBI deadline、STIEとSIE、割り込みごとのtick加算と再予約を担当します。
  tickを数えるのはboot hartだけで、secondary hartは自分のtimerを再予約し、quantumの区切りにだけ使います。quantumの開始時刻は`time` CSRでhartごとに持ちます。

### 物理メモリー

- `memory/frame.rs`：`PhysFrame`、`FrameError`、`FrameStats`、const genericsを使う`FrameAllocator`、供給元を抽象化する`FrameSource` traitを提供します。
  `FrameAllocator::new`は、未所有の排他的な物理範囲を取得する`unsafe`な境界です。
  4 KiBのalignmentと容量は実装が検査します。
  `Clone`でも`Copy`でもない`PhysFrame`と、その値を消費する`deallocate`により、取得後のページ所有権をsafe codeから複製または偽造できません。
  `allocate`は低位から順に探し、ヒープ成長用の`allocate_at`は指定番地のframeだけを占有します。
  kernel trap stack用の`allocate_contiguous`は、指定枚数が連続する最初の空き区間をまとめて占有します。
  allocatorの管理上端はヒープ初期位置であり、ヒープ、payload窓、FDT予約を合わせた`0x8770_0000..0x8800_0000`を割り当てません。
  各境界は実行時に`fdt::MachineSpec`がDTBから導きます。
- `memory/heap.rs`：managed RAM末尾の1 MiB初期領域を16バイト粒度で分割するfirst-fit free-listヒープを提供します。
  `dealloc`はaddress昇順の空きリストへ挿入して隣接ブロックを併合し、二重解放と領域外ポインターを拒否します。
  空きが尽きると`extend_down`がframe allocatorの最上位pageを取り込んで領域を下方へ伸ばすため、ヒープとprocess frameは同一poolを動的に分け合います。
  `#[global_allocator]`経由で`alloc` crateへ供給されます。heapとframe poolのhart間の排他は`SpinLock`が担い、lockは割り込みを止めないため、割り込み内で割り当てない規約を前提とします。
- `memory/mod.rs`：物理メモリーの定数、リンカーセクションを検査する`KernelSections`、フレーム管理の名前空間を提供します。
  汎用ヒープは扱いません。

### Sv39仮想メモリー

- `vm/address.rs`：Sv39の正規仮想アドレス、4 KiBページ、VPN、44 bit PPNを型の生成時に検査します。
- `vm/pte.rs`：branchとleafのencodeとdecode、`R/W/X/U`権限、書き込みだけのleafと`W+X`の拒否を担当します。
- `vm/storage.rs`：テスト用またはQEMUの物理フレームへ、ページ境界を越えないゼロ化、PTEの読み書き、byte copyを提供します。
- `vm/table.rs`：三段page walk、新規写像、変換、ヒープ上の可変長な所有フレーム記録、構築途中と正常破棄の回収を担当します。
  `AddressSpaceStorage`は所有フレームを`Vec`で記録し、別のallocatorが破棄を拒否した場合は再試行可能な`AddressSpace`を失いません。
- `vm/kernel.rs`：`.text`、`.rodata`、writable section、起動用stack、管理対象RAM、UARTのS-mode専用恒等写像を列挙します。
  カーネルイメージとUARTの物理フレームは借用し、page tableの物理フレームだけを`AddressSpace`が所有します。

`kernel_main`が構築して`satp`へ設定するカーネル`AddressSpace`は**active**です。
この空間は`.text`を`R+X`、`.rodata`を`R`、writable sectionとstackとmanaged RAMとUARTを`R+W`で写像し、すべて`U=0`にします。
payloadがない通常bootでは予約領域は未写像です。
payloadがあるbootでは検証済みの使用pageだけをS-mode read-onlyでmapします。

### ELFの検証と配置

- `elf/header.rs`：借用したbyte sliceからELF64 headerとprogram headerをchecked parseし、little-endian、RISC-V、`ET_EXEC`を検査します。
  動的loaderを要求する`PT_INTERP`と`PT_DYNAMIC`は拒否します。
- `elf/plan.rs`：最大8個の`PT_LOAD`についてfile範囲、memory範囲、alignment、合同条件、page重複、`W+X`、entry、user range、stackとの衝突をallocation前に検査します。
  user imageはpageへ丸めた合計2,048ページまでです。
- `elf/load.rs`：検証済み`LoadPlan`からsegment、BSS、16ページのuser stackをmaterializeし、`LoadedImage`を返します。
  各user leafは`U=1`であり、`0x3ffe_f000..0x3fff_0000`のguard pageを未写像に保ちます。

ELF loaderが返す`LoadedImage`は、実行前は**inactive**です。
`load_image_with_kernel_mappings`はkernel mappingをborrowed leafとしてimageへ加え（spawnとexecは`KernelMapPlan::blocks`を渡し、2 MiBに揃った範囲をmegapageとして写す）、`UserRun::new`はkernel trap stackと直下のguard pageを連続して確保してstackを`0xa5`の模様で塗り、guard pageをimageのidentity mappingから外します。
`__run_user`が実行用rootを`satp`へ設定し、`sfence.vma`と`fence.i`を実行してからentry pointへ`sret`します。
構築失敗時はbuilderが所有frameをrollbackし、`exit`またはfatal trap後は`UserRun::reclaim`がkernel trap stack、page table、user pageを回収します。

### U-mode system call

- `user/context.rs`：entry、user stack、`sstatus.SPP=0`を持つ`UserContext`を定義します。
- `user/memory.rs`：user pointerを参照として解釈せず、pageごとに`U=1`とread権限を確認してcopyします。
- `user/syscall/`（`mod.rs`と`dispatch.rs`）：`a7`の番号と`a0`〜`a3`のargumentsから`write`、`exit`、`read`、`read_file`、`open`、`close`、`create`、`unlink`、`lseek`、`pread`、`pwrite`、`rename`、`mkdir`、`rmdir`、`getpid`、`spawn`、`waitpid`、`stat`、`fstat`、`readdir`、`exec`、`pipe`、`sbrk`、`clock`、`sleep`、`yield`、`dup2`、`kill`、`socket`、`sendto`、`recvfrom`、`fcntl`、`chdir`、`getcwd`、`realtime`、`procinfo`をdispatchします。
- `user/run.rs`：実行用address spaceとkernel trap stackを所有し、Exit control frameの後に回収します。
  `KernelStack::high_water`は塗った模様を底から走査してstackの最大使用量を返し、debug buildのpayloadはprocessを回収する前にこれを`KERNEL_STACK_BUDGET`（48 KiB）と比べて、超えていれば停止します（`cargo xtask test stack-budget`で検証）。
- `boot_payload.rs`：予約windowから固定長headerを先に検証し、manifestとELF rangeを二段目でparseします。

### 複数processとスケジューリング

- `path.rs`：processの作業directoryとpathの連結です。`resolve`は`/`始まりの絶対pathと作業directory基準の相対pathを、`.`と`..`を解決したFAT32 layerのroot相対pathへ直し、pathを受ける全syscallが`ControlSource`の手前でこれを通ります。
- `process/`（`mod.rs`、`open_file.rs`、host testは`tests/`）：再入可能な実行単位`Process`と、heap-backed `Vec`上のround-robin`ProcessTable`を定義します。
  各`Process`は`LoadedImage`（user address spaceとその所有frame）、guard page付きの専用kernel trap stack、前回中断時の`UserContext`、file descriptor table、採番されたpidを所有します。
  allocatorやframe memoryへの参照は保持しないため、生存中のprocess同士がborrowを共有しません。
  `Process::spawn`は`Box`に入れたprocessを返し、`ProcessTable`は同じ`Box`を`insert`で受け取り`take`で返すため、1 KiBを超える本体はdebug buildのsyscall経路でも値で写されません。
  fd tableはprocess内に閉じるため他processのfdを構造的に参照できず、`take`されたprocessとともに死ぬので、終了時の明示的なclose処理は要りません。
  `spawn` syscallはcallerのfd tableのsnapshotをchildの初期tableとして渡すため、childはparentが開いたfileを同じfd番号で読み書きできます。
  fdのentryは`FdEntry` enumで、file fdは`ProcessTable`所有の`OpenFileTable`（`open_file.rs`）内のid、pipe端は同じく`PipeTable`内のpipe idと方向だけを持つため、snapshot継承や`dup2`の複製先は同じopen file descriptionやpipeを指します。open file descriptionの`FileDesc`とoffset、pipe本体のbufferは共有される一方、fd entry自体は各processのtableへ閉じるため、`close`は互いに影響しません。両tableのslotは参照計数を持たず、生死は全processのfd tableの走査から決まります。
  pidは`insert`のたびに`next_pid`から単調採番され再利用されないため、終了frameが参照するpidと後続processのpidは衝突しません。tableは`Vec`なのでメモリーはlive process数に比例し、admission capは`MAX_PROCS`（8）です。manifestのimage上限（4）より大きいため、manifestの全imageを起動した後も`spawn`の枠が残ります。
- manifest v2のbundleは`image=`sectionごとに`elf=<offset>,<len>`で共有ELF領域内のrangeを宣言し、初回spawn列はmanifest順にpid 0から採番されます。
- U-mode実行中のsupervisor timer割り込みは`user/trap.rs`が`TrapAction::Timer`へ分類し、trap handlerはtickを再アームしてから`Preempted`のoutcomeでkernelへ戻ります。
  切り替えはtrap内ではなく`run_boot_payload`のdispatch loopが行うため、kernel trap stackは常に「実行中process専用」の不変条件を保ちます。
- `-smp 2`以上では、payloadの開始時にboot hartがsecondary hartを三つまで起こし、全てのhartが同じdispatch loop（`schedule`）を回します。
  各hartは`pick_next`で実行中でないprocessを選び、`on_cpu`を立ててからBKLを手放して`__run_user`へ入ります。`on_cpu`の間は他のhartがそのprocessを選ばず、`take`もそのprocessを取り出しません。
  別のhartで実行中のprocessが`kill`されると、そのprocessは次のtrapでsyscallもfaultも処理せずにkernelへ戻り、`on_cpu`を下ろした後のloopが`EXIT_CODE_KILLED`として回収します。
  PLICの割り込みはboot hartのcontextへ届きますが、loop先頭の`console::stdin_pending`はどのhartからでもBKLの下でclaimします。
  idleの`wfi`で眠るhartは、別のhartが仕事を見つけたときのIPIで起き、次のtick（10 ms）を待たずにtableを見直します。U-modeの実行中に届いたIPIは、trap handlerが`sip.SSIP`を下ろして同じprocessへ戻ります。
- processの`exit`またはfatal trapでtableから取り除き、fd tableごと全所有frameを回収してから次を選びます。
  manifest v2では終了を`PROC_EXIT` frame（pidと終了code）で個別に通知し、v1の単一imageでは従来の`EXIT` frameを維持します。
  正常終了したprocessの`(pid, code)`は`MAX_PROCS`件上限の終了台帳へ記録され、`waitpid`が1回だけ消費します。
- `read`は入力未到着のとき`SyscallFlow::Blocked`を返し、`sepc`をecallへ戻してkernelへ戻ります。
  processは`BlockedOnStdin`として再選対象から外れ、UARTのdata-readyを検出した時点で起こされ、同じecallをやり直して完了します。
  全processが待ちへ入ったidleでは、dispatch loopがBKLを手放して`wfi`で眠り、UART受信割り込み、別のhartのIPI、次のtickのどれかで起床してからtimerのpendingを処理します。externalのpendingはloop先頭の`console::stdin_pending`がclaimします。
  残りがpid待ちかpipe待ちだけで、stdin・device I/O・timerの起床源もない場合は、`ProcessTable::deadlocked`が閉路を判定してpayloadを異常終了します。
  `waitpid`も同じBlocked再実行モデルで、対象processがliveなら呼び出しprocessを`BlockedOnPid`へ移し、対象の終了で起こして終了codeを返します。
  `pipe`の`read`/`write`も同じモデルで、空のread（write端がlive）と満杯のwrite（read端がlive）は呼び出しprocessを`BlockedOnPipe`へ移し、同pipeへのdata到着・空き発生・端のclose・process終了で起こしてecallをやり直します。
  file I/Oも同じモデルで、virtioのrequest完了が短期poll内に来ない場合は呼び出しprocessを`BlockedOnIo`へ移し、used-buffer割り込みが届いた時点で起こして同じecallをやり直します。
  retryは`in_flight`なrequestの完了をused ringから回収するため、desc chainの再投入は起きません。
  この中断が許されるのは`read`/`pread`/`open`/`stat`/`readdir`などの読み取り系だけで、`write`/`pwrite`/`create`/`unlink`/`rename`/`mkdir`/`rmdir`のような更新系は部分commitを残したままやり直すと壊れるため、opの間だけ`WouldBlock`を無効にしてrequestをinlineで完結させます。
  更新系のopは、別processの読み込みがdeviceに残っていれば、その完了を待ってから自分のrequestを流します。
  Stdin frameの受信は`StdinStaging`内の再開可能なdecoderがbyte単位で蓄積し、frame途中でbyteが尽きた再試行は`WouldBlock`として再び`Blocked`へ戻るため、受信途中の間も他processが進み続けます。

### シェル

- `shell/line.rs`：容量が固定された印字可能ASCII buffer、Backspace、入力超過状態の保持、状態の初期化を純粋なロジックとして提供します。
- `shell/command.rs`：前後の空白を除いた入力をcommand列挙型へ分類するだけで、UARTとglobal状態へ作用しません。
- `shell/mod.rs`：UARTのpollingとecho、prompt、commandの振り分けを担当します。
  RV64ではtimerの読み取り用APIと一つだけ存在するallocatorへの参照を使い、`shutdown`をSBI reset境界へ渡します。
  RV32では`uptime`を`cycle`カウンターから、`memory`をIMEM/DMEMのリンカー境界から求め、`shutdown`を`wfi`による停止として実行し、CRLFのLFを一度だけ読み飛ばします。

### ホストでテストできるライブラリー

- `kernel/src/lib.rs`：trap原因の解読、物理メモリー、Sv39、ELF、SBI戻り値の変換、シェルの純粋ロジック、時刻変換を公開します。
  RISC-V runtimeだけで使う実装は`cfg(target_arch = "riscv64")`で分離します。
- `kernel/src/sbi.rs`：SBIのerrorと値を変換する純粋な規約を定義します。

## `xtask`のモジュール境界

- `xtask/src/main.rs`：process引数、読みやすいerror、終了statusだけを担当します。
- `console.rs`：`cargo xtask sh`が端末とQEMUのUARTをつなぐための変換で、UARTのbyte列をcontrol frameへ分ける`FrameStream`と、端末入力を`Stdin` frameへ包む`stdin_frames`を持ちます。
- `cli.rs`：`setup`、`build`、`run`、`sh`、`bundle`、`test`、`check`と、user-entry、user-trap、user-syscall、user-exit、payload、payload-args、payload-stdin、file、file-fd、file-write、file-unlink、file-seek、file-rename、file-mkdir、file-spawn、file-waitpid、file-stat、file-readdir、file-exec、file-fdinherit、file-pipe、user-heap、user-sleep、user-dup、spawn-args、user-shell、schedを含む引数構文を定義します。
- `tools.rs`：rustc、rustup target、QEMUの検出、version解析、環境別の修正commandを担当します。
- `cargo.rs`：Cargoの子process、cross build、ELFのpath、commandと出力の診断を担当します。
- `guest.rs`：Rust guestのrelease buildと、kernelのELF parserによる配置契約のhost検査を担当します。
- `bundle.rs`：manifestの生成と検証、MiniBundleの正規配置、複数imageの連結と`elf=`range記録、SHA-256 digest、`cargo xtask bundle`のfile出力を担当します。
- `qemu.rs`：QEMU `virt`の引数、MiniBundle loader、marker mode、制限時間、並行した出力の読み取り、childのkillとwait、記録の検証を担当します。
  `user-exit`、`payload`、`payload-args`、`payload-stdin`経路はstdout、必要な場合はstderr、Exit、回収をcontrol frameで観測します。
  `payload-args`経路のbundleにはbuild済みRust guestを格納します。
  `sched`経路は二つのguestを持つmanifest v2 bundleを通常カーネルへ渡し、stdoutの交差と`PROC_EXIT` frameを検査します。
- `docs.rs`：リポジトリ内の相対Markdown linkと、第1章から第25章までの七つの必須節を検査します。
  code fence、同じ長さのbacktickによるinline code、escapeされた区切り文字はlink解析から除きます。
- `lib.rs`：公開commandを段階の計画へ変換し、RV64とRV32のクロスビルド、host test、user runtimeとpayloadのQEMU testを実行します。

## Rustユーザープログラム

- `guest/src/lib.rs`：全guest programが共有する`minios_guest` libraryであり、`_start`と、panicの場所と内容をstderrへ書いて終了code70で終えるpanic handlerを生成する`entry!`、`print!`、`File`、`spawn`などの薄い型、生のsyscall wrapperを提供します。
- `guest/src/main.rs`：`no_std`と`no_main`の最小guestであり、`argv`を順に`write`して42で終了します。
- `guest/linker.ld`：`_start`を先頭に固定し、`.text`と`.rodata`を`0x0010_0000`からのR+X segmentへ置く配置契約を定義します。
- `guest/build.rs`：linker scriptを呼び出しcwdに依存しない絶対pathで渡します。

`cargo xtask bundle`はguestのbuild、manifest生成、MiniBundle file出力を一つの開発commandにまとめます。
`cargo xtask test payload-args`はbuild済みguestを含むbundleをQEMU loaderへ渡し、program nameと二つの引数のstdout出力、終了code、回収diagnosticをframe順序で検証します。
このguestはRV64GCとQEMU `virt`専用であり、RV32IMのNEORV32実機経路では実行しません。

## 起動からシェルまで

1. **QEMUからOpenSBIへ**：`-machine virt -m 128M -smp 1 -bios default`でfirmwareを起動します。
2. **OpenSBIから`_start`へ**：kernel ELFを`0x8020_0000`へ配置し、hart IDを`a0`、DTB addressを`a1`へ入れてS-modeへ制御を渡します。
3. **assemblyによる準備**：`_start`が`SIE`を止め、`__boot_stack_end`を`sp`へ設定し、BSSをゼロ化して`kernel_main(hart_id, dtb)`を呼び出します。
4. **bare modeの初期化**：`kernel_main`がhart IDを記録し、trap vectorと物理フレームallocatorを準備します。
5. **カーネル空間の構築**：各セクション、managed RAM、UARTを恒等写像し、activeになる`AddressSpace`を完成させます。
6. **Sv39の有効化**：root PPNを`satp`へ設定し、直後に`sfence.vma`を実行します。
7. **runtimeの継続**：activeな写像の上で最初のtimer deadlineを設定し、`[ok] timer`と`[ok] memory`をUARTへ出します。
8. **テストまたはシェル**：テスト用機能は対象を観測してmarkerを出し、通常buildはbannerと`minios> `を表示してcommandを処理します。
9. **非同期timer**：シェル実行中もSupervisor timer trapが入り、レジスターの保存、tickの更新、次のdeadline予約、レジスターの復元を経て`sret`で中断位置へ戻ります。

payload bootでは`kernel_main`がMiniBundleを二段階で検証し、manifestの各imageをprocessとしてspawnしてからround-robinでU-modeへ遷移させます。
`-smp 2`以上ではsecondary hartも同じdispatch loopへ参加し、hartの数までのprocessを同時にU-modeで実行します。
U-modeの`ecall`は`sscratch`によるstack交換を通り、`write`または`exit`を処理してからkernelへ戻ります。
U-mode中のtimer割り込みは実行中processのtrap stackへcontextを保存し、kernel側のdispatch loopが次のprocessを選んで再開します。

## NEORV32の起動からシェルまで

1. FPGAのブート機構が、カーネルのロードイメージを内蔵IMEMへ配置して`pc=0`から実行します。
2. RV32の`_start`がDMEM上端へスタックを置き、`.data`をIMEMからDMEMへコピーしてBSSをゼロ化します。
3. `kernel_main32`が96 MHzと19,200 baudの前提でUART0を初期化し、起動メッセージを出します。
4. 固定長の入力バッファーを使うシェルが`help`、`info`、`echo`、`ls`、`cat`を処理します。

この経路はOpenSBI、Sv39、タイマー、物理ページ管理、U-modeを使いません。
RV64の仕組みをそのまま縮小した構成ではなく、UARTとシェルの境界を実機へ移植するための入口です。
アプリケーション実行方式の検討記録は[NEORV32でアプリケーションを動かす方式の検討](neorv32-applications.md)にあります。

## NEORV32 read-only storage

- `storage/sd.rs`：SDHCとSDXC専用のread-only SPI driverであり、CMD17によるsector読み取りとCRC16検証を行います。
- `storage/fat32/`（`mod.rs`、`parse.rs`、`read.rs`、`write.rs`、`lfn.rs`）：read-only FAT32 parserであり、partition選択、BPB検証、root directory反復、8.3名lookupを行います。
- `drivers/neorv32_sd.rs`：GPIO bit-bangのSPI busであり、`rdcycle`基準のdelayで初期化時375 kHz以下を保ちます。
- `shell`の`ls`と`cat`：単一sessionを使い回し、型付きerrorを`sd:`接頭辞の安定messageへ写像します。

IMEM契約は実効32 KiBであり、RV32 buildは`opt-level=z`で収めます。
詳細は[NEORV32 read-only FAT32設計](sd-fat32.md)を参照してください。

## QEMU storage

- `storage/virtio_blk.rs`：virtio-mmio（modern interface）のblock driverであり、feature negotiation、単一queue、3-desc chainによるsector読み取りと書き込み、used ringのpollを行います。
- `drivers/virtio_mmio.rs`：register fileへのvolatile 32-bitアクセスと、config空間の8-bit fieldを読むvolatile 8-bitアクセスを`virtio::Mmio` traitとして実装し、host testはfake deviceへ差し替えます。
- `MachineSpec::virtio_mmio`：FDTの`virtio,mmio` nodeからMMIOベースを発見し、`with_device_pages`でS-modeの`R+W`へ写像します。
- `cargo xtask test virtio`：FAT32 disk imageを`virtio-blk-device`として接続し、`HELLO.TXT`のmount・列挙・読み取りをQEMU上で検証します。

queueとrequest bufferはframe poolが払い出した1 pageを`VirtioRegion`として所有し、恒等写像済みのため物理アドレスをそのままdeviceへ渡します。
`storage::fat32`は`SectorReader`境界で`VirtioBlk`へ差し替わるため、parser本体はRV32経路と共有です。
書き込み経路（`create_file`、`write_range`、`unlink_file`、`rename`、`create_dir`、`remove_dir`）は`SectorWriter`境界を追加で要求するため、read-only想定のRV32 SD経路では構成されません。
`unlink_file`はdir entryと先行する長い名前のrecord列を`0xe5`へ書き換えてcluster chainを解放し、削除したentryを指すfdはkernelが`ProcessTable`内の全processから失効させます。
`create_file`と`create_dir`は、8.3へ正規化できない名前をVFATのLFN record列と重複しない8.3 aliasで作ります（`storage/fat32/lfn.rs`）。列とaliasは連続slotが必要なため、directoryの終端から先へ、clusterの追加を含めて先にslotを確保してから書きます。
`rename`はentryを別のpathへ移します。同一directory内では8.3名をin-placeに書き換え（新しい名前がLFNならentryをdirectory末尾へ置き直し）、別directoryを指定した場合はrecordを新しい親のslotへ複写してsource側を削除する移動になります。fileでもdirectoryでも使え、cluster chainと内容は変わりません。in-place改名ではentryの物理位置が不変なので開いているfdは有効なままです。移動ではentryの物理位置が変わるため、kernelは全processの該当fdのwrite-back先を新しい位置へ追従させ（`relocate_file_fds`）、POSIXの「open fileはrenameしても有効」をmoveでも維持します。既存fileへのrenameはPOSIXと同じく置き換えで、消えたtargetを指すfdは`unlink`と同じく失効します。directoryのtargetは空に限り置き換えられ、fileへのdir改名は`NotDirectory`、非空dirへの改名は`NotEmpty`です。移したdirectoryの`..`は新しい親のcluster番号（root親なら0）へ更新し、directoryを自身または子孫の中へ移す指定は`MoveIntoItself`として`EINVAL`で拒否します。
`create_dir`は新しいclusterを`.`と`..`のentryで初期化してから親directoryへentryを公開し、途中の失敗では割り当てたclusterを解放してから失敗を返します。
`remove_dir`は`.`と`..`以外のentryがないことを確かめてから、`unlink_file`と同じくentry削除とchain解放を行います。

## QEMU network

- `virtio.rs`：virtio-mmio（Version 2と3）のregister offset、`Mmio` trait、desc/avail/used ringとfeature/statusの定数、`begin_init`と`setup_queue`の共通手順、`ConfigGeneration`を前後で比べてconfig空間を読み直す`read_config`を置くshared moduleであり、`virtio_blk`と`virtio_net`の両driverが使います。
- `net/virtio_net.rs`：virtio-mmioのnetwork device driverであり、`VIRTIO_NET_F_MAC`と`VIRTIO_F_VERSION_1`だけをnegotiateし、rx(queue 0)・tx(queue 1)の二つのqueueでethernet frameを送受します。
  rx bufferはMTU+headerを収めるpageを常時deviceへpostしておき（初期化ではDRIVER_OKを立ててからrx queueへnotifyします）、usedの完了を`drain_rx`がframeとして引き渡してから同じdescへ再postします。txは1件ずつsubmitし、used完了をboundedに待ちます。
  virtio_net_hdrは、VERSION_1のdeviceが`VIRTIO_NET_F_MRG_RXBUF`の有無によらず使う12 byte layoutであり、QEMUがTX/RX両方向で同じ長さを仮定することを`net-arp`検査で確認しています。
- `net/arp.rs`：ARP request/replyのcodecであり、requestへの応答組み立ても含みます。
- `net/ipv4.rs`・`net/icmp.rs`・`net/udp.rs`：IPv4 header（checksum付き）、ICMP echo、UDP datagramのcodec。TCPは対象外です。UDPはpseudo headerを含むchecksumを計算して送り、受信時に0でないchecksumを検証します（RFC 768/1122）。`net/ipv4.rs`の`Ipv4Config`はaddress・netmask・gatewayを持ち、`next_hop`が宛先からnext hop（同じsubnetなら宛先自身、外ならgateway）を選び、wireへ出せるunicastでない宛先を拒否します。
- `net/stack.rs`：`Link` traitでframeの送受を抽象化した最小network stackです。ARP cacheと自分宛ARP requestへのreply、ICMP echoへのreply、socket table（4個、各4 datagram queue）を持ち、`poll`がrxをdrainしてsocket queueへdemuxします。送信ではnext hopのMACをARPで解決し、IP headerの宛先は元の宛先のままethernet frameをnext hopへ送ります。大きなstaging bufferはheapへ置き、`Stack`自体のby-value構築は小さいためsyscall経路でもkernel stackを溢れさせません。
  guestからは`socket`/`sendto`/`recvfrom`で触れ、`recvfrom`の未受信は`BlockedOnIo`へmarkして`EAGAIN`でecallを巻き戻します。virtio-netのused-buffer割り込みがPLIC経由でclaimされるとblkと同じ通知flagでwakeし、再実行された`recvfrom`が`poll`で新着frameをqueueへ取り込みます。stack本体は`proc_runtime.rs`がpayloadのdispatch開始前にFDTのslotからprobeし、QEMU user-net既定の`Ipv4Config::QEMU_USER_NET`（guest 10.0.2.15/24、gateway 10.0.2.2）で作ります（deviceが無ければ`socket`呼び出し時に`borrow_net_stack`がlazyに再試行します）。dispatch前にprobeするのは、device initのコストを最初の`socket`呼び出しのprocess quantumへ乗せないためです。
  socket indexは`socket`を呼んだprocessのpidを所有者として記録し、他processの操作は`EBADF`で拒否します。fd tableと違ってsocket tableはprocess外の共有resourceなので、process回収時に`close_sockets_for`が所有者のsocketをまとめて解放します。
- `cargo xtask test net-arp`：`-netdev user`を持つ`virtio-net-device`を起動し、仮想networkのgateway 10.0.2.2へARP requestを送ってreplyを受け取ります。reply到達とdeviceのused-buffer割り込みがPLIC経由でclaimされたことを併せて検証します。deviceは`status=off`でconfig空間をMACの6 byteだけにし、kernelが読んだMACがQEMUへ与えた`52:54:00:12:34:56`と一致することも確かめます。
- `cargo xtask test net-ping`：同じ構成でstackをkernel上で組み、ARP解決からICMP echo往復を行います。
- `cargo xtask test net-udp`：payload経由のguestがsocket syscallsで`10.0.2.2`（slirpのhost alias）:7777のechoと往復します。harness側は`127.0.0.1:7777`でUDP echoを返し、`recvfrom`が実際に割り込み起床でdatagramを受け取ることを検証します。
- `cargo xtask test smp-boot`：`-smp 2`で起動し、boot hartがSBI HSMの`hart_start`（EID `0x48534D`）でsecondary hartを起こします。secondaryは専用のbss stackへ`sp`を切り替え、`stvec`をpark loopへ向けてから、UART lock経由の`println!`で実行証拠を残し、atomic flagを立てて`wfi`で停車します。boot hartはflag到達をdeadline内に観測します。
- `cargo xtask test smp-timer`：同じ`-smp 2`構成で、secondary hartが自分専用の`stvec` handlerでtimer割り込みを受けます。`stimecmp`はhartごとのCSRなのでSBI `set_timer`はsecondary側にだけ割り込みを立て、handlerは`sie.STIE`を降ろしてから`stvec`をpark loopへ差し替えて`sret`で復帰します。
- `cargo xtask test smp-ipi`：同じ`-smp 2`構成で、secondaryが`SSIE`/`SIE`を立てて待機したことをatomic flagで公開してから、boot hartがSBI IPIの`send_ipi`（EID `0x735049`）で対象hartへsupervisor software割り込みを送ります。secondaryのhandlerは`sip.SSIP`をクリアし、`sie.SSIE`を降ろして`sret`で復帰します。payloadのschedulerは同じ`send_ipi`でidleのhartを起こし、その経路は`smp-wake`が確かめます。
- `cargo xtask test smp-irq`：同じ`-smp 2`構成で、secondary hartがFDTから引いた自分のS-mode contextだけにGoldfish RTCのsourceを開き、alarmを過去の時刻で発火させます。secondaryはbare modeで動くため、boot hartがmapしないRTCのregisterにも直接触れます。`sstatus.SIE`を0のまま`sie.SEIE`だけを立てた`wfi`で自分の`sip.SEIP`を待ってclaimし、RTCのlineを下げてからcompleteします。boot hartは、claimされたsourceがRTCであることと、二つのhartのcontextが異なることを確かめます。
- `cargo xtask test smp-heap`：同じ`-smp 2`構成で、二つのhartが合図をそろえてから同時にkernel heapへ割り当てと解放を重ねます。各割り当てはhart固有の値で埋め、全てを確かめてから解放します。初期領域より大きい割り当てを周期的に挟み、heap lockの中からframe pool lockを取るheapの成長と、解放後の成長分の返却も競合させます。boot hartは両hartの結果と、heapの割り当て量・大きさ、frame poolの占有が開始前へ戻ることを確かめます。secondaryはbare modeで動きますが、heapとframe poolはboot hartの恒等mapと同じ物理addressにあります。
- `cargo xtask test smp-sched`：同じ`-smp 2`構成で、経過時間を読む`clock`以外のsyscallを挟まずに約400 ms計算を続けるguestを二つ、payloadとして走らせます。kernelは`__run_user`中のhart数の最大値と、hartごとのdispatch回数を数え、二つのhartが同時にprocessを実行し、両方のhartがdispatchしたときだけmarkerを出します。testはmarkerに加えて、両方のprocessが終了コード0で終わり、`spin done`が二回出て、kernelが`processes=2`を報告することを確かめます。
- `cargo xtask test smp-wake`：同じ`-smp 2`構成で、stdin待ちへ入るvictim三つと、それらを一つずつkillするkillerをpayloadとして走らせます。killerはvictimのstdin待ちを確かめ、もう一方のhartがidleで眠るのに十分な約30 msずつ計算を挟んでkillし、最後のkillの後も約100 ms計算を続けます。kernelは、idleのhartが次のtickより先にIPIで起きた回数（起床時に`sip`のSSIPが立ち、STIPが立っていない回）を数え、1回以上のときだけmarkerを出します。testはmarkerに加えて、三つのvictimの終了（終了コード75）が全てkillerの終了より先に届くことを確かめます。
- `cargo xtask test smp-stack`：同じ`-smp 2`構成で、`exit`のsyscallの中でkernel trap stackを使い切るprocessと、`yield`を繰り返すprocessをpayloadとして走らせます。kernelは溢れる前に、もう一方のhartが別のprocessのstackで`__run_user`へ入るのを待ちます。実行窓のS-mode trapの診断は、`run_user`がhartごとの`HartLocal`へ記録したstack topからguard pageを求めるため、溢れたhart自身のstackの溢れとして報告し、markerを出します。
- `cargo xtask test smp-kill`：同じ`-smp 2`構成で、眠ってからsyscallを挟まずに計算を続けるvictim三つと、それらを計算の途中で一つずつkillするkillerをpayloadとして走らせます。`kill`は、対象が別のhartで実行中ならそのhartへSBI IPIを送り、対象はsupervisor software割り込みでkernelへ戻ってから回収されます。kernelは、killされたprocessのtrapが次のtickより先にIPIで届いた回数（trap時に`sip`のSTIPが立っていない回）を数え、1回以上のときだけmarkerを出します。testはmarkerに加えて、三つのvictimの終了（終了コード75）が全てkillerの終了より先に届くことを確かめます。
- `cargo xtask test smp-four`：`-smp 4`で、`smp-sched`と同じguestを四つ走らせます。kernelは`smp-sched`と同じtest用のbuildでsecondary hartを三つ起こし、harnessは四つのhartが同時にprocessを実行したことを示す`harts=4 parallel=4`のmarkerと、四つの終了を確かめます。
- `cargo xtask test --smp 2 <test>`：`smp-*`以外のQEMU testを2 hartのQEMU `virt`で起動します。`--smp`には1から4を指定でき、`--smp 4`なら4 hartで起動します。payloadを走らせるtestでは、secondary hartもdispatch loopへ参加して全てのhartでprocessを実行します。marker modeのtestではsecondary hartはSBI HSMで止まったまま残り、kernelは1 hartのときと同じ経路を通ります。OpenSBIが抽選でhart 0以外からkernelを起動した回も、FDTから引いたhart番号とPLIC contextで同じ検査を通ることを確かめます。`cargo xtask check`は最後の段階で全QEMU testをこの構成でもう一度実行します。`--repeat <n>`を足すと同じ計画をn回続けて実行し、OpenSBIがhart 0以外から起動する回を含めて確かめられます。

addressと占有範囲は[メモリーマップ](memory-map.md)、用語は[用語集](glossary.md)を参照してください。
