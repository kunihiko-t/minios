# 25. 外部割り込みとUDP通信

## 学習目標

deviceの割り込みをhartへ届けるPLICの仕組みを、source、優先度、enable、threshold、claimとcompleteの役割に分けて説明できるようになります。
hartと特権modeの組であるcontextの番号をDevice Treeの`interrupts-extended`から求め、UARTとvirtio deviceの割り込みをboot hartのS-mode contextへ集める流れを追います。
level-triggerの割り込みは、deviceの側でmaskかackをしてからcompleteしないと止まりません。その理由を確認します。
virtio-netの二つのvirtqueueでethernet frameを送受し、その上にARP、IPv4、ICMP、UDPを重ねた小さなnetwork stackを追います。
guestの`socket`、`sendto`、`recvfrom`は、datagramの到着を待つprocessを`BlockedOnIo`で眠らせ、virtio-netの受信割り込みで起こします。この仕組みを`net-udp`と`net-sock`のQEMU testで確かめます。

## 背景

第19章のdispatch loopは、選べるprocessがなくなると`wfi`で眠り、timer割り込みかUARTの受信で起きました。
第20章のvirtio-blk driverも、requestの完了が遅ければprocessを`BlockedOnIo`へ退避し、割り込みで起こしました。
この章では、二つの章が前提にしてきた外部割り込みの経路そのものを扱います。

RISC-Vのhartが受け取れるS-modeの外部割り込みは、`sip.SEIP`の1 bitだけです。
一方、QEMU `virt`にはUARTと最大8台のvirtio-mmio deviceがあり、それぞれが割り込みの信号線を持ちます。
多数の信号線を受け止め、どのhartのどの特権modeへ届けるかを決めて`SEIP`を立てるのが、PLIC（Platform-Level Interrupt Controller）です。
kernelは`SEIP`で起こされたら、PLICへ「どのsourceか」を問い合わせて処置し、処置が済んだことを伝えます。

networkは、割り込みがなければ成り立たない典型です。
frameは相手の都合でいつでも届くため、datagramを待つprocessをpollingで回し続けるとCPUを使い切ります。
待つprocessを眠らせ、frameの到着を割り込みで知って起こす形にすれば、待っている間に他のprocessが走れます。

QEMUの`-netdev user`は、root権限なしで使える仮想networkです。
QEMUの内部にslirpという小さなTCP/IP stackが動き、guestには`10.0.2.0/24`のnetworkに見えます。
guestの既定addressは`10.0.2.15`で、gatewayの`10.0.2.2`はhost自身の別名も兼ねます。
guestが`10.0.2.2`のUDP portへ送ったdatagramは、hostの`127.0.0.1`の同じportへ届きます。

`/24`は、addressの上位24 bit（`10.0.2`）が自分と同じ宛先を、同じlink上の相手とみなすという意味です。
同じlink上の相手へは、ARPでその相手のMACを問い、ethernet frameを直接届けます。
subnetの外の宛先へは、frameをgatewayのMACへ送り、その先の配送をgatewayへ任せます。
IP headerの宛先は最終的な宛先のままで、ethernetの宛先だけがgatewayになります。
frameを最初に受け取るこのhostを、next hopと呼びます。
slirpがARPに答えるのはgatewayの`10.0.2.2`とDNSの`10.0.2.3`だけで、subnetの外の宛先へのUDPはhostのsocketから送り出します。

## 実装

### PLICのregister

[`kernel/src/drivers/plic.rs`](../../kernel/src/drivers/plic.rs)は、QEMU `virt`のPLICを扱う最小のdriverです。
baseはDevice Treeの`riscv,plic0`か`sifive,plic-1.0.0`互換のnodeから得て、QEMU `virt`では`0x0c00_0000`です。
registerは次の四種類で、どれも32 bitです。

| 領域 | offset | 意味 |
| --- | --- | --- |
| priority | `4 * source` | sourceごとの優先度。0は「配送しない」 |
| pending | `0x1000 + 4 * (source / 32)` | sourceごとのpending bit |
| enable | `0x2000 + 0x80 * context + 4 * (source / 32)` | contextごとに、どのsourceを受け取るかのbitmap |
| threshold・claim | `0x20_0000 + 0x1000 * context`（claimは+4） | contextごとの閾値と、claimとcompleteの窓 |

sourceは、優先度がcontextのthresholdより高く、そのcontextのenable bitが立っているときだけ配送されます。
MiniOSは使うsourceの優先度を1、thresholdを0にして、enable bitだけで配送先を選びます。
source番号はQEMU `virt`の配線で決まり、UART0が10、virtio-mmioのslot `i`が`i + 1`（1から8）です。
ただしvirtioの番号は、slotの並びから推測せず、Device Treeの各nodeが宣言する`interrupts`の値（`virtio_mmio_irq[slot]`）を使います。
nodeの列挙順がslotの順と一致するとは限らないからです。

### contextを求める

PLICのcontextは、hartと特権modeの組です。
enable bitmapとthreshold・claimの窓はcontextごとに分かれ、hartは自分のcontextに開いたsourceだけを`sip.SEIP`として受け取ります。
QEMU `virt`ではhart `n`のM-modeがcontext `2n`、S-modeがcontext `2n + 1`ですが、MiniOSは番号を推測しません。

PLICのnodeの`interrupts-extended`は、`<phandle cause>`の組を並べたpropertyです。
組の位置がcontext番号で、phandleはどのhartの割り込みcontrollerかを、causeは9（S-mode external）か11（M-mode external）かを示します。
[`kernel/src/fdt.rs`](../../kernel/src/fdt.rs)の`plic_s_contexts`は、cause 9の組を探してhartごとのS-mode contextを記録します。
`-smp 2`でOpenSBIがhart 1からkernelを起動した回では、boot hartのcontextは1ではなく3になります。

kernel address spaceには、PLICのbaseからboot hartのcontextのclaim blockの終わりまでを、S-modeのR+Wで写します（`KernelMapPlan::with_plic_page`）。
context 1なら`0x20_2000` byte、context 3なら`0x20_4000` byteの窓です。

### 割り込みの経路を立てる

`kernel_main`は、Device TreeがPLICとboot hartのS-mode contextを記述しているときだけ、次の順で経路を立てます。

1. `plic::init`がbaseとcontextを記録し、`Context::open`でthresholdを0へ下げる。
   OpenSBIは各hartの起動時に、そのS-mode contextを全source無効、threshold 7で初期化するため、受け取る側が自分で開きます。
2. `plic::enable(UART_IRQ)`がUARTのsourceの優先度を1にし、boot hartのcontextのenable bitを立てる。
3. `Uart::enable_rx_interrupt`が16550のIER（Interrupt Enable Register）のbit 0を立て、受信byteの到着でdeviceが信号線を上げるようにする。
4. `sie.SEIE`を立て、hartが`sip.SEIP`で割り込みを受けるようにする。

virtio deviceのsourceは、driverの初期化が成功した後で`plic::enable`します。
Device TreeにPLICが無いmachineでは、この経路を立てずに全てpollingのまま動きます。

### claimとcomplete

[`plic::handle_external_pending`](../../kernel/src/drivers/plic.rs)は、boot hartのcontextのclaim registerを0が返るまで読み続けます。
claim registerを読むと、PLICは最優先のpending sourceの番号を返してそのpendingを下げます。
処置を終えたら、同じ番号をclaim registerへ書き戻します（complete）。
completeするまで、PLICはそのsourceの次の割り込みを同じcontextへ配送しません。

UARTとvirtioの割り込みは、どちらもlevel-triggerです。
PLICの仕様では、completeを受け取った時点で信号線がまだ上がっていれば、gatewayは同じsourceを再びpendingにします。
信号線を下げずにcompleteすると、handlerから戻った瞬間にまた割り込みが入り、他の処理へ進めません。
そこで`handle_external_pending`は、completeの前にdevice側の原因を止めます。
QEMUのPLICはcompleteの時点で信号線を確かめないため、この暴走はQEMUでは再現しません。演習で確かめます。

- UART（source 10）：`mask_rx_interrupt`でIERの受信割り込みを落とす。FIFOのbyteは読まずに残し、stdinの消費者が後で読みます。
- virtio（source 1から8）：`ack_irq_source`がslotの`InterruptStatus`を読み、定義済みのbit（used bufferのbit 0とconfig変更のbit 1）だけを`InterruptACK`へ書き戻して信号線を下げ、`BlockedOnIo`のprocessを起こすための通知flagを立てる。virtio仕様は未定義のbitを無視し、ackにも立てないよう定めています。used ringの回収は、各driverが後で行います。

UARTの受信割り込みを再び有効にするのは、stdinの消費者です。
`console::stdin_pending`と`console::read_byte`は、先に`handle_external_pending`でpendingを処置してからFIFOを確かめ、空なら`rearm_rx_interrupt`でIERを戻します。
こうすると、FIFOを読み切った後に届いた次のbyteも、割り込みで拾えます。

`handle_external_pending`を呼ぶ場所は三つあります。
kernelのtrap handlerは、`scause`が割り込み9（supervisor external）のときに呼びます。
U-modeから入ったtrapは、`handle_user_trap_locked`の`TrapAction::External`の分岐で呼び、同じuser contextへ戻ります。
dispatch loopのように`sstatus.SIE`を落としたまま待つ場所では、`stdin_pending`のような待機側のcodeが自分で呼びます。

### 割り込みで眠り、割り込みで起きる

dispatch loop（[`kernel/src/payload.rs`](../../kernel/src/payload.rs)の`schedule`）は、一周の先頭で次の二つを確かめます。

- `console::stdin_pending`：UARTのFIFOにbyteがあるか。
- `plic::take_blk_io_notified`：前回からvirtioの割り込みをclaimしたか。flagは一度読むと下がります。

どちらかが真なら、`wake_all_blocked`がblock中のprocessを`Runnable`へ戻します。
起こすのは、sleep中とkill済みを除く全てのblock中のprocessです。
`BlockedOnIo`のprocessは、第19章のstdin待ちと同じく`sepc`を戻したecallからやり直し、条件が整っていなければ再びblockします。
どのdeviceの割り込みかを区別しないため、余分に起きるprocessもありますが、やり直しが同じ判定を通るので結果は変わりません。

選べるprocessがなければ、hartは`wfi`で眠ります。
`wfi`は`sstatus.SIE`に依らず、`sie`で許可した割り込みがpendingになれば起きるため、UARTかvirtioの割り込みで戻り、loopの先頭で待っていたprocessを起こします。

第24章のとおり、device割り込みはboot hartのcontextへ集めており、secondary hartは`sie.SEIE`を立てません。
boot hartがU-modeでprocessを実行中に外部割り込みが入ると、`TrapAction::External`の分岐はclaimを済ませてから`wake_idle_hart`を呼びます。
眠っているhartがあれば、その一つがIPIで起き、loopの先頭でblock中のprocessを起こします。

### virtio-netのqueue

[`kernel/src/net/virtio_net.rs`](../../kernel/src/net/virtio_net.rs)は、device id 1のvirtio-mmio network deviceを扱います。
reset、ACK、DRIVERまでの共通手順は、第20章のvirtio-blkと同じ`virtio::begin_init`を使います。
feature negotiationで受け取るのは、`VIRTIO_F_VERSION_1`と`VIRTIO_NET_F_MAC`（bit 5）の二つだけです。
MACのfeatureがあれば、device configの先頭6 byteからMAC addressを読めます。
MACは8-bit fieldの並びなので、`Mmio::read8`で1 byteずつ8-bit幅で読みます。
virtio仕様（4.2.2.2）はconfig空間のfieldをその幅のaccessで読むよう定めており、32-bit loadで代用すると後続の`status` fieldまで読んでしまいます。
6 byteの読み取りは原子的ではないため、第20章の容量と同じく`virtio::read_config`で前後の`ConfigGeneration`を比べ、途中で変わっていれば読み直します。
deviceが示すほかのfeatureは断ります。

各frameの前には`virtio_net_hdr`が付きます。
legacyのdeviceでは、この長さが`VIRTIO_NET_F_MRG_RXBUF`の有無で10 byteと12 byteに分かれました。
VERSION_1を結んだdeviceでは`num_buffers`欄が常にあり、MRG_RXBUFの有無によらず12 byteです。
MRG_RXBUFは、1 frameを複数のbufferへ分けて受け取るためのfeatureです。
rx bufferは常に1 frameを収める長さなので、MiniOSはこれを結ばず、deviceは1 frameを1 descriptorへ書きます。

queueは二つで、queue 0がrx、queue 1がtxです。
両queueのdescriptor table、avail ring、used ringは、txの送信bufferと一緒に4 KiB整列の`NetQueueRegion`一枚へ置きます。
rx bufferは12 byteのheaderと1,514 byteのframeを収める長さで、1 pageに2個ずつ、4 pageで8個あります。
kernelはmanaged RAMを恒等写像しているため、bufferの仮想addressをそのまま物理addressとしてdeviceへ渡せます。

受信では、初期化時に8個のbufferを全てrx queueへpostしておきます。
descriptorには、deviceが書き込む領域であることを示す`DESC_WRITE`を立てます。
bufferはDRIVER_OKより前にavail ringへ積みますが、rx queueへのnotifyはDRIVER_OKを立てた後に送ります。
virtioは、DRIVER_OKより前のnotifyを禁じているためです。
`drain_rx`は`used.idx`が進んだ分だけused要素を読み、bufferの先頭12 byteを除いたframeを呼び出し側へ渡してから、同じdescriptorをavail ringへ戻します。
descriptorとbufferの対応は初期化時から変わらないため、戻すのはdescriptorの番号だけです。

送信は一度に1 frameで、`transmit`がheaderを0で埋めたframeを`NetQueueRegion`のbufferへ写します。
headerとframeはregion内で隣接するため、descriptor 1本でheader付きのframeを渡せます。
avail ringへ載せてnotifyし、used ringの完了を`POLL_LIMIT`回までpollで待ちます。

deviceはkernelと同時にmemoryを読み書きするため、公開の順序をfenceで固定します。
avail ringの`idx`を書く前に`fence(Release)`でdescriptorとbufferの更新を見せ、`QUEUE_NOTIFY`への書き込みの前に`fence(SeqCst)`を置きます。
受信側は`used.idx`を読んだ後に`fence(Acquire)`を置き、deviceが書いたbufferをその後で読みます。

driver自体はPLICに依りません。
`drain_rx`はpollでも動き、受信割り込みは`BlockedOnIo`で眠るprocessを起こすためにだけ使います。

### 小さなnetwork stack

[`kernel/src/net/stack.rs`](../../kernel/src/net/stack.rs)の`Stack`は、`Link` trait（`mac`、`transmit`、`drain_rx`）の上に組みます。
QEMU上では`VirtioNet`が`Link`を実装し、host testは送信frameへscriptした応答を返すfakeを差し込みます。

`poll`は`drain_rx`で届いたframeを最大8個までstagingへ写してから、一つずつ`handle_frame`へ渡します。
`drain_rx`の中ではdeviceを借用しているため、ARP replyやecho replyの送信は、借用を返した後に行う必要があるからです。
`handle_frame`はethernet headerのEtherTypeで振り分けます。

- ARP（`0x0806`）：自分宛のreplyならcacheへ記録し、自分のIP addressを問うrequestならreplyを返す。hardware type、protocol type、address長がEthernetとIPv4の組でないARPは、addressの位置がずれるため、読まずに捨てます。requestは、broadcastのものに加え、相手がcacheのentryを確かめるために自分のMACへunicastで送るものにも応えます。cacheは1組だけです。subnetの外への送信もgatewayのMACを使うため、QEMUの仮想networkでは事実上gatewayの1組で足ります。
- IPv4（`0x0800`）：`parse_packet`がversion、header長、全長、header checksum（RFC 1071の1の補数和）を検査し、fragmentは再構成せずに捨てる。宛先が自分のpacketだけを、ICMPとUDPへ振り分けます。
- ICMP：echo requestにはreplyを返す。宛先MACにはrequestの送信元MACをそのまま使うため、ARPを引きません。echo replyは`ping`が待つ記録へ残します。
- UDP：checksumを検証し、宛先portが一致するsocketのqueueへ積む。queueはsocketごとに4件のringで、到着順に取り出し、満杯なら届いたdatagramを捨てます。

送信側では、まず[`kernel/src/net/ipv4.rs`](../../kernel/src/net/ipv4.rs)の`Ipv4Config::next_hop`がnext hopを選びます。
stackの設定は`Ipv4Config::QEMU_USER_NET`で、addressが`10.0.2.15`、netmaskが`255.255.255.0`、gatewayが`10.0.2.2`です。
宛先とnetmaskのANDが、自分のaddressとnetmaskのANDに等しければ同じsubnetで、next hopは宛先自身です。
等しくなければ、next hopはgatewayです。
wireへ出せるunicastの宛先でなければ`None`を返し、`sendto`は1 frameも送らずに`EINVAL`で失敗します。
対象は`0.0.0.0/8`、loopbackの`127.0.0.0/8`、multicastの`224.0.0.0/4`、予約の`240.0.0.0/4`（`255.255.255.255`を含む）、自分のsubnetのnetwork address（`10.0.2.0`）とbroadcast（`10.0.2.255`）、自分自身の`10.0.2.15`です。
このstackはbroadcast、multicast、loopbackを扱わないため、これらへ送っても受け取る相手がいません。
次に、`resolve`がnext hopのMACをARPで求めます。
cacheに無ければbroadcastのARP requestを2回送り、replyが来るまで`poll`を最大100,000回繰り返します。
`send_ipv4`はTTL 64、fragmentなしのIPv4 headerにchecksumを入れ、ethernet headerを付けて送ります。
UDPのchecksumは、送信元と宛先のIPv4 address、protocol番号17、UDP長を並べたpseudo headerと、datagram全体の1の補数和から計算します（RFC 768）。
UDPのheaderには無いaddressまで覆うため、別の宛先へ誤って届いたdatagramも検出できます。
計算した値が0なら0xffffを書きます。0は「checksumを計算していない」という印に予約されているためです。
受信したdatagramは、checksumが0でなければ同じ計算で検証し、合わないものを黙って捨てます（RFC 1122）。

socketは最大4個で、local portは`49152 + index`です。
socketを開いたprocessのpidを所有者として記録し、`send_to`と`recv_from`は所有者からの呼び出しだけを通します。
明示的な`close`はなく、processの終了時に`close_sockets_for`がそのprocessのsocketを全て閉じます。
socket tableや受信bufferの大きな配列は`Box`でheapへ置き、`Stack`をsyscall経路で値として作ってもkernel stackが溢れないようにしています。

外から届くframeを解釈する経路なので、ARP、ICMP、UDPのseedを変異させたframe列を流す`cargo xtask fuzz --target net`の対象にもしています。

### socketのsystem call

guestから見えるsystem callは三つです（番号は[`abi/src/syscall.rs`](../../abi/src/syscall.rs)）。

| syscall | 番号 | 引数 | 戻り値 |
| --- | --- | --- | --- |
| `socket` | 29 | なし | socketのindex |
| `sendto` | 30 | `a0=sock`、`a1=buf`、`a2=len`、`a3=addr` | 送ったbyte数 |
| `recvfrom` | 31 | `a0=sock`、`a1=buf`、`a2=len`、`a3=addr` | 受け取ったbyte数 |

`addr`が指す`SockAddr`は8 byteで、`{ip: u32, port: u16, pad: u16}`をlittle endianで並べます。
`ip`はdotted-quadの順に並べた整数で、`10.0.2.15`なら`0x0A00020F`です。

kernelのnetwork stackは一つで、[`kernel/src/proc_runtime.rs`](../../kernel/src/proc_runtime.rs)のstatic `NET_STACK`が持ちます。
`init_net_stack`は、payloadのdispatchを始める前にDevice Treeのvirtio slotからnet deviceをprobeします。
queue用に1 frame、rx buffer用に4 frameを確保してdriverを初期化し、そのslotのPLIC sourceをenableします。
deviceが見つからなかったときだけ、最初の`socket`の呼び出しがprobeをやり直します。
probeを先に済ませるのは、重い初期化を`socket`の中で行うと、そのprocessのquantumを使い切り、途中でpreemptされ得るためです。

[`kernel/src/control.rs`](../../kernel/src/control.rs)の`socket`は、呼び出したprocessのpidを所有者としてsocketを開きます。
tableが満杯なら`EMFILE`、net deviceが無ければ`ENODEV`です。
`sendto`は、dispatch層が`copy_from_user`でpayloadと`SockAddr`を写してから`socket_send_to`へ渡し、next hopの選択とARPの解決、UDPとIPv4の組み立て、送信までを一度に行います。
ARPの解決はtrap handlerの中でpollして待ちますが、回数に上限があり、slirpのgatewayはすぐに応答するため短く済みます。
datagramの到着のように、いつ来るか分からない待ちだけを`BlockedOnIo`へ回します。

`recvfrom`は、dispatch層がpayloadと`SockAddr`を書き込める範囲かを先に確かめます。
control層の`recv_from`はまず`stack.poll`を呼び、届いていたframeをsocketのqueueへ取り込んでから一件取り出します。
queueが空なら`block_current_on_io`でcallerを`BlockedOnIo`へmarkし、`EAGAIN`を返します。
dispatch層は第19章のpipeと同じく`sepc`をecallへ戻して`Blocked`にするため、guestへ`EAGAIN`が返ることはありません。
datagramが届くとvirtio-netの受信割り込みがflagを立て、dispatch loopがprocessを起こし、同じecallの`stack.poll`がdatagramをqueueへ取り込みます。

stackの失敗は、開いていないか所有者でないsocketが`EBADF`、大きすぎるpacketとunicastで送れない宛先が`EINVAL`、table満杯が`EMFILE`、ARPの応答切れやdeviceの失敗が`EIO`へ写ります。

guestは[`guest/src/net.rs`](../../guest/src/net.rs)の`UdpSocket`を使います。
`UdpSocket::new_waiting`は、`EMFILE`の間は1 msずつ`sleep`して開き直します。
他のprocessが終了してsocketが回収されれば、有限回で開けます。

## 実行と確認

`net-arp` testは、test用のkernelがvirtio-net deviceをprobeし、gatewayの`10.0.2.2`へARP requestを送ってreplyを待ちます。

```console
$ cargo xtask test net-arp
...
[MINIOS_TEST] net: virtio-net at 0x10001000 mac=[52, 54, 00, 12, 34, 56]
[MINIOS_TEST] net-arp: gateway 10.0.2.2 at [52, 55, 0a, 00, 02, 02]
[MINIOS_TEST] net-arp: ok
phase 1/1 passed (elapsed: ...)
summary: PASSED all 1 phases (elapsed: ...)
```

`52:54:00:12:34:56`はQEMUがNICへ割り当てる既定のMACで、xtaskは`mac=`でこの値を明示し、kernelが報告した値と照合します。
xtaskはこのdeviceを`status=off`で作り、config空間をMACの6 byteだけにします。
MACを32-bit loadで読むdriverは末尾2 byteが範囲外になって`ff`と読み、照合で失敗します。
gatewayの`52:55:0a:00:02:02`はslirpの仮想MACで、末尾4 byteがIP address `10.0.2.2`の各byteになっています。
replyを受け取った後、kernelはnet deviceのsourceのclaim回数が1以上であることも確かめ、used-buffer割り込みがPLICを通って届いたことを示します。

`net-ping` testは、同じdeviceの上に`Stack`を組み、ARPの解決からICMP echoの往復までを行います。

```console
$ cargo xtask test net-ping
...
[MINIOS_TEST] net-ping: gateway 10.0.2.2 replied
[MINIOS_TEST] net-ping: ok
```

`net-udp` testは、[`guest/src/bin/net_udp.rs`](../../guest/src/bin/net_udp.rs)を通常のkernelで実行します。
xtaskはQEMUを起動する前に、hostの`127.0.0.1:7777`で受け取ったdatagramをそのまま送り返すUDP echoを立てます。
guestは`10.0.2.2:7777`へ16 byteを送り、`recvfrom`で同じpayloadと送信元を確かめてから終了code 42で終わります。
次の出力では、第24章と同じくcontrol frameのheader byteを取り除き、payloadのtextだけを残しています。

```console
$ cargo xtask test net-udp
...
MiniOS sched: spawned pid=0 name=net-udp
net-udp: echo 16 bytes from 10.0.2.2:7777
MiniOS payload: ok code=42
phase 1/1 passed (elapsed: ...)
summary: PASSED all 1 phases (elapsed: ...)
```

`net-sock` testは、[`guest/src/bin/net_hog.rs`](../../guest/src/bin/net_hog.rs)（pid 0）と`net_udp`（pid 1）を同じnetwork構成で実行します。

```console
$ cargo xtask test net-sock
...
MiniOS sched: spawned pid=0 name=net-hog
MiniOS sched: spawned pid=1 name=net-udp
net-hog: held 4 sockets
net-udp: echo 16 bytes from 10.0.2.2:7777
MiniOS payload: ok processes=2 switches=1
```

net-hogは4個のsocketを全て開き、5個目が失敗することを確かめてから終了code 42で終わります。
net-udpは`new_waiting`で待ち、net-hogの終了で回収されたsocketを開いてechoを済ませます。
どちらが先にsocketを掴むかはschedulerの順番しだいで、net-udpが先ならnet-hogがその終了を待ちます。
どちらの順でも、片方の終了後にもう片方が成功するには、終了時のsocketの回収が欠かせません。

`irq-uart` testは、第19章の`sched-io`と同じ三つのimageを、PLICの状態を出力するtest用のkernelで実行します。

```console
$ cargo xtask test irq-uart
...
[MINIOS_TEST] plic: base=0xc000000 context=1 enable=0x400 threshold=0 priority=1 ier=0x1
MiniOS sched: spawned pid=0 name=reader
MiniOS sched: spawned pid=1 name=spin
MiniOS sched: spawned pid=2 name=quick
r1
a1
b1
b2
b3
a2
a3
r2
[MINIOS_TEST] irq-uart: ok
MiniOS payload: ok processes=3 switches=4
```

1行目は、context 1のenable word 0でbit 10（UARTのsource）だけが立ち、thresholdが0、UARTの優先度が1、16550のIERで受信割り込みが有効なことを示します。
readerは`r1`を出してstdinを待ち、hostは`b3`を見てから1 byteを送ります。
markerの`irq-uart: ok`は、kernelがUARTの受信割り込みを1回以上claimしたときだけ出ます。

## よくある失敗

- completeを書き忘れる：PLICはそのsourceを処置中のまま扱い、次の割り込みを配送しません。最初の割り込みだけが届き、datagramやdisk I/Oの完了を待つ`BlockedOnIo`のprocessは、2回目から起こされる契機を失います。
- level-triggerの原因を止めずにcompleteする：UARTのIERを落とさない、またはvirtioの`InterruptACK`を書かないと、仕様どおりのPLICではcompleteの直後に同じ割り込みが入り続け、kernelが先へ進みません。QEMUのPLICではclaimの回数が増えるだけで止まらないため、QEMUのtestが通っても安心できません。
- context番号を`2 * hart + 1`と決め打ちする：QEMU `virt`の配線では正しくても、Device Treeが別の並びを記述するmachineでは別のcontextを開いてしまいます。boot hartがhart 1の回で、contextを1のまま使う誤りも同じ形です。
- PLICのthresholdを開かない：OpenSBIはS-mode contextのthresholdを7で渡すため、優先度1のsourceは全て閾値以下で配送されません。
- UDPのchecksumをdatagramだけで計算する：pseudo headerを含めないと値が合いません。slirpは0でないchecksumを検証するため、送ったdatagramを黙って捨て、`net-udp`はechoを待ったまま時間切れになります。
- subnetの外の宛先をARPで直接問う：slirpはgatewayとDNSのaddressにしかARPで答えないため、replyが来ないまま`resolve`が上限まで`poll`し、`sendto`は`EIO`で失敗します。frameはgatewayのMACへ送り、IP headerの宛先だけを最終的な宛先にします。
- MACを32-bit loadで読む：`status=off`のdeviceではconfig空間が6 byteしかなく、QEMUは範囲外の読み取りに全bit 1を返すため、MACの末尾2 byteが`ff`になります。slirpはARP requestに書かれたMACへreplyを返し、QEMUのvirtio-netは既定で宛先MACによる選り分けをしないため、MACの照合が無いと`net-arp`は誤ったMACのまま通ってしまいます。
- `virtio_net_hdr`を10 byteとして扱う：deviceは12 byteのheaderを書くため、ethernet frameが2 byteずれ、EtherTypeもaddressも読めなくなります。
- 受信bufferをavail ringへ戻し忘れる：postした8個を使い切った時点で、deviceはframeを書く場所を失い、受信が止まります。
- `drain_rx`のclosureの中で応答を送ろうとする：deviceを二重に借用することになり、Rustではcompileが通りません。stagingへ写してから処理します。
- datagramの到着をtrap handlerの中で待つ：`recvfrom`の中でpollし続けると、BKLを持ったままになり、このhartでは他のprocessが走れず、他のhartも次のsyscallやtrapでBKLを待って止まります。待つprocessは`BlockedOnIo`へ移し、割り込みで起こします。

## 演習

[`kernel/src/payload.rs`](../../kernel/src/payload.rs)で`irq-uart: ok`を出す行に`plic::uart_irq_claims()`の値を足し、`cargo xtask test irq-uart`でUARTの受信割り込みをclaimした回数を確かめてください。
次に、[`kernel/src/drivers/plic.rs`](../../kernel/src/drivers/plic.rs)の`handle_external_pending`で、UARTの分岐の`mask_rx_interrupt`をcomment outし、もう一度実行して回数を比べます。
hostはstdinの1 byteを13 byteのcontrol frameに包んで送るため、maskありでも回数は1回ではありません。
QEMU 8.2で試したときは、testはどちらも通り、回数がmaskありの11回からmaskなしの16〜18回へ増えただけでした。
QEMUのPLICは、deviceが信号線を上げ直したときにpendingを立て、completeの時点では信号線を確かめません。
QEMUの16550は送受信のたびに信号線を計算し直すため、byteがFIFOに残っている間はそのたびにpendingが立ち、claimが増えます。
仕様どおりのPLICなら、completeの直後に同じsourceが再びpendingになります。
maskを外したcodeが仕様どおりのPLICでどう動くかを考え、受信割り込みのmaskと再開を消費者側へ置いた理由を説明してください。
確認後は二つの変更を元に戻します。

[`kernel/src/net/stack.rs`](../../kernel/src/net/stack.rs)の`SOCKET_QUEUE_LEN`は、socketごとに溜められる未読datagramの数です。
host testの`a_full_socket_queue_drops_the_newest_datagram`は、4件のqueueへ5件を届けると、先の4件が到着順に残り、5件目が捨てられることを確かめます。
`UdpSocket::push`を、満杯なら最も古い1件を捨てて新しいdatagramを積む形へ書き換え、`cargo test -p minios-kernel net::stack --locked`でどのtestがどう失敗するかを確かめてください。
要求と応答を1件ずつ往復する`net_udp`のような使い方と、最新の値だけに意味がある計測値の配信とで、どちらの方針が向くかを考えます。
確認後は`push`を元に戻します。

[`kernel/src/net/ipv4.rs`](../../kernel/src/net/ipv4.rs)の`Ipv4Config::next_hop`で、subnetの外の宛先へ`Some(self.gateway)`を返す行を`Some(dst)`へ書き換え、`cargo test -p minios-kernel --lib --locked net::`を実行してください。
host testの`datagrams_outside_the_subnet_go_to_the_gateway_mac`は、fakeのlinkがslirpと同じくgatewayを問うARP requestにだけ答えるため、`sends through the gateway: Timeout`で失敗します。
`next_hop`のtestも三つ失敗し、`10.0.3.2`のnext hopが`10.0.2.2`ではなく`10.0.3.2`になったことなどを報告します。
netmaskを`255.255.0.0`にした設定では`10.0.3.2`のnext hopがどうなるかを考え、その設定のままslirpの上で`10.0.3.2`へ送ると何が起きるかを説明してください。
確認後は`next_hop`を元に戻します。

`cargo xtask test --smp 2 net-udp`を実行し、1 hartと同じ出力になることを確かめてください。
device割り込みはboot hartのcontextだけへ届くため、net-udpがsecondary hartで`BlockedOnIo`に入った回も、boot hartがclaimしてから起こします。
boot hartがU-modeで別のprocessを実行中なら`wake_idle_hart`のIPIで、idleで眠っていれば`wfi`からの復帰で、どちらのhartのloopが起こすかを順に追ってください。

## 次の章

このガイドの実装順はここで終わります。
今後の実装計画は[ロードマップ](../reference/roadmap.md)を、全章の索引は[学習ガイド](README.md)を参照してください。
前の章は[第24章「複数のhartでprocessを実行する」](24-smp.md)です。
