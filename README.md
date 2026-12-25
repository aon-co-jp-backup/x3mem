# x3mem

[日本語版はこちら](README.japan.md)

Compressed memory and smartphone-style "virtual RAM" for Linux (VPS, servers, PCs), written in Rust (async, one tokio worker per CPU).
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
x3mem doctor
x3mem vram list
x3mem vram serve --device <pci address> [--size-mib N]
x3mem hw                     # detected CPU and GPU
```

Options for `plan` and `apply`: `--multiplier 1.5..4` (default 3), `--limit-percent 10..75` (default 40), and `--extend-percent 0..200` (default 0).

## How it works

- `apply` adds one zram chunk (a quarter of RAM) with swap priority 100. Existing zram devices and disk swap are left alone. Pages are compressed with `lz4`, with `zstd` set as the secondary algorithm; if the kernel has no recompression support (`CONFIG_ZRAM_MULTI_COMP`) or no `lz4`, `zstd` alone is used when available
- Every 5 seconds the daemon adds a chunk when the existing ones are 70% full and the ratio allows it, and removes empty extra chunks
- Every hour the daemon recompresses with `zstd` the pages that were not accessed since the previous pass. Without the daemon, pages stay in `lz4`
- `--limit-percent` is the RAM budget for compressed data. It is a soft limit: no per-device `mem_limit` is set, because hitting it makes swap writes fail (the v1 bug). Over budget, growth stops and swappiness is lowered
- `vm.swappiness` and `vm.page-cluster` are changed; `revert` restores the previous values

`revert` refuses to run when the swapped data would not fit in the available RAM (`--force` overrides this). While the system is shutting down, x3mem skips its own swapoff to avoid stalling the reboot; systemd may still deactivate the swap itself. `revert` retries while a device is briefly busy. It restores both settings before removing the devices, so they are back even if removal fails or is interrupted; run `revert` again to remove any device that is left. When x3mem is not active, `revert` does nothing and succeeds.

Compression runs on the CPUs inside the kernel. GPUs are not used for compression (see the experimental VRAM swap below): CUDA cannot accelerate kernel zram, and Linux has no DirectX.

## Safety

- `apply` refuses when there is no disk swap or less than 10% of RAM is available (`x3mem apply --force` overrides this)
- Recompression is skipped while less than 10% of RAM is available
- Emergency off switch: create `/etc/x3mem.disable`, or add `x3mem.disable` to the kernel command line, and the systemd units will not start

## Status page

The page is server-rendered HTML: no REST API, no JavaScript, and nothing can be changed through it. It listens on `127.0.0.1` only; publish it through a reverse proxy that strips the path prefix.

To show the memory status from before installation, write it as plain text to `/etc/x3mem.before` (world-readable, mode 644). The page shows it under "導入前 / Before x3mem"; without the file the section is omitted.

## Virtual memory (disk-backed)

`--extend-percent N` (0-200, default 0) adds a swap file at `/var/lib/x3mem/swapfile`, N percent of RAM, on top of compression. `200` adds twice the RAM size. It is real disk space, so it is much slower than RAM. `apply` refuses on a system with no existing disk swap unless you add `--force`.

```bash
x3mem apply --extend-percent 200
swapon --show
```

```bash
# /etc/systemd/system/x3mem.service
ExecStart=/usr/local/bin/x3mem apply --extend-percent 200
```

## GPU memory (VRAM) swap — experimental

Off by default. It can use the memory window (BAR) of a PCI display device that has **no driver bound**, as swap. Only the BAR size is usable, not necessarily all VRAM.

```bash
install -m 644 deploy/x3mem-vram.service /etc/systemd/system/
x3mem vram list
echo 'X3MEM_VRAM_DEVICE=0000:01:00.0' > /etc/x3mem-vram.env
systemctl daemon-reload
systemctl enable --now x3mem-vram
```

Not verified on a real GPU. If the VRAM server is killed while the swap is in use, processes holding pages there are killed. A server without a GPU cannot use this.

### `x3mem-gpu`: compressed GPU memory experiment, Ver2 (Windows / Android)

A userspace experiment: 4 KiB pages are LZ4-compressed and kept in GPU memory (CUDA or OpenCL), with overflow to host RAM. It is **not** system swap and does not enlarge the memory the OS sees.

Ver2 is multithreaded and asynchronous: pages are compressed in parallel, one thread owns the GPU, and the store can be shared between threads or used from async code (`write_async` / `read_async`).

```powershell
cargo build --release --bin x3mem-gpu
.\target\release\x3mem-gpu.exe bench --backend auto --mib 256 --multiplier 2 --threads 4
```

Windows installer: copy `x3mem-gpu.exe` to `installer.exe` and run it (installs to `%LOCALAPPDATA%\Programs\x3mem`).

Measured with `--mib 256 --multiplier 2` (all data verified):

| MiB/s (write / read) | GeForce GT 730 | Mali-G68 MC4 |
|---|---|---|
| raw copy | 14639 / 183 | 2876 / 4961 |
| zero (>100:1) | 726 / 728 | 344 / 412 |
| text (2:1) | 273 / 343 | 152 / 232 |
| mixed (2:1) | 293 / 351 | 181 / 235 |
| random (1:1) | 290 / 342 | 176 / 243 |
| write+read, 1 thread | 178 | 106 |
| write+read, 4 threads | 554 | 323 |
| write+read, async (tokio) | 468 | 278 |

With 4 threads, concurrent write+read is about 3x faster than with 1. Random data does not compress and spills to RAM, and all compressed paths remain much slower than a raw copy write.

## `x3mem-llm` (Ver3): CPU + GPU placement for larger local LLMs — experimental

For GGUF models that do not fit in one GPU. It reads the GGUF header, decides which layers and MoE experts go to the GPU and which stay in CPU RAM, and runs [llama.cpp](https://github.com/ggml-org/llama.cpp) with the matching options (`-ot` / `-nkvo`, or `-ngl 0` when the CPU alone is faster).

```powershell
cargo build --release --bin x3mem-llm
.\target\release\x3mem-llm.exe plan  model.gguf --vram 1700 --gpu-gbps 14
.\target\release\x3mem-llm.exe bench model.gguf --llama <llama.cpp dir> --vram 1700 --gpu-gbps 14
.\target\release\x3mem-llm.exe run   model.gguf --llama <llama.cpp dir> --vram 1700 --gpu-gbps 14
```

**Set `--gpu-gbps` (your GPU memory speed) and `--vram` (free VRAM).** The default of 40 GB/s is an unmeasured assumption and is wrong for weak GPUs; a wrong value can make the plan much slower than CPU only. Auto-detected free VRAM (`nvidia-smi`) can differ from what llama.cpp reports.

### What is combined

- **Heterogeneous CPU/GPU placement**: the idea behind KTransformers (our reading of the "folding-like name" technology used to run DeepSeek on a single GPU; the description was vague). This is not KTransformers code, only the idea expressed through llama.cpp options.
- **Toshiba "quantum-inspired" computing**: our own implementation of ballistic Simulated Bifurcation, used for the placement search. It is not Toshiba's SQBM+ product.
- **[open-cpu](https://github.com/aon-co-jp/open-cpu)**: used to report the CPU features.
- **open-directx, open-cuda, aruaru-llm**: **not used** by `x3mem-llm`. GPU computation is done entirely by llama.cpp.

### Measured

GeForce GT 730 (2 GB, Vulkan), 16 CPU threads, llama.cpp b13708, `granite-3.1-1b-a400m-instruct` Q4_K_M (MoE, 782 MiB), ctx 4096, 64 tokens, one run each (expect noise). Tokens per second:

| `--gpu-gbps` / `--vram` | plan chosen | CPU only | x3mem plan | llama.cpp auto |
|---|---|---|---|---|
| 14 / 1700 | CPU only | 12.88 | 12.87 | 9.35 |
| 14 / 700 | CPU only | 12.12 | 12.51 | 10.21 |
| 100 / 1700 (too optimistic) | mostly GPU | 11.79 | 7.00 | 6.85 |
| 100 / 800 (too optimistic) | split experts (`-ot`) | 11.68 | 3.90 | 12.50 |

Read this as follows: llama.cpp accepts the generated `-ot` rules, and with a realistic GPU speed the tool correctly picks CPU only. **No speedup over CPU only was demonstrated on this machine.** A speedup on a faster GPU, and running models larger than you otherwise could, are **unverified**.

## `x3mem-llm` Ver4: measured placement (`tune`)

Ver3 planned from an assumed GPU speed (`--gpu-gbps 40`), which was wrong for a weak GPU: the plan was slower than not using the GPU at all. Ver4 does not trust the estimate. `tune` runs CPU only, llama.cpp auto, and several x3mem plans (different assumed GPU speeds, all or half of the VRAM) on your machine, re-times the best two, and prints the fastest arguments. `run --tune` uses them directly. It costs one short generation per candidate.

```sh
x3mem-llm tune model.gguf --llama /path/to/llama.cpp
x3mem-llm run  model.gguf --llama /path/to/llama.cpp --tune -- -p "Hello"
```

Measured on the same GT 730 2 GB machine and model as above, default options, two separate runs:

| | tokens/s (run 1) | tokens/s (run 2) |
|---|---|---|
| llama.cpp auto | 7.86 | 5.99 |
| x3mem plan (Ver3, default settings) | 7.37 | 9.19 |
| `tune` choice (CPU only, re-measured) | 12.57 | 12.62 |

So `tune` was about 1.4-1.7x faster than the Ver3 default plan here. It did **not** beat plain CPU only: it found that CPU only is fastest on this card. A gain on a faster GPU is unverified.

### What was researched, and what software cannot do

- [Toshiba SQBM+](https://www.hokkaido-np.co.jp/article/1329533/) (Simulated Bifurcation) and [Fujitsu Digital Annealer](https://arxiv.org/pdf/1806.08815) search for good combinations. Here they can only choose a placement; they cannot add VRAM or compute. This placement problem is a small chain that exact dynamic programming already solves optimally.
- DeepSeek: no technique called "folding" was found. ["Parallel Folding"](https://arxiv.org/pdf/2603.07685) is NVIDIA Megatron Core's multi-GPU training method. DeepSeek's [Engram](https://intelligibberish.com/articles/deepseek-engram-memory-architecture-bypass-gpu-restrictions/) is a model architecture, so it cannot be added to an existing GGUF model.
- [NTT IOWN](https://group.ntt/en/newsrelease/2026/03/02/260302a.html) is optical network hardware. It cannot be implemented in this repository.
- Online 3D games and DirectX/CUDA workloads are not accelerated by this tool.

## `x3mem-llm` Ver5: any number of GPUs, multi-CPU, power limits

- GPUs are detected from `llama --list-devices` (any vendor and any count, mixed NVIDIA / AMD / Intel included), falling back to `nvidia-smi`. A card exposed by several backends is counted once.
- `--device <a,b>` selects llama.cpp devices (e.g. `Vulkan0,Vulkan2`), `--vram <MiB,...>` sets free VRAM per GPU, `--reserve <MiB>` keeps memory free on each GPU (default 300).
- Physical cores are counted across all CPU sockets, NUMA nodes are detected, and the model file is pre-read by multiple threads before llama.cpp maps it.
- `x3mem-llm power` shows each GPU's power status, `power --restore` puts back saved limits, and `--power-limit <W>` caps each GPU while llama.cpp runs. Changing limits needs administrator/root; the previous limits are restored afterwards.

Limits of what has been verified: multi-GPU handling was tested only with simulated device lists. The only real card available was a GeForce GT 730 (2 GB), which reports no power values, and no speed gain has been demonstrated.

## Supported devices

| Device | Support |
|---|---|
| Linux VPS or physical server with root | Yes |
| Linux PC with root | Yes |
| Shared rental server without root | No |
| Android phone or tablet, already rooted | Experimental, not verified on a real device |
| Android without root, iPhone, iPad, Windows, macOS | No |

Run `x3mem doctor` to see whether this machine can run x3mem and why not. It only reads.

Games and local LLMs get more usable capacity, not more speed. x3mem does not increase GPU memory seen by games or LLM runtimes.

## Before and after (a real VPS)

AlmaLinux 10, 3 vCPU, 1702 MB RAM, no GPU. Values are snapshots and change with load.

| (MB) | RAM used | RAM available | swap total | swap used | swap free |
|---|---|---|---|---|---|
| Before x3mem | 786 | 916 | 2047 | 1728 | 319 |
| Compression only (100%) | 665 | 1037 | 4176 | 2029 | 2146 |
| Compression (3x) + virtual memory 200% | 718 | 984 | 5879 | 2018 | 3860 |

The disk swap that existed before is almost full, and compression does not empty it at once. The swap file takes about 3.3 GB of disk.

## Android (already-rooted devices only)

x3mem never unlocks a bootloader and never wipes data. **Unlocking a bootloader erases all data on almost every device**, and no software can prevent that, so no unlock procedure is given here. If your phone is not rooted, use the vendor's built-in "RAM Plus" / "memory extension" setting.

For rooted devices, a Magisk module skeleton is in `deploy/android/magisk`. No Android binary is shipped: build `x3mem` for your device yourself and place it next to `service.sh`. Create `/data/adb/x3mem/disable` to stop it from starting. Not verified on a real device.

## Phone backup

### Android app (APK)

Download `x3mem-backup.apk` from the [backup-v1.0 release](https://github.com/aon-co-jp/x3mem/releases/tag/backup-v1.0) (Android 8 or later, sideload; no permissions requested). It only copies: it never deletes, renames or moves your files.

1. Add the folders to back up. Android 11+ does not allow picking the storage root or the Download root, so pick folders such as DCIM, Pictures or Documents.
2. Save as one ZIP (for example to Google Drive), or split into 18 MB parts.
3. Share the parts with Gmail, an FTP app and so on. `RESTORE.txt` explains how to join them.

Keep two copies in different places. App-private data, SMS and contacts are not included. Build it yourself with `deploy/android/apk/build.sh`.

### Termux script

`deploy/android/backup.sh` runs in Termux without root. It only copies; it deletes nothing and sends no mail by itself.

```sh
termux-setup-storage
pkg install rclone
rclone config
sh backup.sh cloud gdrive:phone-backup server:phone-backup
sh backup.sh archive
sh backup.sh mail DCIM/Camera
```

- `cloud`: copies to two rclone remotes (for example Google Drive and a rental server over SFTP/FTPS) and checks each copy.
- `archive`: makes a `tar.gz` with SHA-256 in `Download/x3mem-backup`, to upload with any FTP app (prefer FTPS or SFTP).
- `mail`: compresses and splits into 18 MB parts (`PART_MB` changes it) with checksums and restore steps in `RESTORE.txt`. Attach one part per mail and send it to yourself.

Limits: app-private data (chats, game saves, authenticator keys, banking apps), SMS and contacts are **not** included, so this cannot guarantee that nothing is ever lost. Archives are not encrypted. Gmail may block archives that contain APK files. Large folders make hundreds of parts, so use `mail` for small important folders. Gmail and Google Drive share one quota and one account, so they are not two independent copies. Restore once to check. Not verified on a real phone or with real mail sending.

## License

Apache-2.0
