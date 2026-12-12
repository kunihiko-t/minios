# 用語集

## ABI

**Application Binary Interface（ABI）**は、関数名、レジスター、スタックのアラインメント、戻り値など、バイナリー同士の規約です。
MiniOSでは、OpenSBIが`a0/a1`で渡す起動引数、SBI呼び出しで使うレジスター、アセンブリーコードからRustへ移るC ABIが該当します。

## BKL

**Big Kernel Lock（BKL）**は、kernelの共有状態全体を一つで守るlockです。
MiniOSは複数のhartでprocessを実行するとき、process table、file storage、network stackなどをticket lock一つで直列化します。
user trap handlerが入口で取るため、syscallの処理はhartの間で並行しませんが、U-modeの実行は並行します（[第24章](../guide/24-smp.md)）。

## BSS

**BSS**は、ゼロで初期化する静的データを置くELFセクションです。
ファイルにはゼロの並びを保持せず、MiniOSの`entry.S`がRustへ入る前に`__bss_start..__bss_end`をゼロ化します。

## CSR

**Control and Status Register（CSR）**は、RISC-Vの特権状態を読み書きするレジスター群です。
MiniOSは`scause`、`sepc`、`stval`、`stvec`、`sstatus`、`sie`、`sip`、`satp`、`sscratch`、`time`などを使います。

## DTB

**Device Tree Blob（DTB）**は、CPU、RAM、機器のアドレス、割り込みなど、ハードウェア構成を表すバイナリーです。
OpenSBIはそのアドレスを`a1`で渡します。
MiniOSは起動時にこれを解析し、RAMの範囲、UARTのアドレス、timerの周波数、virtio device、PLIC、RTCの配置を`fdt::MachineSpec`として取り出します（[第18章](../guide/18-heap-and-fdt.md)）。

## hart

**ハート**は、RISC-Vで命令を独立して実行するハードウェアスレッドです。
boot payloadを実行するとき、MiniOSはOpenSBIがkernelを起動したhartからSBI HSMで残りのhartを三つまで起こし、全てのhartでprocessを実行します。
release gateは、QEMUを`-smp 1`と`-smp 2`の両方で起動して検査し、4 hartでの同時実行も`smp-four`で確かめます（[第24章](../guide/24-smp.md)）。

## IPI

**Inter-Processor Interrupt（IPI）**は、あるhartが別のhartへ送る割り込みです。
MiniOSはSBIのIPI拡張でsupervisor software割り込みを送り、選べるprocessがなくて`wfi`で眠るhartを、仕事が生まれたときに起こします。
別のhartで実行中のprocessを`kill`したときにも、そのhartへ送ってU-modeからkernelへ戻らせ、次のtickを待たずに止めます。

## ISA

**Instruction Set Architecture（ISA）**は、CPUが実行できる命令、レジスター、特権の仕様です。
ゲストのターゲットは、RISC-V 64のRV64GCです。

## MMIO

**Memory-Mapped I/O（MMIO）**は、機器のレジスターを物理アドレスへ割り当てる方式です。
UARTのベースアドレス`0x1000_0000`はRAMではなく、その読み書きが機器への操作になります。

## next hop

**next hop**は、IPv4 packetを載せたethernet frameを最初に受け取るhostです。
宛先がsubnet maskで決まる自分のsubnetにあれば宛先自身、subnetの外にあればdefault gatewayです。
IP headerの宛先は最終的な宛先のままで、ethernetの宛先MACだけがnext hopのものになります。
MiniOSのnetwork stackは`Ipv4Config::next_hop`でnext hopを選び、QEMU user-netでは`10.0.2.0/24`の外の宛先をgatewayの`10.0.2.2`へ渡します（[第25章](../guide/25-interrupts-and-network.md)）。

## OpenSBI

**OpenSBI**は、RISC-V Supervisor Binary Interfaceのファームウェア実装です。
QEMUからM-modeで起動し、MiniOSをS-modeへ渡した後、タイマーの予約、hartの起動、IPIの送信、システムリセットを仲介します。

## page

**ページ**は、メモリーを固定サイズで管理する単位です。
MiniOSの物理ページは4 KiBで、先頭アドレスは4096バイト境界にそろえます。
`PhysFrame`は、アロケーターから払い出された1ページの排他所有を表す値です。
`Clone`と`Copy`を実装せず、解放時に消費されます。
この値を作る`unsafe`な境界は、同じアドレスを表す別の値と、別のサブシステムによる所有がないことを呼び出し側へ要求します。
アラインメントは検査できますが、ハードウェア上の所有者重複は自動検出できません。

## PLIC

**Platform-Level Interrupt Controller（PLIC）**は、機器の割り込みの信号線を受け止め、hartと特権modeの組（context）ごとに配送する割り込みcontrollerです。
kernelはclaim registerを読んで割り込みのsource番号を受け取り、処置を終えたら同じ番号を書き戻してcompleteします。
MiniOSは、UARTとvirtio deviceの割り込みをboot hartのS-mode contextへ集めます（[第25章](../guide/25-interrupts-and-network.md)）。

## privilege mode

**特権モード**は、RISC-Vにおける権限レベルです。
OpenSBIはMachineモード、MiniOSのカーネルはSupervisorモード、ユーザープログラムはUserモードで動きます（[第15章](../guide/15-user-mode.md)）。

## SBI

**Supervisor Binary Interface（SBI）**は、S-modeのソフトウェアがファームウェアへタイマーやリセットを依頼する標準ABIです。
MiniOSはTIME拡張、SRST拡張、hartを起動するHSM拡張、IPI拡張を使います。

## slirp

**slirp**は、QEMUの`-netdev user`が使う、QEMUの中で動く小さなTCP/IP stackです。
root権限なしで、guestに`10.0.2.0/24`の仮想networkを見せます。
gatewayの`10.0.2.2`はhost自身の別名を兼ね、guestがそこへ送ったUDP datagramはhostの`127.0.0.1`の同じportへ届きます（[第25章](../guide/25-interrupts-and-network.md)）。

## trap

**トラップ**は、例外または割り込みにより、通常の制御の流れから特権ハンドラーへ移る事象です。
`scause`が種類、`sepc`が中断位置、`stval`が追加情報を表します。

## UART

**Universal Asynchronous Receiver/Transmitter（UART）**は、MiniOSのコンソールに使う、1バイト単位のシリアル機器です。
QEMU `virt`の16550互換実装を標準入出力へ接続します。

## virtqueue

**virtqueue**は、virtio deviceとdriverがmemory上で要求と完了をやり取りするring構造です。
driverはdescriptor tableに並べたbufferをavail ringで渡し、deviceは処理を終えたbufferをused ringで返します。
MiniOSのvirtio-blkは1本、virtio-netは受信と送信の2本のqueueを使います（[第20章](../guide/20-virtio-blk.md)、[第25章](../guide/25-interrupts-and-network.md)）。

## volatile access

**volatileアクセス**は、この読み書き自体を省略または統合してはいけないとコンパイラーへ伝えるメモリーアクセスです。
MMIOには必要ですが、スレッド間の同期と不可分な操作を保証するものではありません。
