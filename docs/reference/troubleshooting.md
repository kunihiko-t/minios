# 問題の切り分け方

症状に最も近い項目を選び、診断コマンドをリポジトリのルートでそのまま実行してください。
複数の原因を同時に直さず、最初の失敗を一つ解消してから同じコマンドを再実行します。

## Rustが安定版1.98.0ではない

- **症状**：`Rust <version> is not supported; exact Rust 1.98.0 stable is required`、またはrustcのバージョン解析エラーで`cargo xtask setup`が停止する。
- **診断コマンド**：`rustc --version && rustup show active-toolchain`
- **考えられる原因**：別の安定版を明示している、`PATH`上のrustcがrustupの固定を迂回している、または`1.98.0-nightly`と`1.98.0-dev`のような接尾辞付きコンパイラーを使っている。
- **修正方法**：`rustup toolchain install 1.98.0`を実行し、リポジトリの`rust-toolchain.toml`が選ばれるシェルから`cargo xtask setup`を再実行する。
  数値部分だけを比較して接尾辞を無視したり、固定用ファイルを別のバージョンへ変更したりしない。

## RISC-Vターゲットがない

- **症状**：`can't find crate for core`、またはRISC-Vターゲットが導入されていないというエラーが表示される。
- **診断コマンド**：`rustup target list --installed --toolchain 1.98.0`
- **考えられる原因**：固定したツールチェーンに、ベアメタルRISC-V用のターゲット部品が入っていない。
- **修正方法**：`rustup target add riscv64gc-unknown-none-elf riscv32im-unknown-none-elf --toolchain 1.98.0`を実行し、`cargo xtask check`を再実行する。

## QEMUがない、または古い

- **症状**：`qemu-system-riscv64 is not installed`、`command not found`、または最低バージョンを満たさないというエラーが出る。
- **診断コマンド**：`qemu-system-riscv64 --version`
- **考えられる原因**：QEMUが未導入、`PATH`が一致していない、またはバージョンが8.2.0未満である。
- **修正方法**：macOSでは`brew install qemu`、UbuntuとDebianでは`sudo apt-get install qemu-system-misc`を使い、`cargo xtask setup`で検出結果を確認する。

## fsck.fatがない

- **症状**：`fsck.fat is not installed`と表示され、`cargo xtask setup`やdisk imageを使うQEMU検査が止まる。
- **診断コマンド**：`ls /usr/sbin/fsck.fat /sbin/fsck.fat`、macOSでは`brew list dosfstools`
- **考えられる原因**：dosfstoolsが未導入である。`xtask`は`PATH`、`/usr/sbin`、`/sbin`の順に探す。
- **修正方法**：macOSでは`brew install dosfstools`、UbuntuとDebianでは`sudo apt-get install dosfstools`を使い、`cargo xtask setup`で検出結果を確認する。

## QEMU検査の後でfsck.fatが問題を報告する

- **症状**：`fsck.fat reported problems in the disk image the QEMU test used`と表示され、guestの出力は期待どおりなのに検査が失敗する。報告に`reported problems it does not correct automatically`とあれば、`fsck.fat`の終了codeは0だが、LFNのchecksumの不一致のような、自動では直さない問題が見つかっている。
- **診断コマンド**：メッセージが示すimageに対する`fsck.fat -n -v <image>`
- **考えられる原因**：kernelのFAT32書き込みが、clusterの解放漏れ、FAT面の食い違い、壊れたdirectory entryなどを残した。書き込みの無い検査で出る場合は、`xtask/src/disk.rs`が作るimage自体が壊れている。
- **修正方法**：報告された項目と、検査が最後に呼んだ書き込み経路を照合する。`cargo test -p minios-kernel storage::fat32 --locked`で同じ操作をhost testとして再現してから直し、確認後に残ったimageを消す。

## リンカーのセクションが重なる

- **症状**：クロスビルドのリンカーが、領域の重複または再配置のエラーで停止する。
- **診断コマンド**：`cargo build -p minios-kernel --bin minios-kernel --target riscv64gc-unknown-none-elf`
- **考えられる原因**：開始位置`0x8020_0000`、4 KiBのアラインメント、小さなデータとBSSの回収、起動用スタック、`__kernel_end`のいずれかが崩れている。
- **修正方法**：[`linker.ld`](../../kernel/linker.ld)を[メモリーマップ](memory-map.md)と照合し、`cargo test -p xtask cargo::tests::linker_places_small_data_and_bss_probes_inside_boundaries`も実行する。

## UART出力がない

- **症状**：OpenSBIの出力は見えるが、`[ok] traps`と`MiniOS booting...`が一行も出ない。
- **診断コマンド**：`cargo xtask test boot`
- **考えられる原因**：カーネルの入口へ到達していない、スタックかBSSの初期化が壊れている、UARTのベースアドレス`0x1000_0000`かLine Status Registerのビットを誤っている。
- **修正方法**：記録内の`Domain0 Next Address`が`0x8020_0000`か確認し、`entry.S`の`sp`、BSSループ、UARTの送信可能ビット5、volatileな書き込みの順に調べる。

## NEORV32のUART出力がない

- **症状**：NEORV32へRV32カーネルを読み込んでも`MiniOS/RV32 booting...`が表示されない。
- **診断コマンド**：`cargo build -p minios-kernel --bin minios-kernel --target riscv32im-unknown-none-elf --release --locked`
- **考えられる原因**：ロードイメージをIMEMへ置いていない、`pc=0`から開始していない、合成時のIMEMまたはDMEM容量がリンカースクリプトと異なる、UARTの基準クロックか端末のボーレートが一致していない。
- **修正方法**：IMEM 32,768バイト、DMEM 16,192バイト、96 MHz、19,200 baudという現在の前提をFPGA構成と照合する。
  起動コードはIMEMに続く`.data`初期値をDMEMへコピーするため、書き込み形式がロードイメージ全体を保持していることも確認する。

## 起動直後にトラップする

- **症状**：プロンプトの前に`unexpected trap`と`scause/sepc/stval`が出る、または同じトラップを繰り返す。
- **診断コマンド**：`cargo xtask test trap`
- **考えられる原因**：`stvec`のアラインメント、トラップフレームのオフセット、保存と復元の非対称、準備前のSIE有効化のいずれかに問題がある。
- **修正方法**：`scause`の割り込みビットと原因コードを分け、`sepc`をシンボルの位置へ対応付ける。
  `trap.S`の256バイトフレームとx1およびx3からx31までの対称性、トラップ、タイマー、SIEという初期化順も確認する。

## タイマーテストが時間切れになる

- **症状**：`cargo xtask test timer`が5秒で時間切れになり、タイマーのマーカーがない。
- **診断コマンド**：`cargo xtask test timer`
- **考えられる原因**：SBI TIMEの拡張IDか関数ID、10 MHzから100,000サイクルへの換算、STIEとSIE、原因コード5の振り分け、再予約のいずれかが壊れている。
- **修正方法**：`time` CSRで読んだ値に100,000を加えた絶対デッドラインを渡すこと、STIEのビット5より後に全体のSIEビット1を立てること、ハンドラーがSBIエラーを隠さないことを確認する。

## シェル入力が上限を超える

- **症状**：kernelのUART対話シェルでは、129バイト以上の行で`error: input exceeds 128 bytes`が表示され、Backspaceを押しても実行されない。
  `cargo xtask sh`のuser shellでは、257バイト以上の行で`sh: line too long (max 256 bytes)`が表示され、その行は実行されない。
- **診断コマンド**：kernelのシェルは`cargo test -p minios-kernel --lib shell::line::tests`、user shellは`cargo test -p minios-guest --lib sh_syntax`と`cargo xtask test user-shell`
- **考えられる原因**：長い入力では設計どおりの動作である。
  短い入力でも起きる場合は、容量の計算かCRとLFの処理が退行している。
- **修正方法**：長い行を短くして再入力する。
  kernelのシェルの実装を直す場合も、上限を超えた後のBackspaceで無効状態を解除せず、次のプロンプトで呼ぶ`clear()`だけが戻す個別テストを保つ。
  user shellの上限を変える場合は、`guest/src/bin/sh/syntax.rs`の`LINE_MAX`と、`user-shell`検査の`USER_SHELL_LINE_MAX`を揃える。

## QEMUプロセスが残る

- **症状**：テスト終了後も`qemu-system-riscv64`が動いている、端末へ制御が戻らない、または次のテストへ干渉する。
- **診断コマンド**：`pgrep -fl qemu-system-riscv64`
- **考えられる原因**：手動セッションで`shutdown`していない、または時間切れの経路が終了後に`wait`で回収できていない。
- **修正方法**：対話セッションでは`shutdown`を使う。
  自動テストでは、エラーに表示されたコマンド、制限時間、回収時の診断を保存し、`cargo test -p xtask qemu::tests::timeout_reaps_process_and_preserves_both_streams`を実行する。
  自分が起動していないQEMUプロセスを一括終了しない。

## 2 hartの検査だけ失敗する

- **症状**：1 hartの段階は通るが、`QEMU tests on two harts`の段階、`cargo xtask test --smp 2 <test>`（`--smp 4`も同じ）、または`smp-*`のtestだけが失敗する。同じtestでも、通る回と失敗する回がある。
- **診断コマンド**：`cargo xtask test --smp 2 --repeat 10 boot`（`boot`は失敗したtest名に置き換える）
- **考えられる原因**：OpenSBIは抽選でどのhartからkernelを起動するかを決めるため、hart idやPLICのcontextを0番に固定した実装は、hart 0以外から起動した回だけ失敗する。
  payloadを走らせるtestでは複数のhartが同時にprocessを実行するため、big kernel lockや`on_cpu`の扱いの誤りも表に出る。
  `smp-four`や`--smp 4`だけで失敗するなら、secondary hartごとのslotとstackの割り当てを疑う。
  fileを書き換えるcommandだけが`EIO`で失敗するなら（guestの`print failed`によるpanicを含む）、virtio-blkのrequestが重なったときの扱いを疑う。
- **修正方法**：失敗時の出力にあるOpenSBIのbannerで`Boot HART ID`を確かめる。
  0以外のときだけ失敗するなら、hart idを`kernel_main`の`a0`から、PLICのS-mode contextをFDTの`interrupts-extended`から引いているかを調べる。
  `MiniOS smp: hart slot N took the kernel lock twice`と`released the kernel lock held by`はBKLの取り方と手放し方の誤りを、`MiniOS hart: tp=... does not point at a hart slot`は`tp`の設定漏れを、`MiniOS hart: hart N started without a reserved slot`はslotを割り当てる前に起こしたhartを示す。
  BKLを取る場所と手放す場所は、[第24章](../guide/24-smp.md)と照合する。
  別processの読み込みがdeviceに残っている間に更新系のopが来た場合の待ち方は、[第20章](../guide/20-virtio-blk.md)と照合する。
  user shellの操作で起きる失敗は、`cargo xtask sh --smp 2`で同じcommandを手で繰り返して再現する。

## networkの検査が失敗する

- **症状**：`net-udp`か`net-sock`が、QEMUを起動する前に`could not start the host UDP echo on 127.0.0.1:7777 (bind)`で失敗する。または、`net-arp`、`net-ping`、`net-udp`が時間切れになるか、QEMUが起動直後に終了する。
- **診断コマンド**：`lsof -nP -iUDP:7777`でportの使用者を調べる。時間切れなら`cargo xtask test net-arp`、`net-ping`、`net-udp`の順に実行し、どこから失敗するかを確かめる。
- **考えられる原因**：hostの`127.0.0.1:7777`を別のprocessが使っている。中断したtestのprocessが残っている場合もある。
  QEMUが`-netdev user`を受け付けずに終了する場合は、QEMUがuser network（libslirp）を含めずにbuildされている。
  時間切れなら、virtio-net driver、PLICのsourceのenable、ARPとIPv4の組み立て、socketのsystem callのいずれかが退行している。
- **修正方法**：portを使っているのが中断したtestの残りなら、そのprocessを止めてから再実行する。別のprogramが使っている場合は、そのprogramを終えてから再実行する。
  QEMUが`-netdev user`を受け付けない場合は、user networkを含むQEMUを入れ直す。Ubuntuの`qemu-system-misc`とHomebrewの`qemu`は、user networkを含む。
  `net-arp`から失敗するならdeviceの初期化と受信割り込みを、`net-ping`から失敗するならIPv4とICMPを、`net-udp`だけ失敗するならsocketのsystem callと`BlockedOnIo`からの起床を、[第25章](../guide/25-interrupts-and-network.md)と照合する。

## CIだけ失敗する

- **症状**：ローカルの`cargo xtask check`は通るが、Ubuntu上のGitHub Actionsだけ失敗する。
- **診断コマンド**：`cargo xtask setup && cargo xtask check`
- **考えられる原因**：大文字と小文字を区別するパス、書式の差分、Ubuntu版QEMU 8.2の接尾辞、コミットしていないファイルへの依存、ローカルとCIのツールチェーン差のいずれかである。
- **修正方法**：CIログで最初に失敗した段階を、同じコマンドで再現する。
  `git status --short`で追跡ファイルを確認し、`setup`の出力でRust 1.98.0とQEMUの下限を照合する。
  CIだけで検査を飛ばさず、共通の`xtask`境界にある移植性の問題を直す。

[README](../../README.md) | [全体構成](architecture.md) | [学習ガイド](../guide/README.md)
