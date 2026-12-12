# 16. boot payloadを実行する

## 学習目標

MiniBundleを置く物理予約windowと、allocatorがそのwindowを所有しない理由を説明できるようになります。
header長を先に検証してからmanifestとELFをparseするtwo-stage parseを追います。
payloadの使用pageだけをS-mode read-onlyでmapし、QEMU loaderからproduction ELFを渡す流れを確認します。

## 背景

QEMU `virt`の128 MiB RAMでは、`0x8780_0000..0x87e0_0000`をboot payload専用windowとして予約します。
直上の`0x87e0_0000..0x8800_0000`はQEMUがDTBを置くFDT予約領域であり、二つともallocatorのmanaged rangeから外すため、user imageのpageやpage tableがpayload byteやDTBを上書きしません。

payloadはカーネルが所有するコピーではなく、予約windowを借用するbyte sliceです。
したがって実行中の所有frameは回収できますが、loaderが配置したpayload自体をallocatorへ返すことはありません。

## 実装

[`BootPayload::from_reserved_window`](../../kernel/src/boot_payload.rs)は最初に固定長headerだけを読みます。
headerの`total_len`が予約windowを超えないことを確認してから、その長さのbyte sliceを作ります。

二段目では、そのslice内でmanifest range、padding、ELF rangeを確かめます。
`Manifest::parse`が成功し、v2の各imageの`elf=` rangeがELF領域に収まった場合だけ、loaderへ渡すELF sliceを返します。
host testは同じ二段の検証を、予約windowの代わりにbyte sliceを受け取る[`BootPayload::parse`](../../kernel/src/boot_payload.rs)で行います。

[`KernelMapPlan::with_payload_pages`](../../kernel/src/vm/kernel.rs)はpayload先頭から使用lengthを4 KiBへ切り上げます。
そのpageだけを`U=0`かつread-onlyでidentity mapし、予約window全体やwritable mappingを作りません。

[`kernel_main`](../../kernel/src/main.rs)はbare modeでpayload headerを確認し、kernel address spaceの完成後にmanifestの各imageを`Process`としてspawnします。
[`run_boot_payload`](../../kernel/src/main.rs)はReady frameを送り、各processのcontextを専用kernel trap stackへ保持しながら、timerプリエンプションのround-robinで全processが終了するまでU-mode実行を繰り返します。
単一image (manifest v1) では終了を`Exit` frameで通知し、複数image (v2) では`ProcExit` frameでprocess indexと終了codeを個別に通知します。

`Process`はuser address space、guard page付きのkernel trap stack、中断時の`UserContext`を所有し、allocatorやframe memoryへの参照はdispatchのたびに呼び出し側が渡します。
processごとのaddress space所有権は、各`AddressSpace`が内部に持つヒープ上の可変長`AddressSpaceStorage`が担います。
U-mode実行中のsupervisor timer割り込みは`TrapAction::Timer`へ分類され、handlerが次のtickを再アームしてkernelへ戻ると、`ProcessTable`が前回pidの次から時計回りに次のprocessを選びます。
`read`は入力未到着のとき`Blocked`としてkernelへ戻り、processはstdin待ちで再選対象から外れます。
入力が届くとecallがやり直されて完了するため、block中も他processが進みます。
Stdin frameの受信は`StdinStaging`内の再開可能なdecoderがbyte単位で蓄積するため、frame途中でbyteが尽きてもprocessは再びstdin待ちへ戻り、他processが進み続けます。

[`qemu_command_with_payload`](../../xtask/src/qemu.rs)は一時MiniBundleをQEMUの`-device loader`へ渡します。
loader argumentは`addr=0x87800000,force-raw=on`を指定し、kernelが検証する予約windowの先頭へraw byteを置きます。

## 実行と確認

次のコマンドは決定的なMiniBundleを一時fileへ作り、QEMU loaderでnormal kernelを起動します。

```console
$ cargo xtask test payload
...
MiniOS payload: ok code=42
```

host harnessはReady、stdout、stderr、Exit、cleanup diagnosticの順序を検証します。
複数imageの`sched`経路は、出力のたびに`yield`するprocessの出力`a1`と`a3`の間に短命processの`b1`が挟まること、二つの`ProcExit` frame、回収diagnosticの`switches`報告を要求します。
timeout時はQEMU childをkillしてwaitし、出力readerをjoinしてからerrorを返します。

## よくある失敗

- headerを読まずに予約window全体をparseする：攻撃的な`total_len`に対するrange境界がなくなるため、固定長headerを先に検証します。
- payload windowをallocatorへ渡す：user pageやpage tableとpayload byteが同じ物理pageを所有するため、managed rangeの上端をwindow先頭に置きます。
- payload全体をwritableでmapする：ELF inputを実行中に変更できるため、使用pageだけをS-mode read-onlyでmapします。
- QEMU loaderのaddressを変える：kernelが検証するwindowと一致しないため、`0x87800000`を使います。
- payloadを`LoadedImage`と同じ所有物として破棄する：payloadは借用rangeであり、回収するのは実行用に確保したframeです。

## 演習

[`kernel/src/boot_payload.rs`](../../kernel/src/boot_payload.rs)のcanonical bundleを基準に、headerの`total_len`を予約windowより1 byte大きくしてください。
`BootPayload::parse`が`HeaderTooLarge`を返すことを確認します。
試験後は`cargo test -p minios-kernel boot_payload::tests --locked`と`cargo xtask test payload`を実行してください。

## 次の章

[第17章「Rustでユーザープログラムを書く」](17-rust-guest.md)では、Rust製guestのbuild、MiniBundle生成、QEMUでの実行を追います。
