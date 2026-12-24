//! Sizing and growth rules. Pure functions, no system access.
//!
//! zram is added in small chunks. No per-device `mem_limit` is set: hitting it
//! makes swap writes fail (the v1 bug). RAM use is instead bounded by only
//! advertising as much zram as the measured compression ratio justifies.

pub const PRIORITY: i32 = 100;
pub const SWAPPINESS_NORMAL: u32 = 100;
pub const SWAPPINESS_OVER_BUDGET: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    /// Upper bound for nominal memory (physical + zram) as a multiple of RAM.
    pub multiplier: f64,
    /// RAM that compressed pages may occupy, in percent of physical RAM.
    pub limit_percent: u64,
    /// Storage-backed swap file, in percent of physical RAM. 0 turns it off;
    /// 100 gives a file as large as RAM, roughly doubling usable memory.
    pub extend_percent: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            multiplier: 3.0,
            limit_percent: 40,
            extend_percent: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plan {
    pub options: Options,
    pub ram_kb: u64,
    pub max_disksize_kb: u64,
    pub budget_kb: u64,
    pub chunk_kb: u64,
    /// Size of the storage-backed swap file (0 = none).
    pub extend_kb: u64,
}

impl Plan {
    pub fn new(ram_kb: u64, options: Options) -> Result<Self, String> {
        if !(1.5..=4.0).contains(&options.multiplier) {
            return Err("--multiplier must be between 1.5 and 4".into());
        }
        if !(10..=75).contains(&options.limit_percent) {
            return Err("--limit-percent must be between 10 and 75".into());
        }
        if options.extend_percent > 200 {
            return Err("--extend-percent must be between 0 and 200".into());
        }
        let budget_kb = ram_kb * options.limit_percent / 100;
        Ok(Self {
            options,
            ram_kb,
            max_disksize_kb: (ram_kb as f64 * (options.multiplier - 1.0)) as u64,
            budget_kb,
            chunk_kb: (ram_kb / 4).min(budget_kb),
            extend_kb: ram_kb * options.extend_percent / 100,
        })
    }

    /// Total zram size justified by the measured ratio. Without a measurement
    /// the data is assumed to be incompressible.
    pub fn allowed_disksize_kb(&self, ratio: Option<f64>) -> u64 {
        let ratio = ratio.unwrap_or(1.0).max(1.0);
        ((self.budget_kb as f64 * ratio) as u64).min(self.max_disksize_kb)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Chunk {
    pub disksize_kb: u64,
    pub used_kb: u64,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Keep,
    Grow,
    /// Remove the (empty) chunk with this index.
    Remove(usize),
}

#[derive(Debug, PartialEq)]
pub struct Decision {
    pub action: Action,
    pub swappiness: u32,
}

/// Refuses to start on a machine that is likely to hang while doing so.
pub fn check_apply(ram_kb: u64, available_kb: u64, disk_swap: bool) -> Result<(), String> {
    if !disk_swap {
        return Err("no disk swap; add a swap file first (or use `apply --force`)".into());
    }
    if available_kb < ram_kb / 10 {
        return Err(format!(
            "only {} MiB of RAM available; stop something first (or use `apply --force`)",
            available_kb / 1024
        ));
    }
    Ok(())
}

/// Recompression costs CPU and temporary memory: skip it under memory pressure.
pub fn can_recompress(ram_kb: u64, available_kb: u64) -> bool {
    available_kb >= ram_kb / 10
}

/// One daemon tick. `mem_used_kb` is the RAM zram currently occupies.
pub fn decide(
    plan: &Plan,
    chunks: &[Chunk],
    ratio: Option<f64>,
    mem_used_kb: u64,
    available_kb: u64,
) -> Decision {
    let over = mem_used_kb >= plan.budget_kb;
    let swappiness = if over {
        SWAPPINESS_OVER_BUDGET
    } else {
        SWAPPINESS_NORMAL
    };
    let total: u64 = chunks.iter().map(|c| c.disksize_kb).sum();
    let used: u64 = chunks.iter().map(|c| c.used_kb).sum();
    let allowed = plan.allowed_disksize_kb(ratio);

    // The first chunk always stays; only empty chunks are cheap to remove.
    let spare = chunks
        .iter()
        .enumerate()
        .skip(1)
        .rev()
        .find(|(_, c)| c.used_kb == 0);
    let action = match spare {
        Some((i, _)) if over || total > allowed => Action::Remove(i),
        _ if !over
            && used * 10 >= total * 7
            && total + plan.chunk_kb <= allowed
            && available_kb > plan.ram_kb / 20 =>
        {
            Action::Grow
        }
        _ => Action::Keep,
    };
    Decision { action, swappiness }
}

#[cfg(test)]
mod tests {
    #[test]
    fn refuses_risky_apply_and_recompression() {
        assert!(super::check_apply(1000, 500, true).is_ok());
        assert!(super::check_apply(1000, 500, false).is_err());
        assert!(super::check_apply(1000, 99, true).is_err());
        assert!(super::can_recompress(1000, 100));
        assert!(!super::can_recompress(1000, 99));
    }

    use super::*;

    fn plan() -> Plan {
        Plan::new(1000, Options::default()).unwrap()
    }

    fn chunk(used_kb: u64) -> Chunk {
        Chunk {
            disksize_kb: 250,
            used_kb,
        }
    }

    #[test]
    fn sizes() {
        let p = plan();
        assert_eq!(
            (p.max_disksize_kb, p.budget_kb, p.chunk_kb),
            (2000, 400, 250)
        );
        assert_eq!(p.allowed_disksize_kb(None), 400);
        assert_eq!(p.allowed_disksize_kb(Some(3.0)), 1200);
        assert_eq!(p.allowed_disksize_kb(Some(9.0)), 2000);
    }

    #[test]
    fn grows_only_when_compression_justifies_it() {
        let p = plan();
        assert_eq!(
            decide(&p, &[chunk(200)], None, 150, 500).action,
            Action::Keep
        );
        assert_eq!(
            decide(&p, &[chunk(200)], Some(1.4), 150, 500).action,
            Action::Grow
        );
        // 1.4:1 allows 560, so a third chunk is refused.
        let two = [chunk(250), chunk(200)];
        assert_eq!(decide(&p, &two, Some(1.4), 300, 500).action, Action::Keep);
        assert_eq!(decide(&p, &two, Some(3.0), 150, 500).action, Action::Grow);
    }

    #[test]
    fn over_budget_backs_off_and_removes_only_empty_chunks() {
        let p = plan();
        let d = decide(&p, &[chunk(250), chunk(0)], Some(1.2), 450, 100);
        assert_eq!(
            d,
            Decision {
                action: Action::Remove(1),
                swappiness: SWAPPINESS_OVER_BUDGET
            }
        );
        let d = decide(&p, &[chunk(250), chunk(100)], Some(1.2), 450, 100);
        assert_eq!(d.action, Action::Keep);
    }

    #[test]
    fn rejects_unsafe_values() {
        for (multiplier, limit_percent) in [(10.0, 40), (f64::NAN, 40), (3.0, 100)] {
            assert!(Plan::new(
                1000,
                Options {
                    multiplier,
                    limit_percent,
                    extend_percent: 0
                }
            )
            .is_err());
        }
    }

    #[test]
    fn extension_is_a_share_of_ram() {
        let o = |extend_percent| Options {
            multiplier: 3.0,
            limit_percent: 40,
            extend_percent,
        };
        assert_eq!(Plan::new(1000, o(100)).unwrap().extend_kb, 1000);
        assert_eq!(Plan::new(1000, o(0)).unwrap().extend_kb, 0);
        assert!(Plan::new(1000, o(201)).is_err());
    }
}
