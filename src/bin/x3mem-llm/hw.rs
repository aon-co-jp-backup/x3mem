//! Finds the CPUs and GPUs of this machine, and warms the page cache.
//!
//! GPUs come from `llama --list-devices`, so any vendor and any number of cards
//! that llama.cpp can drive (CUDA, Vulkan, SYCL, HIP...) is handled the same way.

use std::io::Read;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub struct Gpu {
    /// llama.cpp device name, such as `Vulkan0`; empty when unknown.
    pub name: String,
    pub description: String,
    pub total_mib: u64,
    pub free_mib: u64,
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Lines such as `  Vulkan0: AMD Radeon RX 7900 XT (20464 MiB, 19000 MiB free)`.
fn parse_devices(text: &str) -> Vec<Gpu> {
    text.lines()
        .filter_map(|line| {
            let (name, rest) = line.trim().split_once(": ")?;
            let (description, memory) = rest.strip_suffix(" MiB free)")?.rsplit_once(" (")?;
            let (total, free) = memory.split_once(" MiB, ")?;
            Some(Gpu {
                name: name.into(),
                description: description.into(),
                total_mib: total.parse().ok()?,
                free_mib: free.parse().ok()?,
            })
        })
        .collect()
}

/// One card can show up under several backends (CUDA0 and Vulkan0). Keep the
/// backend that sees the most cards, so mixed vendors stay together; ties go to
/// the vendor's own backend. A card only another backend sees is added.
fn dedupe(all: Vec<Gpu>) -> Vec<Gpu> {
    let backend = |g: &Gpu| g.name.trim_end_matches(|c: char| c.is_ascii_digit()).to_string();
    let mut backends: Vec<String> = all.iter().map(backend).collect();
    backends.dedup();
    let rank = |b: &str| {
        let count = all.iter().filter(|g| backend(g) == b).count();
        let native = ["CUDA", "HIP", "ROCm", "Metal", "SYCL", "Vulkan"];
        let preference = native.iter().position(|n| *n == b).map_or(0, |i| native.len() - i);
        (count, preference)
    };
    backends.sort_by_key(|b| std::cmp::Reverse(rank(b)));
    let mut kept: Vec<Gpu> = Vec::new();
    for b in &backends {
        // Cards already listed by a better backend, matched one for one.
        let mut unmatched: Vec<String> = kept.iter().map(|g| g.description.clone()).collect();
        for g in all.iter().filter(|g| backend(g) == *b) {
            match unmatched.iter().position(|d| *d == g.description) {
                Some(i) => {
                    unmatched.remove(i);
                }
                None => kept.push(g.clone()),
            }
        }
    }
    kept
}

/// All GPUs: from llama.cpp when it is available, else from nvidia-smi.
pub fn gpus(llama: Option<&Path>) -> Vec<Gpu> {
    if let Some(exe) = llama {
        if let Ok(out) = Command::new(exe).arg("--list-devices").output() {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            let found = dedupe(parse_devices(&text));
            if !found.is_empty() {
                return found;
            }
        }
    }
    let query = ["--query-gpu=name,memory.total,memory.free", "--format=csv,noheader,nounits"];
    let text = output("nvidia-smi", &query).unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let mut field = line.split(',').map(str::trim);
            Some(Gpu {
                name: String::new(),
                description: field.next()?.into(),
                total_mib: field.next()?.parse().ok()?,
                free_mib: field.next()?.parse().ok()?,
            })
        })
        .collect()
}

pub fn logical_cpus() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get())
}

/// Physical cores across all CPU sockets (half the logical CPUs if unknown).
pub fn physical_cores() -> usize {
    let found = if cfg!(windows) {
        let script = "(Get-CimInstance Win32_Processor | Measure-Object NumberOfCores -Sum).Sum";
        output("powershell", &["-NoProfile", "-Command", script]).and_then(|t| t.trim().parse().ok())
    } else {
        std::fs::read_to_string("/proc/cpuinfo").ok().map(|t| count_cores(&t))
    };
    let logical = logical_cpus();
    // A process restricted to fewer CPUs must not start more threads than that.
    found.filter(|&n| n > 0).unwrap_or(logical / 2).clamp(1, logical)
}

fn count_cores(cpuinfo: &str) -> usize {
    let mut cores = std::collections::BTreeSet::new();
    let mut socket = "";
    for line in cpuinfo.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        match key.trim() {
            "physical id" => socket = value.trim(),
            "core id" => {
                cores.insert((socket, value.trim()));
            }
            _ => {}
        }
    }
    cores.len()
}

/// NUMA nodes; more than one usually means a multi-socket machine.
#[cfg(windows)]
pub fn numa_nodes() -> usize {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetNumaHighestNodeNumber(highest: *mut u32) -> i32;
    }
    let mut highest = 0u32;
    // SAFETY: the pointer is valid for the duration of the call.
    if unsafe { GetNumaHighestNodeNumber(&mut highest) } != 0 {
        highest as usize + 1
    } else {
        1
    }
}

#[cfg(not(windows))]
pub fn numa_nodes() -> usize {
    let Ok(dir) = std::fs::read_dir("/sys/devices/system/node") else { return 1 };
    dir.filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.strip_prefix("node"))
                .is_some_and(|n| n.parse::<u32>().is_ok())
        })
        .count()
        .max(1)
}

/// Reads the whole file with several threads so the OS caches it before
/// llama.cpp maps it. Returns the number of bytes read.
pub fn prewarm(path: &Path, threads: usize) -> u64 {
    use std::io::{Seek, SeekFrom};
    let Ok(len) = std::fs::metadata(path).map(|m| m.len()) else { return 0 };
    let part = len.div_ceil(threads.max(1) as u64).max(1);
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..len.div_ceil(part))
            .map(|i| {
                s.spawn(move || {
                    let Ok(mut file) = std::fs::File::open(path) else { return 0 };
                    if file.seek(SeekFrom::Start(i * part)).is_err() {
                        return 0;
                    }
                    let mut chunk = file.take(part);
                    let mut buffer = vec![0u8; 1 << 20];
                    let mut total = 0;
                    while let Ok(n @ 1..) = chunk.read(&mut buffer) {
                        total += n as u64;
                    }
                    total
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap_or(0)).sum()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fake machine with `count` identical cards of one backend.
    pub fn cards(backend: &str, description: &str, count: usize, free: u64) -> String {
        (0..count)
            .map(|i| format!("  {backend}{i}: {description} ({free} MiB, {free} MiB free)\n"))
            .collect()
    }

    #[test]
    fn three_cards_of_each_vendor() {
        for (backend, name) in [("CUDA", "NVIDIA RTX 3090"), ("Vulkan", "AMD RX 7900"), ("SYCL", "Intel Arc A770")] {
            let found = dedupe(parse_devices(&cards(backend, name, 3, 16000)));
            assert_eq!(found.len(), 3, "{name}");
            assert_eq!(found[2].name, format!("{backend}2"));
        }
    }

    #[test]
    fn four_eight_and_twelve_cards_of_each_vendor() {
        for (backend, name) in [("CUDA", "NVIDIA RTX 3090"), ("Vulkan", "AMD RX 7900"), ("SYCL", "Intel Arc A770")] {
            for count in [4, 8, 12] {
                let found = dedupe(parse_devices(&cards(backend, name, count, 16000)));
                assert_eq!(found.len(), count, "{count} x {name}");
            }
        }
    }

    #[test]
    fn four_of_each_vendor_in_one_machine() {
        let text = format!(
            "{}{}{}",
            cards("CUDA", "NVIDIA RTX 4090", 4, 23000),
            cards("Vulkan", "AMD Radeon RX 7900 XT", 4, 19000),
            cards("SYCL", "Intel(R) Arc(TM) A770", 4, 15000),
        );
        assert_eq!(dedupe(parse_devices(&text)).len(), 12);
    }

    #[test]
    fn mixed_vendors_are_counted_once() {
        let text = "Available devices:\n\
            CUDA0: NVIDIA RTX 4090 (24000 MiB, 23000 MiB free)\n\
            Vulkan0: NVIDIA RTX 4090 (24000 MiB, 23000 MiB free)\n\
            Vulkan1: AMD Radeon RX 7900 XT (20000 MiB, 19000 MiB free)\n\
            Vulkan2: Intel(R) Arc(TM) A770 (16000 MiB, 15000 MiB free)\n";
        let names: Vec<_> = dedupe(parse_devices(text)).into_iter().map(|g| g.name).collect();
        assert_eq!(names, ["Vulkan0", "Vulkan1", "Vulkan2"]);
    }

    #[test]
    fn native_backend_wins_a_tie_and_extra_cards_are_kept() {
        let text = format!("{}{}", cards("Vulkan", "NVIDIA A", 3, 8000), cards("CUDA", "NVIDIA A", 3, 8000));
        let found = dedupe(parse_devices(&text));
        assert_eq!(found.len(), 3);
        assert!(found.iter().all(|g| g.name.starts_with("CUDA")));
    }

    #[test]
    fn counts_cores_over_two_sockets() {
        let info = "physical id : 0\ncore id : 0\n\nphysical id : 0\ncore id : 0\n\nphysical id : 1\ncore id : 0\n";
        assert_eq!(count_cores(info), 2);
    }

    #[test]
    fn prewarm_reads_everything() {
        let path = std::env::temp_dir().join(format!("x3mem-warm-{}", std::process::id()));
        std::fs::write(&path, vec![7u8; 3_000_001]).unwrap();
        assert_eq!(prewarm(&path, 4), 3_000_001);
        std::fs::remove_file(path).unwrap();
    }
}
