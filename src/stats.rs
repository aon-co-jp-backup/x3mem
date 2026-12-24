//! Parsing of the kernel's memory reports.

use std::fs;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct MemInfo {
    pub total_kb: u64,
    pub available_kb: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Swap {
    pub name: String,
    pub size_kb: u64,
    pub used_kb: u64,
    pub priority: i32,
}

/// Fields of `/sys/block/zramN/mm_stat` that x3mem uses (bytes).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ZramStat {
    pub original: u64,
    pub compressed: u64,
    pub used_total: u64,
    pub limit: u64,
}

impl ZramStat {
    pub fn add(&self, other: &Self) -> Self {
        Self {
            original: self.original + other.original,
            compressed: self.compressed + other.compressed,
            used_total: self.used_total + other.used_total,
            limit: self.limit + other.limit,
        }
    }

    /// Real compression ratio including allocator overhead.
    /// `None` until enough data (16 MiB) has been stored to be meaningful.
    pub fn ratio(&self) -> Option<f64> {
        (self.original >= 16 << 20 && self.used_total > 0)
            .then(|| self.original as f64 / self.used_total as f64)
    }
}

pub fn parse_meminfo(text: &str) -> MemInfo {
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    MemInfo {
        total_kb: field("MemTotal:"),
        available_kb: field("MemAvailable:"),
    }
}

pub fn parse_swaps(text: &str) -> Vec<Swap> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            Some(Swap {
                name: f.first()?.to_string(),
                size_kb: f.get(2)?.parse().ok()?,
                used_kb: f.get(3)?.parse().ok()?,
                priority: f.get(4)?.parse().ok()?,
            })
        })
        .collect()
}

pub fn parse_mm_stat(text: &str) -> Option<ZramStat> {
    let f: Vec<u64> = text
        .split_whitespace()
        .map_while(|v| v.parse().ok())
        .collect();
    Some(ZramStat {
        original: *f.first()?,
        compressed: *f.get(1)?,
        used_total: *f.get(2)?,
        limit: *f.get(3)?,
    })
}

pub fn meminfo() -> std::io::Result<MemInfo> {
    Ok(parse_meminfo(&fs::read_to_string("/proc/meminfo")?))
}

pub fn swaps() -> std::io::Result<Vec<Swap>> {
    Ok(parse_swaps(&fs::read_to_string("/proc/swaps")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo() {
        let m = parse_meminfo("MemTotal:  1742848 kB\nMemFree: 1 kB\nMemAvailable: 417792 kB\n");
        assert_eq!(m.total_kb, 1_742_848);
        assert_eq!(m.available_kb, 417_792);
    }

    #[test]
    fn swaps() {
        let s = parse_swaps(
            "Filename\tType\tSize\tUsed\tPriority\n/dev/zram0 partition 100 40 100\n/s file 2097148 2097128 -2\n",
        );
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].name, "/dev/zram0");
        assert_eq!(s[1].priority, -2);
    }

    #[test]
    fn mm_stat_ratio() {
        let s = parse_mm_stat("104857600 30000000 34952533 0 0 0 0 0 0").unwrap();
        assert!((s.ratio().unwrap() - 3.0).abs() < 0.001);
        assert_eq!(parse_mm_stat("4096 100 4096 0").unwrap().ratio(), None);
        assert!(parse_mm_stat("").is_none());
    }
}
