//! `x3mem doctor`: tells whether x3mem can work on this device. Read-only.

use crate::{stats, system};
use std::path::Path;

struct Facts {
    root: bool,
    zram: bool,
    container: Option<String>,
}

/// Returns the reasons x3mem cannot run here. Empty means it can.
fn blockers(f: &Facts) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(name) = &f.container {
        out.push(format!(
            "running inside a container ({name}): swap belongs to the host / コンテナ内のため不可"
        ));
    }
    if !f.zram {
        out.push("the kernel has no zram / カーネルに zram がありません".into());
    }
    if !f.root {
        out.push("not running as root / root 権限がありません".into());
    }
    out
}

fn is_root() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2).map(|u| u == "0"))
        })
        .unwrap_or(false)
}

pub fn run() -> Result<(), String> {
    let facts = Facts {
        root: is_root(),
        // The module may be built but not loaded yet.
        zram: Path::new("/sys/class/zram-control").exists()
            || Path::new("/sys/block/zram0").exists()
            || system::run("modprobe", &["-n", "zram"]).is_ok(),
        container: system::container(),
    };
    let yes = |b: bool| if b { "yes" } else { "no" };
    println!("Android            {}", yes(system::android()));
    println!("root               {}", yes(facts.root));
    println!("zram               {}", yes(facts.zram));
    println!(
        "container          {}",
        facts.container.as_deref().unwrap_or("no")
    );
    if let Ok(m) = stats::meminfo() {
        println!(
            "RAM                {} MB total, {} MB available",
            m.total_kb / 1024,
            m.available_kb / 1024
        );
    }
    if let Ok(swaps) = stats::swaps() {
        for s in swaps {
            println!(
                "swap               {} {} MB (priority {})",
                s.name,
                s.size_kb / 1024,
                s.priority
            );
        }
    }
    let gpu = Path::new("/dev/dri").exists() || Path::new("/dev/nvidia0").exists();
    println!("GPU device         {}", yes(gpu));

    let problems = blockers(&facts);
    if problems.is_empty() {
        println!("\nx3mem can run here. / この環境で使えます。");
    } else {
        println!("\nx3mem cannot run here. / この環境では使えません。");
        for p in problems {
            println!("  - {p}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_lists_every_blocker() {
        let good = Facts {
            root: true,
            zram: true,
            container: None,
        };
        assert!(blockers(&good).is_empty());
        let bad = Facts {
            root: false,
            zram: false,
            container: Some("lxc".into()),
        };
        assert_eq!(blockers(&bad).len(), 3);
    }
}
