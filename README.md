# x3mem

[日本語版はこちら](README.japan.md)

Smartphone-style "virtual RAM" for Linux VPS servers, written in Rust (async, one tokio worker per CPU).
Live status page: https://easy-web.tokyo/x3mem

## What it does, and what it does not

x3mem adds compressed swap in RAM (Linux **zram**) in small chunks, up to twice the physical memory, so nominal memory can reach RAM + virtual RAM = **3 × RAM**. It grows only as far as the measured compression ratio justifies.

It does **not** add physical memory. How much really fits depends on how well your data compresses:

| Compression ratio | Effective memory (default settings) |
|---|---|
| 2 : 1 | about 1.4 × RAM |
| 3 : 1 | about 1.7 × RAM |
| 4 : 1 | about 2.1 × RAM |
| 5 : 1 or better | about 2.6 × RAM or more |

These figures exclude any disk swap you already have. Already-compressed or encrypted data gains nothing.

## Requirements

- A full virtual machine or physical host (KVM, Xen HVM, VMware, ...). Containers (OpenVZ, LXC, Docker) are refused.
- Linux with the `zram` module, plus `modprobe`, `mkswap`, `swapon` and `swapoff`
- systemd (for `systemd-detect-virt` and the unit files)

## Install

```bash
cargo build --release
install -m 755 target/release/x3mem /usr/local/bin/x3mem
install -m 644 deploy/x3mem.service deploy/x3mem-daemon.service deploy/x3mem-web.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now x3mem.service x3mem-daemon.service x3mem-web.service
```

## Commands

```bash
x3mem status                 # memory and swap
x3mem plan                   # dry run, changes nothing
x3mem apply                  # enable (root)
x3mem daemon                 # grow and shrink it as needed (root)
x3mem revert                 # disable and restore settings (root)
x3mem serve --port 8150      # status page on 127.0.0.1
x3mem hw                     # detected CPU and GPU
```

Options for `plan` and `apply`: `--multiplier 1.5..4` (default 3) and `--limit-percent 10..75` (default 40).

## How it works

- `apply` adds one zram chunk (a quarter of RAM) with swap priority 100. Existing zram devices and disk swap are left alone. Pages are compressed with `lz4`, with `zstd` set as the secondary algorithm; if the kernel has no recompression support (`CONFIG_ZRAM_MULTI_COMP`) or no `lz4`, `zstd` alone is used when available
- Every 5 seconds the daemon adds a chunk when the existing ones are 70% full and the ratio allows it, and removes empty extra chunks
- Every hour the daemon recompresses with `zstd` the pages that were not accessed since the previous pass. Without the daemon, pages stay in `lz4`
- `--limit-percent` is the RAM budget for compressed data. It is a soft limit: no per-device `mem_limit` is set, because hitting it makes swap writes fail (the v1 bug). Over budget, growth stops and swappiness is lowered
- `vm.swappiness` and `vm.page-cluster` are changed; `revert` restores the previous values

`revert` refuses to run when the swapped data would not fit in the available RAM (`--force` overrides this). While the system is shutting down, x3mem skips its own swapoff to avoid stalling the reboot; systemd may still deactivate the swap itself. `revert` retries while a device is briefly busy. It restores both settings before removing the devices, so they are back even if removal fails or is interrupted; run `revert` again to remove any device that is left.

Compression runs on the CPUs inside the kernel. GPUs are not used: CUDA cannot accelerate kernel zram, and Linux has no DirectX.

## Safety

- `apply` refuses when there is no disk swap or less than 10% of RAM is available (`x3mem apply --force` overrides this)
- Recompression is skipped while less than 10% of RAM is available
- Emergency off switch: create `/etc/x3mem.disable`, or add `x3mem.disable` to the kernel command line, and the systemd units will not start

## Status page

The page is server-rendered HTML: no REST API, no JavaScript, and nothing can be changed through it. It listens on `127.0.0.1` only; publish it through a reverse proxy that strips the path prefix.

## License

Apache-2.0
