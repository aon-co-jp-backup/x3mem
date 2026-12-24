//! `vram bench`: measures the compressed store on a real GPU and checks every byte.

use crate::gpu;
use crate::vstore::{Store, PAGE};
use std::time::Instant;

const BATCH: usize = 1 << 20;

fn random(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

/// Fills one batch. The content depends only on the kind and the batch number.
fn fill(kind: &str, number: usize, out: &mut [u8]) {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(number as u64 + 1) | 1;
    let words = ["memory", "page", "tensor", "layer", "the", "of", "x3mem", "0.5", "token", "game"];
    for (i, page) in out.chunks_mut(PAGE).enumerate() {
        match kind {
            "zero" => page.fill(0),
            "text" => {
                let mut at = 0;
                while at < page.len() {
                    let w = words[random(&mut seed) as usize % words.len()].as_bytes();
                    for &b in w.iter().chain(b" ") {
                        if at < page.len() {
                            page[at] = b;
                            at += 1;
                        }
                    }
                }
            }
            // A quarter zero, half text-like, a quarter random.
            "mixed" => fill(["zero", "text", "text", "random"][i % 4], number * 4099 + i + 1, page),
            _ => page.iter_mut().for_each(|b| *b = (random(&mut seed) >> 24) as u8),
        }
    }
}

fn mib_per_s(bytes: usize, since: Instant) -> f64 {
    bytes as f64 / 1048576.0 / since.elapsed().as_secs_f64().max(1e-9)
}

/// Raw copy speed and exactness without compression, for comparison.
fn baseline(backend: &str, bytes: usize) -> Result<(), String> {
    let mut device = gpu::open(backend, bytes)?;
    let (mut data, mut back) = (vec![0; BATCH], vec![0; BATCH]);
    let (mut write, mut read) = (0.0, 0.0);
    for n in 0..bytes / BATCH {
        fill("random", n, &mut data);
        let t = Instant::now();
        device.write(n * BATCH, &data)?;
        write += t.elapsed().as_secs_f64();
        let t = Instant::now();
        device.read(n * BATCH, &mut back)?;
        read += t.elapsed().as_secs_f64();
        if back != data {
            return Err("raw copy mismatch".into());
        }
    }
    let mib = (bytes / BATCH) as f64;
    println!("device: {}", device.name());
    println!("raw copy      write {:7.0} MiB/s  read {:7.0} MiB/s  verified", mib / write, mib / read);
    Ok(())
}

pub fn run(backend: &str, vram_mib: usize, multiplier: usize, threads: usize) -> Result<(), String> {
    if !(16..=4096).contains(&vram_mib) || !(1..=4).contains(&multiplier) {
        return Err("--mib must be 16-4096 and --multiplier 1-4".into());
    }
    let logical = vram_mib * multiplier * BATCH;
    baseline(backend, vram_mib * BATCH)?;
    println!("GPU block {vram_mib} MiB, virtual memory {} MiB", vram_mib * multiplier);
    for kind in ["zero", "text", "mixed", "random"] {
        let name = backend.to_string();
        let store = Store::new(move || gpu::open(&name, vram_mib * BATCH), logical / PAGE, 0)?;
        let (mut data, mut back) = (vec![0; BATCH], vec![0; BATCH]);
        let mut write = 0.0;
        for n in 0..logical / BATCH {
            fill(kind, n, &mut data);
            let t = Instant::now();
            store.write(n * BATCH / PAGE, &data)?;
            write += t.elapsed().as_secs_f64();
        }
        // Rewrite every 7th batch with other content to exercise slot reuse.
        for n in (0..logical / BATCH).step_by(7) {
            fill(kind, n + 1_000_000, &mut data);
            store.write(n * BATCH / PAGE, &data)?;
        }
        let t = Instant::now();
        for n in 0..logical / BATCH {
            store.read(n * BATCH / PAGE, &mut back)?;
        }
        let read = mib_per_s(logical, t);
        for n in 0..logical / BATCH {
            fill(kind, if n % 7 == 0 { n + 1_000_000 } else { n }, &mut data);
            store.read(n * BATCH / PAGE, &mut back)?;
            if back != data {
                return Err(format!("{kind}: data mismatch in MiB {n}"));
            }
        }
        let u = store.usage();
        let ratio = logical as f64 / (u.gpu_bytes + u.host_bytes).max(1) as f64;
        let ratio = if ratio > 100.0 { ">100".to_string() } else { format!("{ratio:.2}") };
        println!(
            "{kind:<7} ratio {ratio:>5}:1  GPU {:5} MiB  spilled to RAM {:5} MiB  write {:6.0} MiB/s  read {read:6.0} MiB/s  verified",
            u.gpu_bytes / BATCH,
            u.host_bytes / BATCH,
            (logical / BATCH) as f64 / write,
        );
    }
    concurrent(backend, vram_mib * BATCH, logical, threads)?;
    asynchronous(backend, vram_mib * BATCH, logical)
}

fn open_store(backend: &str, vram: usize, logical: usize) -> Result<Store, String> {
    let name = backend.to_string();
    Store::new(move || gpu::open(&name, vram), logical / PAGE, 0)
}

/// Several threads write and read disjoint batches of one store at once.
fn concurrent(backend: &str, vram: usize, logical: usize, threads: usize) -> Result<(), String> {
    let store = open_store(backend, vram, logical)?;
    let batches = logical / BATCH;
    let start = std::time::Instant::now();
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|t| {
                let store = &store;
                scope.spawn(move || -> Result<(), String> {
                    let (mut data, mut out) = (vec![0u8; BATCH], vec![0u8; BATCH]);
                    for n in (t..batches).step_by(threads) {
                        fill("text", n, &mut data);
                        store.write(n * BATCH / PAGE, &data)?;
                        store.read(n * BATCH / PAGE, &mut out)?;
                        if data != out {
                            return Err(format!("concurrent verify failed at batch {n}"));
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        workers.into_iter().try_for_each(|w| w.join().map_err(|_| "thread panicked".to_string())?)
    })?;
    println!("{threads} threads, write+read verified: {:.0} MiB/s", mib_per_s(logical * 2, start));
    Ok(())
}

/// The same check through the async API.
fn asynchronous(backend: &str, vram: usize, logical: usize) -> Result<(), String> {
    let store = std::sync::Arc::new(open_store(backend, vram, logical)?);
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let start = std::time::Instant::now();
    runtime.block_on(async {
        let mut tasks = tokio::task::JoinSet::new();
        for n in 0..logical / BATCH {
            let store = store.clone();
            tasks.spawn(async move {
                let mut data = vec![0u8; BATCH];
                fill("text", n, &mut data);
                store.clone().write_async(n * BATCH / PAGE, data.clone()).await?;
                let out = store.read_async(n * BATCH / PAGE, BATCH).await?;
                if out != data {
                    return Err(format!("async verify failed at batch {n}"));
                }
                Ok::<(), String>(())
            });
        }
        while let Some(done) = tasks.join_next().await {
            done.map_err(|e| e.to_string())??;
        }
        Ok::<(), String>(())
    })?;
    println!("async, write+read verified: {:.0} MiB/s", mib_per_s(logical * 2, start));
    Ok(())
}

/// Parses `--backend`, `--mib`, `--multiplier` and `--threads`.
pub fn command(args: &[String]) -> Result<(), String> {
    let (mut backend, mut mib, mut multiplier) = ("auto".to_string(), 128, 3);
    let mut threads = 4;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let v = it.next().ok_or(format!("{a} needs a value"))?;
        let number = || v.parse::<usize>().map_err(|_| format!("bad number: {v}"));
        match a.as_str() {
            "--backend" => backend = v.clone(),
            "--mib" => mib = number()?,
            "--multiplier" => multiplier = number()?,
            "--threads" => threads = number()?.clamp(1, 64),
            _ => return Err(format!("unknown argument: {a}")),
        }
    }
    run(&backend, mib, multiplier, threads)
}
