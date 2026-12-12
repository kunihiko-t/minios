# 15. U-modeでELFを実行する

## 学習目標

`LoadedImage`が所有するentryとuser stackから、U-modeへ遷移する初期contextを説明できるようになります。
`sscratch`を使うstack交換と、`ecall`からsystem call dispatcherへ至るregister規約を追います。
user pointerをkernelが直接dereferenceせず、page tableを検証してcopyする理由を確認します。
終了後にuser imageとkernel trap stackを回収する順序も確認します。

## 背景

ELF loaderが作る`LoadedImage`は、user pageとpage tableを所有しますが、そのままではCPUが実行するaddress spaceではありません。
実行時には、user pageだけでなく、U-modeからS-modeへ戻るtrap入口、kernel code、UART、kernel trap stackも到達可能である必要があります。

`UserContext`はentryを`sepc`へ、user stack上端を`x2`へ置き、`sstatus.SPP`を0にした初期状態を表します。
この状態で`sret`を実行すると、CPUはU-modeへ入ります。

## 実装

[`UserContext::new`](../../kernel/src/user/context.rs)がentry、stack、`sstatus.SPIE`を初期化します。
[`__run_user`](../../kernel/src/arch/riscv64/user.S)はkernel stack topを`sscratch`へ保存し、user用の`satp`、`sepc`、`sstatus`、整数registerを復元して`sret`します。
ELF loaderは実行pageを通常のstoreで書くため、`__run_user`は`sret`の前に`fence.i`を実行し、同じhartの後続instruction fetchへ書き込みを反映します。

U-modeでtrapが起きると、[`__user_trap_entry`](../../kernel/src/arch/riscv64/user.S)は最初の命令で`sp`と`sscratch`を交換します。
この交換により、user stackを信用して保存領域を確保せず、kernel trap stackへ全register、`sepc`、`sstatus`を保存できます。
user `sp`を退避した後、入口は`sscratch`を0にします。
これにより、syscall処理中にS-modeで起きたtrapを、入口は`sscratch`が0であることから見分けます。

kernel trap stackは[`KernelStack`](../../kernel/src/user/run.rs)が`KERNEL_STACK_PAGES`ページと直下のguard page一枚を、物理的に連続した区間として一度に確保します。
syscall処理中に`satp`へ載っているのはuser address spaceであり、kernel identity mappingはそこへ借用されています。
spawnとexecは`KernelMapPlan::blocks`で借用を写し、2 MiB境界に揃って丸ごと入る範囲をSv39のmegapage（level 1のleaf）1個として置きます。
管理RAMの約3万pageを4 KiBずつ写すと1回のspawnに数百msかかるためで、megapageにすると写すleafは数十個になります。
そこで`KernelStack::new`は、guard pageのidentity leafをuser address spaceから外します。
guard pageがmegapageの中にある場合、`AddressSpace::unmap_identity`はそのmegapageだけを同じ写像の4 KiB leaf 512個を持つtableへ分割してから外します。
分割したtableはそのprocessのaddress spaceが所有するため、他のprocessのmegapageには影響せず、`destroy`で回収されます。
stackが溢れると、隣のframeを壊す代わりにS-modeのpage faultが起きます。
入口はそのtrapを溢れたstackではなく専用stackへ移して`rust_kernel_trap_in_user_window`へ渡します。
guard pageの位置は、[`run_user`](../../kernel/src/user_trap.rs)が`__run_user`へ入る前にhartごとの`HartLocal`へ記録したkernel stack topから求めます。
全hartで一つの変数に置くと、2 hartではもう一方のhartが後から別のprocessのstackで`__run_user`へ入ったときに上書きされ、溢れを見分けられません。
`stval`がguard page内なら`MiniOS kernel stack overflow`を出して停止し、それ以外のS-mode trapも`MiniOS kernel trap`として停止します。
専用stackは全hartで一つなので、最初に使い始めたhartだけが診断を出し、後から来たhartは停止を待ちます。

guard pageが知らせるのは溢れた後であり、溢れる手前まで余裕が減ったことは分かりません。
そこで`KernelStack::new`はstackを0ではなく`0xa5`の模様で塗ります。
[`KernelStack::high_water`](../../kernel/src/user/run.rs)は底から模様のまま残った語を数え、最初に書き換わった語から上端までを最大使用量として返します。
debug buildのpayloadは、processを回収する前にこの値を`KERNEL_STACK_BUDGET`（stackの3/4、48 KiB）と比べます。
超えていれば`MiniOS payload: kernel stack pid=... used ...`を出して停止するため、深いsyscallを足したQEMU testは溢れる前に失敗します。
release buildも同じ模様で塗りますが、予算と比べるのはdebug buildだけです。
測った使用量は`KERNEL_STACK_PAGES`のコメントにあり、最も深いのは`exec`と同じELFの読み込みをchildの組み立ての下で行う`spawn`です。

最適化しないdebug buildでは、値で受け渡す大きなstructが、通るframeごとに本体分の場所を取ります。
1 KiBを超える`Process`を値で返していたころの`spawn`は、返り値を受ける各frameにその写しを置き、37,856 byteを使っていました。
いまは`Process::spawn`が`Box`に入れて返し、`ProcessTable`も同じ`Box`を`insert`で受け取り`take`で返すため、26,864 byteに収まります。

system call番号は`a7`です。
`write`は`a0=fd`、`a1=buffer`、`a2=len`を受け、`exit`は`a0=code`を受けます。
[`dispatch_syscall`](../../kernel/src/user/syscall/dispatch.rs)はこの規約を読み、戻り値またはerrnoを`a0`へ書き戻します。

[`copy_from_user`](../../kernel/src/user/memory.rs)は`start + len`のoverflowを先に拒否します。
その後はpageごとにSv39変換を行い、`U=1`かつreadableなPTEだけから最大4 KiBのkernel bufferへcopyします。
このため、user pointerをRustの参照やraw pointerとして扱わず、未写像page、S-mode専用page、read不可pageを`EFAULT`として返せます。

書き込み方向は`check_user_writable_range`が副作用の前に`EFAULT`を確定し、実際のcopyは`copy_to_user`が同じpage walkで`U`と`W`を再検査しながら物理frameへ行います。
`read`系syscallが返す`ReadComplete`は、このcopyを実行窓のhandlerが`complete_read`経由で適用します。

[`UserRun::finish_exit`](../../kernel/src/user/run.rs)はExit control frameを送ってから`reclaim`を呼びます。
[`UserRun::reclaim`](../../kernel/src/user/run.rs)はguard pageを含むkernel trap stackを返し、続いて`LoadedImage::destroy`でuser pageとpage tableを返します。
回収に失敗した値はrun内へ戻るため、呼び出し側は所有権を失わず再試行できます。
回収済みの`UserRun`を再実行すると、解放済みのpage tableとtrap stackを参照するため、二回目の`execute`はarchitecture入口へ進む前に拒否されます。

## 実行と確認

次のQEMU testはU-modeへの遷移だけを確認します。

```console
$ cargo xtask test user-entry
...
[MINIOS_TEST] user-entry: reached
```

次のQEMU testは、S-mode専用pageへのU-mode accessをtrapとして拒否します。

```console
$ cargo xtask test user-trap
...
[MINIOS_TEST] user-trap: rejected
```

`cargo xtask test user-syscall`はstdout、stderr、未知番号、不正pointerのdispatchを確認します。
`cargo xtask test user-exit`はstdout、stderr、Exit frameとframe回収を確認します。
`cargo xtask test kernel-stack`は最初のsyscallの中でtrap stackを再帰で使い切り、guard pageで止まることを確認します。
`cargo xtask test stack-budget`はpayloadの`exit`の中でtrap stackを予算より深く、guard pageには届かない深さまで使い、回収時の走査がpayloadを止めることを確認します。

## よくある失敗

- `sstatus.SPP`を残す：`sret`後もS-modeに留まるため、初期contextではSPPを0にします。
- `sscratch`へuser stackを残す：trap入口が信頼できないuser stackへ保存するため、U-modeへ入る直前にkernel stack topを置きます。
- guard pageをkernel address spaceからだけ外す：syscall処理中はuser address spaceがactiveなため、そちらのidentity mappingから外さなければ溢れを検出できません。
- 0で塗ったstackを走査する：0で初期化した配列のように0を書いた語を未使用と数えるため、使用量を少なく見積もります。
- 大きなstructをsyscallの経路で値渡しする：debug buildでは渡すたびに各frameが本体分伸びるため、`Process`のように1 KiBを超えるものは`Box`のまま受け渡します。
- `a7`以外からsystem call番号を読む：RISC-Vの呼び出し規約とずれ、`write`と`exit`を区別できません。
- user pointerを直接読む：PTEの`U`とread権限を確認せずS-modeがaccessするため、page単位のchecked copyを使います。
- Exit frameの前にimageを破棄する：終了codeの報告中に必要な状態を失うため、frame送信後に回収します。

## 演習

[`kernel/src/user/memory.rs`](../../kernel/src/user/memory.rs)のtest fixtureへ、page境界をまたぐread-only user bufferを追加してください。
copyが二つのpageから順にbyteを得ることと、二枚目をS-mode専用へ変えた場合に`Permission`を返すことを確認します。
試験後は`cargo test -p minios-kernel user::memory::tests --locked`を実行してください。

## 次の章

U-mode実行の入力になるMiniBundleは、allocatorの外に予約された物理windowから読みます。
[第16章「boot payloadを実行する」](16-boot-payload.md)では、その範囲検証、read-only mapping、QEMU loaderを追います。
