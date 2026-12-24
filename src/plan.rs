//! Sizing rules.

/// Priority of the x3mem swap device; higher than any disk swap.
pub const PRIORITY: i32 = 100;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    /// Advertised memory as a multiple of physical RAM.
    pub multiplier: f64,
    /// Upper bound of RAM the compressed data may occupy, in percent.
    pub limit_percent: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            multiplier: 3.0,
            limit_percent: 50,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plan {
    pub ram_kb: u64,
    pub disksize_kb: u64,
    pub mem_limit_kb: u64,
}

impl Plan {
    pub fn new(ram_kb: u64, o: Options) -> Result<Plan, String> {
        if !(1.5..=4.0).contains(&o.multiplier) {
            return Err("--multiplier must be between 1.5 and 4".into());
        }
        if !(10..=75).contains(&o.limit_percent) {
            return Err("--limit-percent must be between 10 and 75".into());
        }
        Ok(Plan {
            ram_kb,
            disksize_kb: (ram_kb as f64 * (o.multiplier - 1.0)) as u64,
            mem_limit_kb: ram_kb * o.limit_percent / 100,
        })
    }

    /// RAM + virtual RAM, the figure smartphones advertise.
    pub fn nominal_kb(&self) -> u64 {
        self.ram_kb + self.disksize_kb
    }

    /// How much data fits in practice at a given compression ratio
    /// (disk swap not counted).
    pub fn effective_kb(&self, ratio: f64) -> u64 {
        if ratio <= 1.0 {
            return self.ram_kb;
        }
        let stored = (self.disksize_kb as f64).min(self.mem_limit_kb as f64 * ratio);
        self.ram_kb + (stored * (1.0 - 1.0 / ratio)) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_times_nominal() {
        let p = Plan::new(1000, Options::default()).unwrap();
        assert_eq!(p.disksize_kb, 2000);
        assert_eq!(p.mem_limit_kb, 500);
        assert_eq!(p.nominal_kb(), 3000);
    }

    #[test]
    fn effective_is_limited_by_ratio_and_mem_limit() {
        let p = Plan::new(1000, Options::default()).unwrap();
        assert_eq!(p.effective_kb(1.0), 1000);
        assert_eq!(p.effective_kb(2.0), 1500);
        assert_eq!(p.effective_kb(4.0), 2500);
    }

    #[test]
    fn rejects_unsafe_values() {
        let bad = |m, l| {
            Plan::new(1000, Options { multiplier: m, limit_percent: l }).is_err()
        };
        assert!(bad(10.0, 50));
        assert!(bad(3.0, 100));
        assert!(bad(f64::NAN, 50));
    }
}
