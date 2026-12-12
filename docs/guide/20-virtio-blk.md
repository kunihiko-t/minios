# 20. virtio-blkでディスクを読み書きする

## 学習目標

FDTが報告するvirtio-mmio slotから、block deviceを探し出す流れを説明できるようになります。
reset、ACK、DRIVER、FEATURES_OK、DRIVER_OKの順に進むmodern interfaceの初期化手順と、`VIRTIO_F_VERSION_1`だけを要求するfeature negotiationを追います。
header、data、statusの3-desc chainでsectorを要求し、used ringの完了を短期pollと割り込み起床で回収する仕組みを確認します。
QEMU検査用のFAT32 disk imageをxtaskが組み立て、QEMUへ接続する手順を確認します。

## 背景

第19章までのprocessは、boot payloadとしてRAMへ置かれたbyte列だけを入力にしていました。
fileを永続的に置く場所を持つには、kernelがblock deviceからsectorを読み書きできなければなりません。

QEMU `virt`は、`virtio,mmio`互換のtransport slotを複数持ちます。
各slotは固定のregister fileであり、deviceを接続したslotだけが有効な`DeviceID`を返します。
**virtqueue**は、driverがrequestを置くdescriptor tableとavail ring、deviceが完了を返すused ringの三つから成る共有メモリ上のqueueです。

MiniOSのvirtio-blk driverは、requestの投入後にused ringを短期間pollします。
完了が来なければprocessを`BlockedOnIo`へ退避し、PLIC経由のused-buffer割り込みで起こして同じrequestの完了を回収します。
schedulerに退避先のprocessがないkernel shellやprobeの文脈では、従来どおりboundedのpollで完了まで待ちます。

## 実装

### deviceの発見とregisterアクセス

[`kernel/src/fdt.rs`](../../kernel/src/fdt.rs)のparserは、`compatible`に`virtio,mmio`を含むnodeの`reg`先頭addressを発見順に`MachineSpec::virtio_mmio`へ記録します。
記録数の上限は`VIRTIO_MMIO_MAX`の8で、有効数は`virtio_mmio_count`が持ちます。

[`KernelMapPlan::with_device_pages`](../../kernel/src/vm/kernel.rs)は、記録された各baseから1 pageをS-mode R+Wでidentity mapします。
baseが0、page非整列、既存mappingとの重複のいずれかなら`InvalidDeviceRange`で拒否します。
deviceが接続されていないslotもmapしますが、後のprobeで弾かれるだけなので問題になりません。

[`MmioRegs`](../../kernel/src/drivers/virtio_mmio.rs)は、このbaseからのoffsetをvolatileな32-bit load/storeへ変換する薄い型です。
driver本体は[`Mmio`](../../kernel/src/virtio.rs) traitだけに依存するため、host testは`FakeDevice`という偽のregister fileで同じ初期化手順を検査できます。
register offset・ring構造・初期化の共通部は[`virtio.rs`](../../kernel/src/virtio.rs)へ集約してあり、`virtio_blk`と`virtio_net`の両driverが共有します。

### DMA領域の所有

[`VirtioRegion`](../../kernel/src/storage/virtio_blk.rs)は、descriptor table、avail ring、used ring、request header、status byte、512 byteのdata bufferを1 pageへ詰めた`#[repr(C, align(4096))]`の構造体です。
queueの長さは`QUEUE_LEN`の8に固定しています。
Rustの参照は必ず型の整列を満たすため、`&VirtioRegion`である限り領域は4 KiB整列で、driverは整列を実行時に検査しません。
大きさと整列がどちらも4096であることは、`virtio_blk.rs`のconst assertがbuildの時点で確かめます。

kernel側では[`FrameRegion<VirtioRegion>`](../../kernel/src/main.rs)がframe poolの1 pageを所有します。
`FrameRegion<T>`は、network deviceの領域も持つ汎用のwrapperです。
`new`はpage全域を0で埋めてから`T`として貸し出し、`Drop`でframeをpoolへ返します。
`T`が1 pageに収まり、整列が4 KiB以下であることは、`new`のconst assertが`T`ごとにbuildの時点で確かめます。
managed RAMはidentity map済みのため、frameの物理addressがそのままdeviceへ渡すDMA addressになります。
`used.idx`の初期値が不定だと完了判定を誤るため、0埋めは省略できません。

### 初期化手順

[`VirtioBlk::init`](../../kernel/src/storage/virtio_blk.rs)は、最初に`MagicValue`（`0x7472_6976`）、`Version`、`DeviceID`を検査します。
`Version`は2と3（modern interface）を受理し、legacy interfaceの1は`UnsupportedVersion(1)`で拒否します。
3のdeviceは、`Status`への0のwriteが返った後もresetを続けてよく、`Status`が0に戻った時点でresetを終えます。
次の段落のとおり、MiniOSはどちらの版でもresetの後に`Status`の0を待つため、3も2と同じ手順で扱えます。
`DeviceID`が2（block）でなければ`NotBlockDevice`を返します。

検査を通ると、`Status`へ0を書いてresetし、読み戻しが0になるまで`POLL_LIMIT`回を上限に待ちます。
続いてACK、DRIVERを順に立てます。

feature negotiationでは、device featuresのhigh wordを読み、bit 0（全体のbit 32）の`VIRTIO_F_VERSION_1`が無ければ`FeatureRejected`を返します。
driver featuresにはlow wordへ0、high wordへ`VERSION_1`だけを書き、FEATURES_OKを立てます。
deviceが受理しなかった場合は`Status`の読み戻しからFEATURES_OKが消えるため、これも`FeatureRejected`として扱います。

queue 0の登録では、`QueueNumMax`と8の小さい方を超えない最大の2の冪をqueue長に選びます。
split virtqueueの長さは2の冪と決まっているためで、`QueueNumMax`が6なら4になります。
選んだ長さが3未満（`QueueNumMax`が0から3）なら`QueueTooSmall`を返します。
一回のrequestに3 descriptorを使うためです。
desc、avail（driver area）、used（device area）の各addressは`offset_of!`で求め、lowとhighの32 bitに分けて書きます。
`fence(SeqCst)`で領域の内容を可視化してから`QueueReady`へ1を書きます。
続いてconfig空間の先頭8 byteから容量（sector数）を読み、DRIVER_OKを立てます。
容量は64-bitのfieldで、virtio仕様（4.2.2.2）に従って32-bit幅の読み取り2回に分けます。
2回の間にdeviceが容量を変えると（QEMUの`block_resize`など）、どちらの大きさでもない値になります。
そこで[`virtio::read_config`](../../kernel/src/virtio.rs)が読み取りの前後で`ConfigGeneration`（offset `0x0fc`）を読み、値が食い違えば読み直します。
`CONFIG_READ_ATTEMPTS`（64回）続けて食い違うdeviceは故障とみなし、`Timeout`を返します。

### sector requestとpolling

`submit_sector_request`は、一回のrequestを3-desc chainとしてqueueへ流します。
desc 0はdevice-readableな16 byteのrequest header、desc 1は512 byteのdata buffer、desc 2はdevice-writableな1 byteのstatusです。
読み取り（`BLK_REQUEST_IN`）ではdesc 1に`DESC_WRITE`を立て、書き込み（`BLK_REQUEST_OUT`）では外してdevice-readableにします。

statusには事前に`0xff`を書き、avail ringのslotへchain先頭のdescriptor番号0を置きます。
`fence(Release)`の後で`avail.idx`を進め、`fence(SeqCst)`の後で`QueueNotify`へ0を書きます。
この順序により、deviceはdescriptorとbufferの更新を見てからrequestを受け取ります。

完了待ちは`used.idx`が前回値から変わるまでのbusy loopです。
process実行窓では`QUICK_POLL_LIMIT`（4,096回）で打ち切って`WouldBlock`を返し、callerを`BlockedOnIo`へ退避させます。
このときrequestは`in_flight`としてdeviceに残り、used-buffer割り込みで起きた再試行が完了を回収します。
それ以外の文脈では`POLL_LIMIT`（5,000,000回）を超えると`Timeout`を返します。
完了後は`fence(Acquire)`でdeviceの書き込みを確定させ、used要素とstatus byteを読みます。
`InterruptStatus`のackはPLICのclaim側（第25章）が行い、pollingの経路では触りません。
used要素の`id`が0以外なら`BadUsedId`、status byteが0以外なら`DeviceStatus`を返します。

descriptor 0..2とdata bufferは全requestで共有するため、次のrequestは前のrequestの完了を回収してから流します。
前のrequestがまだdeviceに残っている場合、process実行窓では待たずに`WouldBlock`を返します。
FSを変更するopやkernel shellのように退避先の無い文脈では、別processの読み込みが残っていても、自分のrequestと同じく`POLL_LIMIT`回まで完了を待ちます。
ここで待たずに`Timeout`を返すと、複数のhartで別processの読み込みと重なっただけで、fileへの書き込みが`EIO`で失敗するためです。
回収した完了が同じsectorの読み込みなら、そのまま自分の結果として使います。
それ以外の完了は破棄して自分のrequestを流し、寝ていたprocessは再試行で同じrequestを流し直します。
書き込みは同じdataを流し直しても害が無いため、残っていた完了を使わずに必ず流し直します。
`Timeout`で諦めた前の書き込みの完了を、今回のdataが届いた証拠と取り違えないためです。

[`SectorReader`](../../kernel/src/storage/mod.rs)の`read_sector`と`SectorWriter`の`write_sector`は、どちらも先に`lba`が容量未満かを確かめ、範囲外なら`BadLba`を返します。
`read_sector`は完了後にdata bufferを呼び出し側へコピーし、`write_sector`は送信前にbufferへコピーします。
`SectorWriter`の実装はRV32 build（NEORV32経路）には含まれません。

### probeとdisk image

QEMU検査の[`run_virtio_test`](../../kernel/src/qemu_test.rs)は、`virtio_mmio`の各slotで`MmioRegs`と新しい`FrameRegion<VirtioRegion>`を作り、`VirtioBlk::init`を試します。
`BadMagic`、`NotBlockDevice`、`UnsupportedVersion`は次のslotへ進み、失敗した領域はdropでpoolへ返ります。
それ以外のerrorは即座に検査失敗です。
blockが見つかると[`Fat32::mount`](../../kernel/src/storage/fat32/read.rs)へ渡し、root directoryに`HELLO.TXT`があること、内容が`hello from virtio\n`であることを照合します。

host側の[`xtask/src/disk.rs`](../../xtask/src/disk.rs)は、`DiskImage::create`で決定的なFAT32 imageを組み立てます。
partitionを持たないsuperfloppyで、`VOLUME_SECTORS`は70,000、1 cluster 1 sector、reserved sector 32、FAT 2面です。
`fat_sectors`は、全data clusterのFAT entryを収めつつ1 sectorも余らない最小のFAT sector数へ収束させます。
data cluster数がFAT32の下限65,525以上になることは`VOLUME_SECTORS`の選び方で保証し、host testで確かめます。
rootには`HELLO.TXT`、`DOCS` directory、LFN付きの`Long File Name.txt`を置き、`DOCS`にはshellやspawn検査用のfileを置きます。
fileへは非0 byteを含むsectorだけをseekして書き、末尾を`set_len`で宣言するsparse fileにします。
boot sectorは拡張BPB（volume labelは規定の`NO NAME`）を持ち、BPBが宣言したsector 6へbackupを置きます。rootの子directoryの`..`はFAT32の規約どおりcluster 0を指すため、imageはhostの`fsck.fat`でも検査できます。

[`qemu_command_with_disk`](../../xtask/src/qemu.rs)は、imageを`-drive file=...,format=raw,if=none,id=blk0`として登録し、`virtio-blk-device,drive=blk0,bus=virtio-mmio-bus.0`で最初のslotへ接続します。
`-global virtio-mmio.force-legacy=false`を付けるため、QEMUはlegacyの`Version`1ではなくmodernの2を報告します。

## 実行と確認

QEMUでのend-to-end検査は次のコマンドです。

```console
$ cargo xtask test virtio
...
[ok] traps
[ok] timer
[ok] memory
[MINIOS_TEST] virtio: block at 0x10001000 capacity=70000 sectors
[MINIOS_TEST] virtio: ok
phase 1/1 passed (elapsed: 0.398s)
summary: PASSED all 1 phases (elapsed: 0.398s)
```

harnessは`[MINIOS_TEST] virtio: ok`のmarkerと正常終了を検証します。
`block at`行は、最初のslot `0x10001000`でblock deviceが見つかり、config空間の容量が`VOLUME_SECTORS`と一致したことを示します。

初期化の拒否境界とpollingの上限は、`FakeDevice`を使うhost testで確認します。

```sh
cargo test -p minios-kernel --locked virtio_blk
```

disk imageがkernelのFAT32 parserで読めることは、`cargo test -p xtask --locked disk`で確認します。

## よくある失敗

- `FrameRegion`の領域を0埋めせずに使う：`used.idx`の初期値が前回値と食い違い、requestを出す前に完了と誤認します。
- `force-legacy=false`を外す：QEMUが`Version`1を返し、`run_virtio_test`はslotを読み飛ばして`no block device found`で失敗します。
- FEATURES_OKの読み戻しを省く：deviceがfeatureを拒否したまま初期化が進み、後続のqueue操作の意味が定まりません。
- `QueueNumMax`をそのままqueue長にする：deviceが2の冪でない最大値を示すと、split virtqueueでは使えない長さを登録します。
- 64-bitの容量を`ConfigGeneration`無しで読む：2回の32-bit読み取りの間にresizeが入ると、low wordとhigh wordが別の大きさから来て、diskが一度も持たなかった容量を使います。
- `avail.idx`の更新や`QueueNotify`の前にfenceを置かない：deviceが更新前のdescriptorやstatusを読み、古いsectorや不正な要求を処理する可能性があります。
- 書き込みでもdesc 1に`DESC_WRITE`を立てる：data bufferがdevice-writableになり、deviceはbufferを書き込み元として読めません。
- `init`が失敗した領域を手で解放する：`FrameRegion`の`Drop`がframeをpoolへ返すため、二重解放になります。

## 演習

[`kernel/src/storage/virtio_blk.rs`](../../kernel/src/storage/virtio_blk.rs)の`init`で、`max < 3`の検査を`max < 2`へ緩めてください。
`cargo test -p minios-kernel --locked virtio_blk`で`init_rejects_a_queue_too_small_for_a_request`が失敗することを確認し、元へ戻します。

host testの`FakeDevice::complete_request`は`BLK_REQUEST_IN`だけを想定しています。
`request_type`に応じてdata bufferの向きとdesc 1のflagを切り替え、`write_sector`の後に`read_sector`で同じbyte列が返るtestを追加してください。

[`xtask/src/disk.rs`](../../xtask/src/disk.rs)の`HELLO_TXT`を変更し、`cargo xtask test virtio`が`HELLO.TXT content mismatch`で失敗することを確かめてください。
kernel側の`EXPECTED`と二か所で同じ内容を持つ理由を考えます。

## 次の章

[第21章「FAT32の読み書き」](21-fat32.md)では、この章の`SectorReader`と`SectorWriter`の上でFAT32 volumeをmountし、directoryとfileを扱う仕組みを追います。
