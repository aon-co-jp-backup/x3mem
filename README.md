# x3mem

[日本語版はこちら](README.japan.md)

Smartphone-style "virtual RAM" for Linux VPS servers, written in Rust with no external dependencies.
Live status page: https://easy-web.tokyo/x3mem

## What it does, and what it does not

x3mem creates a compressed swap device in RAM (Linux **zram**) sized at twice the physical memory, so the server can advertise RAM + virtual RAM = **3 × RAM**.

It does **not** add physical memory. How much really fits depends on how well your data compresses:

| Compression ratio | Effective memory (default settings) |
|---|---|
| 2 : 1 | about 1.5 × RAM |
| 3 : 1 | about 2 × RAM |
| 4 : 1 | about 2.5 × RAM |

These figures exclude any disk swap you already have. Already-compressed or encrypted data gains nothing.

## Requirements

- A full virtual machine or physical host (KVM, Xen HVM, VMware, ...). Containers (OpenVZ, LXC, Docker) are refused.
- Linux with the `zram` module, plus `modprobe`, `mkswap`, `swapon` and `swapoff`
- systemd (for `systemd-detect-virt` and the unit files)

## Install

```bash
cargo build --release
install -m 755 target/release/x3mem /usr/local/bin/x3mem
install -m 644 deploy/x3mem.service deploy/x3mem-web.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now x3mem.service x3mem-web.service
```

## Commands

```bash
x3mem status                 # memory and swap
x3mem plan                   # dry run, changes nothing
x3mem apply                  # enable (root)
x3mem revert                 # disable and restore settings (root)
x3mem serve --port 8150      # status page on 127.0.0.1
```

Options for `plan` and `apply`: `--multiplier 1.5..4` (default 3) and `--limit-percent 10..75` (default 50).

## What `apply` changes

- Adds a new zram device (existing ones are left alone), `zstd` compression when available
- `mem_limit` = 50% of RAM, so compressed data cannot take over the host
- Swap priority 100: used before disk swap, which is left as it is
- `vm.swappiness=150`, `vm.page-cluster=0`; the previous values are restored by `revert`

`revert` refuses to run when the swapped data would not fit in the available RAM (`--force` overrides this).

## Status page

The page is server-rendered HTML: no REST API, no JavaScript, and nothing can be changed through it. It listens on `127.0.0.1` only; publish it through a reverse proxy that strips the path prefix.

## License

Apache-2.0
