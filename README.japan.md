# x3mem

[English version](README.md)

Linux の VPS サーバー向けの、スマホ風「仮想メモリ拡張」です。Rust 製で外部依存はありません。
稼働状況ページ: https://easy-web.tokyo/x3mem

## できること、できないこと

x3mem は、物理メモリの 2 倍の大きさを持つ圧縮スワップ（Linux の **zram**）をメモリ上に作ります。これにより、RAM + 仮想 RAM = **RAM の 3 倍** という公称値になります。

物理メモリが増えるわけでは **ありません**。実際にどれだけ入るかは、データの圧縮率で決まります。

| 圧縮率 | 実効メモリ（初期設定） |
|---|---|
| 2 : 1 | RAM の約 1.5 倍 |
| 3 : 1 | RAM の約 2 倍 |
| 4 : 1 | RAM の約 2.5 倍 |

上の数値には、既存のディスクスワップは含みません。圧縮済みや暗号化済みのデータには効果がありません。

## 必要な環境

- 完全仮想化または物理サーバー（KVM、Xen HVM、VMware など）。コンテナ（OpenVZ、LXC、Docker）では実行を拒否します。
- `zram` モジュールのある Linux と、`modprobe`、`mkswap`、`swapon`、`swapoff`
- systemd（`systemd-detect-virt` とユニットファイルに必要）

## インストール

```bash
cargo build --release
install -m 755 target/release/x3mem /usr/local/bin/x3mem
install -m 644 deploy/x3mem.service deploy/x3mem-web.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now x3mem.service x3mem-web.service
```

## コマンド

```bash
x3mem status                 # memory and swap
x3mem plan                   # dry run, changes nothing
x3mem apply                  # enable (root)
x3mem revert                 # disable and restore settings (root)
x3mem serve --port 8150      # status page on 127.0.0.1
```

`plan` と `apply` のオプション: `--multiplier 1.5..4`（初期値 3）、`--limit-percent 10..75`（初期値 50）。

## `apply` が変更するもの

- 新しい zram デバイスを追加します（既存のものには触りません）。`zstd` が使えれば zstd で圧縮します
- `mem_limit` = RAM の 50%。圧縮データがサーバーのメモリを使い切らないようにします
- スワップ優先度 100。ディスクスワップより先に使われ、ディスクスワップはそのまま残ります
- `vm.swappiness=150`、`vm.page-cluster=0`。元の値は `revert` で戻します

退避中のデータが空きメモリに収まらない場合、`revert` は実行を拒否します（`--force` で強制できます）。

## 稼働状況ページ

サーバー側で生成する HTML です。REST API も JavaScript も使わず、このページからは何も変更できません。`127.0.0.1` だけで待ち受けるので、パスの接頭辞を取り除くリバースプロキシ経由で公開してください。

## ライセンス

Apache-2.0
