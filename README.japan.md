# x3mem

[English version](README.md)

Linux の VPS サーバー向けの、スマホ風「仮想メモリ拡張」です。Rust 製です（非同期処理、CPU ごとに tokio のワーカーが 1 つ）。
稼働状況ページ: https://easy-web.tokyo/x3mem

## できること、できないこと

x3mem は、圧縮スワップ（Linux の **zram**）をメモリ上に少しずつ追加します。上限は物理メモリの 2 倍で、公称値は RAM + 仮想 RAM = 最大 **RAM の 3 倍** です。実測した圧縮率が許す分だけ増やします。

物理メモリが増えるわけでは **ありません**。実際にどれだけ入るかは、データの圧縮率で決まります。

| 圧縮率 | 実効メモリ（初期設定） |
|---|---|
| 2 : 1 | RAM の約 1.4 倍 |
| 3 : 1 | RAM の約 1.7 倍 |
| 4 : 1 | RAM の約 2.1 倍 |
| 5 : 1 以上 | RAM の約 2.6 倍以上 |

上の数値には、既存のディスクスワップは含みません。圧縮済みや暗号化済みのデータには効果がありません。

## 必要な環境

- 完全仮想化または物理サーバー（KVM、Xen HVM、VMware など）。コンテナ（OpenVZ、LXC、Docker）では実行を拒否します。
- `zram` モジュールのある Linux と、`modprobe`、`mkswap`、`swapon`、`swapoff`
- systemd（`systemd-detect-virt` とユニットファイルに必要）

## インストール

```bash
cargo build --release
install -m 755 target/release/x3mem /usr/local/bin/x3mem
install -m 644 deploy/x3mem.service deploy/x3mem-daemon.service deploy/x3mem-web.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now x3mem.service x3mem-daemon.service x3mem-web.service
```

## コマンド

```bash
x3mem status                 # memory and swap
x3mem plan                   # dry run, changes nothing
x3mem apply                  # enable (root)
x3mem daemon                 # grow and shrink it as needed (root)
x3mem revert                 # disable and restore settings (root)
x3mem serve --port 8150      # status page on 127.0.0.1
x3mem hw                     # detected CPU and GPU
```

`plan` と `apply` のオプション: `--multiplier 1.5..4`（初期値 3）、`--limit-percent 10..75`（初期値 40）。

## 仕組み

- `apply` は zram のチャンク（RAM の 4 分の 1）を 1 つ、スワップ優先度 100 で追加します。既存の zram デバイスとディスクスワップには触りません。ページは `lz4` で圧縮し、第 2 アルゴリズムに `zstd` を設定します。カーネルが再圧縮（`CONFIG_ZRAM_MULTI_COMP`）に非対応か `lz4` がない場合は、使えれば `zstd` のみを使います
- デーモンは 5 秒ごとに、既存のチャンクが 70% 埋まり、圧縮率が許せばチャンクを追加します。空になった追加分は削除します
- デーモンは 1 時間ごとに、前回の処理以降アクセスされていないページを `zstd` で再圧縮します。デーモンが動いていなければ、ページは `lz4` のままです
- `--limit-percent` は圧縮データに使う RAM の目安です。強制的な上限ではありません。デバイスに `mem_limit` を設定すると、上限に達したときにスワップの書き込みが失敗するためです（v1 の不具合）。超えた場合は拡張を止め、swappiness を下げます
- `vm.swappiness` と `vm.page-cluster` を変更します。元の値は `revert` で戻します

退避中のデータが空きメモリに収まらない場合、`revert` は実行を拒否します（`--force` で強制できます）。システムのシャットダウン中は、再起動が止まらないように x3mem 自身の swapoff を省略します。ただし systemd がスワップを解除することはあります。デバイスが一時的に使用中の場合、`revert` は再試行します。2 つの設定はデバイスを削除する前に元に戻すため、削除が失敗または中断しても戻った状態になります。デバイスが残った場合は、もう一度 `revert` を実行してください。

圧縮はカーネル内で CPU が行います。GPU は使いません。カーネルの zram は CUDA で高速化できず、Linux には DirectX がありません。

## 安全対策

- ディスクスワップがない場合と、空きメモリが RAM の 10% 未満の場合、`apply` は実行を拒否します（`x3mem apply --force` で強制できます）
- 空きメモリが RAM の 10% 未満の間は、再圧縮を省略します
- 緊急停止: `/etc/x3mem.disable` を作るか、カーネルコマンドラインに `x3mem.disable` を追加すると、systemd ユニットは起動しません

## 稼働状況ページ

サーバー側で生成する HTML です。REST API も JavaScript も使わず、このページからは何も変更できません。`127.0.0.1` だけで待ち受けるので、パスの接頭辞を取り除くリバースプロキシ経由で公開してください。

## ライセンス

Apache-2.0
