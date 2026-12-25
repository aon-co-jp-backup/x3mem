//! Turns a model and a machine into a placement and llama.cpp arguments.

use crate::gguf::Model;
use crate::sbm::{self, Problem};
use std::collections::BTreeMap;

const MIB: u64 = 1 << 20;

#[derive(Debug, Clone)]
pub struct Machine {
    pub vram_mib: u64,
    pub reserve_mib: u64,
    pub ram_mib: u64,
    pub cpu_gbps: f64,
    pub gpu_gbps: f64,
    pub switch_ms: f64,
    pub threads: usize,
}

struct Group {
    tensors: Vec<String>,
    bytes: u64,
    /// Bytes actually read for one token (MoE reads only the routed experts).
    read: f64,
}

#[derive(Debug)]
pub struct Plan {
    pub args: Vec<String>,
    pub gpu_bytes: u64,
    pub cpu_bytes: u64,
    pub kv_bytes: u64,
    pub kv_on_gpu: bool,
    pub ctx: u64,
    pub moe: bool,
    pub solver: &'static str,
    /// Model-estimated memory-read time per token: (all CPU, planned).
    pub est_ms: (f64, f64),
    pub scores: Vec<(&'static str, f64)>,
    pub fits: bool,
}

fn groups(m: &Model) -> Vec<Group> {
    let experts = m.get("expert_count");
    let used = m.get("expert_used_count");
    let routed = if experts > 0 && used > 0 { used as f64 / experts as f64 } else { 1.0 };
    // Key order gives the chain: dense 0, experts 0, dense 1, ..., output.
    let mut map: BTreeMap<(u64, u8), Group> = BTreeMap::new();
    for t in &m.tensors {
        let layer = t.name.strip_prefix("blk.").and_then(|r| r.split('.').next()?.parse::<u64>().ok());
        let key = match layer {
            Some(l) if t.name.contains("_exps") => (l, 1),
            Some(l) => (l, 0),
            None if t.name.starts_with("output") => (u64::MAX, 0),
            None => continue, // token_embd and the like stay in llama.cpp's hands
        };
        let g = map.entry(key).or_insert(Group { tensors: Vec::new(), bytes: 0, read: 0.0 });
        g.tensors.push(t.name.clone());
        g.bytes += t.bytes;
        g.read += t.bytes as f64 * if key.1 == 1 { routed } else { 1.0 };
    }
    map.into_values().collect()
}

/// `-ot` value that keeps the named tensors on the CPU.
fn overrides(names: &[&str]) -> String {
    let mut by_suffix: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut rules = Vec::new();
    for n in names {
        match n.strip_prefix("blk.").and_then(|r| r.split_once('.')) {
            Some((layer, suffix)) => by_suffix.entry(suffix).or_default().push(layer),
            None => rules.push(format!("^{}$=CPU", n.replace('.', "\\."))),
        }
    }
    for (suffix, layers) in by_suffix {
        rules.push(format!("^blk\\.({})\\.{}$=CPU", layers.join("|"), suffix.replace('.', "\\.")));
    }
    rules.join(",")
}

pub fn make(m: &Model, hw: &Machine, ctx: u64, quant_kv: bool) -> Plan {
    let groups = groups(m);
    let model_ctx = m.get("context_length");
    let ctx = if model_ctx > 0 { ctx.min(model_ctx) } else { ctx };
    let layers = m.get("block_count");
    let heads = m.get("attention.head_count").max(1);
    let kv_heads = Some(m.get("attention.head_count_kv")).filter(|&h| h > 0).unwrap_or(heads);
    let key_len = Some(m.get("attention.key_length"))
        .filter(|&k| k > 0)
        .unwrap_or(m.get("embedding_length") / heads);
    let mut kv_bytes = layers * ctx * kv_heads * key_len * 2 * 2; // K and V, f16
    if quant_kv {
        kv_bytes = kv_bytes * 17 / 32; // q8_0
    }
    let budget = hw.vram_mib.saturating_sub(hw.reserve_mib) * MIB;
    let kv_on_gpu = kv_bytes <= budget / 4;
    let p = Problem {
        gain: groups
            .iter()
            .map(|g| g.read / 1e6 * (1.0 / hw.cpu_gbps - 1.0 / hw.gpu_gbps))
            .collect(),
        weight: groups.iter().map(|g| g.bytes).collect(),
        capacity: budget - if kv_on_gpu { kv_bytes } else { 0 },
        switch: hw.switch_ms,
    };
    // The three solvers are independent, so they run at the same time.
    let answers = std::thread::scope(|s| {
        let exact = s.spawn(|| sbm::exact(&p));
        let greedy = s.spawn(|| sbm::greedy(&p));
        // At least 4 restarts even on small CPUs, so quality does not depend on it.
        let sbm = sbm::sbm(&p, hw.threads.clamp(4, 16), 2000);
        let exact = exact.join().expect("exact solver");
        [("exact", exact), ("greedy", greedy.join().expect("greedy solver")), ("sbm", sbm)]
    });
    let scores = answers.iter().map(|(n, x)| (*n, p.cost(x))).collect();
    let (solver, x) = answers
        .into_iter()
        .min_by(|a, b| p.cost(&a.1).total_cmp(&p.cost(&b.1)))
        .expect("three answers");

    let gpu_bytes: u64 = groups.iter().zip(&x).filter(|g| *g.1).map(|g| g.0.bytes).sum();
    let total: u64 = m.tensors.iter().map(|t| t.bytes).sum();
    let cpu_bytes = total - gpu_bytes;
    let on_cpu: Vec<&str> = groups
        .iter()
        .zip(&x)
        .filter(|g| !*g.1)
        .flat_map(|g| g.0.tensors.iter().map(String::as_str))
        .collect();

    let mut args = vec!["-c".into(), ctx.to_string(), "-t".into(), hw.threads.to_string()];
    if gpu_bytes == 0 {
        args.extend(["-ngl".into(), "0".into()]);
    } else {
        args.extend(["-fit", "off", "-ngl", "999"].map(String::from));
        if !on_cpu.is_empty() {
            args.extend(["-ot".into(), overrides(&on_cpu)]);
        }
        if !kv_on_gpu {
            args.push("-nkvo".into());
        }
    }
    if quant_kv {
        args.extend(["-fa", "on", "-ctk", "q8_0", "-ctv", "q8_0"].map(String::from));
    }

    let cpu_ms: f64 = groups.iter().map(|g| g.read / 1e6 / hw.cpu_gbps).sum();
    let saved: f64 = p.gain.iter().zip(&x).filter(|g| *g.1).map(|g| g.0).sum();
    let cuts = x.windows(2).filter(|w| w[0] != w[1]).count() as f64;
    let ram_need = cpu_bytes + if gpu_bytes > 0 && kv_on_gpu { 0 } else { kv_bytes };
    Plan {
        args,
        gpu_bytes,
        cpu_bytes,
        kv_bytes,
        kv_on_gpu: gpu_bytes > 0 && kv_on_gpu,
        ctx,
        moe: m.get("expert_count") > 0,
        solver,
        est_ms: (cpu_ms, cpu_ms - saved + cuts * hw.switch_ms),
        scores,
        fits: ram_need <= hw.ram_mib * MIB,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::Tensor;

    fn model() -> Model {
        let mut m = Model { arch: "toy".into(), ..Default::default() };
        for (k, v) in [("block_count", 4), ("expert_count", 64), ("expert_used_count", 4),
            ("attention.head_count", 8), ("embedding_length", 512)] {
            m.meta.insert(format!("toy.{k}"), v);
        }
        for l in 0..4 {
            for (n, mib) in [("attn_q.weight", 50), ("ffn_up_exps.weight", 800)] {
                m.tensors.push(Tensor { name: format!("blk.{l}.{n}"), bytes: mib * MIB });
            }
        }
        m
    }

    fn machine() -> Machine {
        Machine { vram_mib: 700, reserve_mib: 100, ram_mib: 16000, cpu_gbps: 40.0,
            gpu_gbps: 400.0, switch_ms: 0.01, threads: 4 }
    }

    #[test]
    fn experts_stay_on_cpu_and_dense_goes_to_gpu() {
        let p = make(&model(), &machine(), 1024, false);
        assert_eq!(p.gpu_bytes, 200 * MIB);
        let ot = &p.args[p.args.iter().position(|a| a == "-ot").unwrap() + 1];
        assert_eq!(ot, "^blk\\.(0|1|2|3)\\.ffn_up_exps\\.weight$=CPU");
        assert!(p.est_ms.1 < p.est_ms.0 && p.fits);
    }

    #[test]
    fn slow_gpu_means_cpu_only() {
        let hw = Machine { gpu_gbps: 14.0, ..machine() };
        let p = make(&model(), &hw, 1024, false);
        assert_eq!(p.gpu_bytes, 0);
        assert!(p.args.windows(2).any(|w| w == ["-ngl", "0"]));
    }
}
