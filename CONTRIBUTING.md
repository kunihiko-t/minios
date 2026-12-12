# コントリビューションガイド

MiniOSへの改善提案、修正、学習資料の追加を歓迎します。

## 開発を始める前に

必要なRustターゲット、QEMU、dosfstoolsの`fsck.fat`を確認するため、リポジトリのルートで次を実行してください。

```sh
cargo xtask setup
```

変更を送る前には、同じ環境で統一検査を実行してください。

```sh
cargo xtask check
```

## parserのfuzz検査

FAT32 volume parserとFAT32の書き込み経路、ELF headerとload plan、boot payloadのmanifest経路、network stackの受信frame処理、firmwareが渡すDevice Tree（DTB）のparserに対して、`cargo xtask fuzz`で決定性の変異入力を流せます。
QEMUもゲスト用toolchainも要りません。

```sh
cargo xtask fuzz --target fat32
cargo xtask fuzz --target elf --seed 9 --iters 100000
cargo xtask fuzz --target net --iters 200000
cargo xtask fuzz --target fdt --iters 300000
cargo xtask fuzz --target fat32-write --iters 20000
```

対象は`fat32`、`elf`、`boot-payload`、`net`、`fdt`、`fat32-write`の六つで、入力は`xtask/corpus/<target>/`のseedを乱数seedで変異させて作ります。
`fat32`の入力はvolume imageそのもので、mountできたvolumeはrootのfileを読んだ後、directoryを4段までたどって照合します。
一覧に出た名前はpathとして`stat`で引けること、`entry_at`が同じ位置で同じentryを返すこと、fileは`read_file`と、`open_file`の後の`read_range`が同じ中身を返し、その長さがentryのsizeと等しいことを求め、違えばpanicとしてfindingにします。
組み込みseedは空のvolumeと、LFN、小文字の印を持つ8.3名、入れ子のdirectory、2 clusterにまたがるfileを置いた小さな木のvolumeです。
`net`の入力は「little-endianの2 byte長とethernet frame」の繰り返しで、UDP socketを二つ開いたstackへ順に受信させ、積まれたdatagramを取り出すまでを一連で試します。
`fdt`の入力はDTBそのもので、corpusにはQEMU `virt`（`-smp 2 -m 128M`）が渡すDTBを置いています。
`MachineSpec::from_dtb`が受理した記述からは、kernelが使う値をすべて計算します。
virtio-mmioのslot数やPLICのsource番号とcontext番号がPLIC仕様などの上限を超える記述と、RAMの範囲から引いたpayload窓とFDT予約の不整合は、panicとしてfindingにします。
`fat32-write`の入力は「little-endianの4 byte LBAと512 byteのsector」の繰り返しで、recordに無いsectorは0として読みます。
FAT32 volumeは最小でも約32 MiBあるため、使っているsectorだけを入力に載せる形にしています。
復元したvolumeへ、fileとdirectoryの作成、書き込み、rename、削除を順に流します。
作る名前には、LFN名の上限である255 byteのものも二つ含めます。1 cluster 1 sectorの組み込みseedでは、二つ目を置くためにdirectoryへ新しいclusterを二つつなぎます。
組み込みseedはQEMU検査が使うdisk imageで、corpusにはMBRのpartitionの中に作った、1 clusterが4 sectorのmkfs.fatのimageを置いています。
書き込んだsectorはmemory上に残すため、小さな操作が大量のsectorを書く増幅は、allocation上限の超過としてfindingになります。
操作列の後で、kernelが書いたsectorがmountしたboot sectorのBPBから求めた領域に収まるかも確かめます。
書いてよいのはFSInfo（BPBが予約領域内を指し、元の中身がFSInfoか0だけのsector）、全面のFAT、data clusterだけで、それ以外への書き込みと、書いたFAT sectorの位置で面の中身が食い違う状態はpanicとしてfindingになります。
さらに、操作の前にdosfstoolsの`fsck.fat -n`が受け入れたvolumeは、操作の後にもう一度`fsck.fat`で調べ、問題が報告されればpanicとしてfindingになります。
終了codeが0でも、自動では直さない問題（LFNのchecksumの不一致など）の報告は問題として扱います。
harnessが作ったentryは最後にすべて消えるため、entryを作ってrenameし終えた途中のvolumeも`fsck.fat`で調べます。
同じ時点で、harnessの操作がすべて成功したことと、書いた中身をkernelがそのとおりに読み直せることも求め、元からあるfileも上書きと追記の後に読み直して比べます。
harnessが使う名前のentryが元からあるvolumeでは、harnessの操作の成功とharnessのfileの読み直しは求めません。
ただし、終端印（先頭byteが0のrecord）より後ろに生きたrecordを持つdirectoryがあるvolumeは比べません。
FATの仕様とkernelは終端印より後ろを空きとして読みますが、`fsck.fat`はそこにあるentryも生きたentryとして読むためです。
そのため`fat32-write`の実行には`fsck.fat`が要ります（`cargo xtask setup`で確認できます）。
同じseedは同じ入力列を生成します。
panic、入力あたりtimeout（`--input-timeout`、既定5秒）、allocation上限（`--alloc-cap`、既定16 MiB）の超過だけをfindingとして報告し、parserが返す通常のerrorはfindingに含めません。

findingの入力は`target/fuzz/`に保存され、次のcommandで再現できます。
panicした入力を`catch_unwind`で捕まえて保存するため、workspaceの`Cargo.toml`は`panic = "abort"`をprofileで指定しません。
kernelとguestのRISC-V targetは、指定しなくても既定でabortになります。

```sh
cargo xtask fuzz --target elf --input target/fuzz/<file>.bin
```

`cargo xtask check`には含めません。
parserへ変更を加えたときや、不審な入力を見つけたときに実行してください。

## コードと文書

コメントは、日本語の学習ガイドと同じく、読者がOSの仕組みを理解する助けになる内容を日本語で記述します。
実装そのものから明らかな操作の繰り返しではなく、設計上の理由、ハードウェア上の制約、失敗時の意味を説明してください。

## ライセンス

貢献を送ることで、その貢献をMIT LicenseまたはApache License 2.0の条件で提供することに同意したものとします。
SPDX表記は`MIT OR Apache-2.0`です。

## 脆弱性の報告

未公開の脆弱性は公開Issueに書かないでください。
[Security Policy](SECURITY.md)のGitHub private vulnerability reportingを使って非公開で報告してください。
