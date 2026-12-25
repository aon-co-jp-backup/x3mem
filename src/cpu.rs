//! CPU temperature, power and power capping.
//!
//! Linux: temperature from hwmon (k10temp, coretemp, zenpower), power from
//! RAPL, cap through the RAPL limit or else cpufreq's maximum frequency.
//! Windows: cap through the power plan's maximum processor state. Windows has
//! no driverless CPU temperature or power reading, so both stay unknown.
//!
//! Capping shares the per-device lock and journal of [`crate::power`].

use crate::power;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const ID: &str = "cpu";

#[derive(Debug, Default)]
pub struct CpuStatus {
    /// Degrees Celsius, hottest sensor.
    pub temp: Option<f64>,
    /// Watts over all packages.
    pub draw: Option<f64>,
}

fn number(path: &Path) -> Option<f64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .map(|r| r.filter_map(|e| Some(e.ok()?.path())).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn temperature_in(hwmon: &Path) -> Option<f64> {
    entries(hwmon)
        .iter()
        .filter(|d| {
            fs::read_to_string(d.join("name"))
                .is_ok_and(|n| matches!(n.trim(), "k10temp" | "coretemp" | "zenpower"))
        })
        .flat_map(|d| entries(d))
        .filter(|f| {
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.starts_with("temp") && name.ends_with("_input")
        })
        .filter_map(|f| number(&f))
        .map(|v| v / 1000.0)
        .reduce(f64::max)
}

/// Package domains only (`intel-rapl:0`), not their sub-domains (`:0:0`).
fn packages(powercap: &Path) -> Vec<PathBuf> {
    entries(powercap)
        .into_iter()
        .filter(|d| {
            let name = d.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.matches(':').count() == 1
                && fs::read_to_string(d.join("name"))
                    .is_ok_and(|n| n.trim().starts_with("package"))
        })
        .collect()
}

fn energy(domains: &[PathBuf]) -> Option<Vec<f64>> {
    domains.iter().map(|d| number(&d.join("energy_uj"))).collect()
}

/// Reads temperature and, where RAPL is readable (usually root), power.
pub fn status() -> CpuStatus {
    let domains = packages(Path::new("/sys/class/powercap"));
    let start = Instant::now();
    let before = energy(&domains).filter(|v| !v.is_empty());
    let draw = before.and_then(|before| {
        std::thread::sleep(Duration::from_millis(200));
        let after = energy(&domains)?;
        let secs = start.elapsed().as_secs_f64();
        // A negative difference means the counter wrapped: report unknown.
        before
            .iter()
            .zip(&after)
            .try_fold(0.0, |sum, (a, b)| (b >= a).then(|| sum + (b - a) / 1e6 / secs))
    });
    CpuStatus {
        temp: temperature_in(Path::new("/sys/class/hwmon")),
        draw,
    }
}

/// One adjustable value, in percent of its own starting point.
trait Knob {
    fn read(&self) -> Result<u64, String>;
    fn write(&self, value: u64) -> Result<(), String>;
    /// Value that gives `percent` of full power.
    fn scaled(&self, percent: u8) -> Result<u64, String>;
}

/// A sysfs file; `full` is the file holding the 100% value.
#[cfg_attr(windows, allow(dead_code))]
struct SysFile {
    file: PathBuf,
    full: PathBuf,
}

impl Knob for SysFile {
    fn read(&self) -> Result<u64, String> {
        number(&self.file)
            .map(|v| v as u64)
            .ok_or_else(|| format!("cannot read {}", self.file.display()))
    }
    fn write(&self, value: u64) -> Result<(), String> {
        fs::write(&self.file, value.to_string())
            .map_err(|e| format!("cannot write {} (run as root?): {e}", self.file.display()))
    }
    fn scaled(&self, percent: u8) -> Result<u64, String> {
        let full = number(&self.full)
            .ok_or_else(|| format!("cannot read {}", self.full.display()))?;
        Ok((full * f64::from(percent) / 100.0) as u64)
    }
}

/// Maximum processor state of the active Windows power plan (AC).
#[cfg(windows)]
struct PowerPlan;

#[cfg(windows)]
fn powercfg(args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("powercfg")
        .args(args)
        .output()
        .map_err(|e| format!("powercfg: {e}"))?;
    if !out.status.success() {
        return Err(format!("powercfg failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The last two hex values of `powercfg /query` are the AC and DC settings,
/// whatever the display language.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_ac_setting(text: &str) -> Option<u64> {
    let values: Vec<u64> = text
        .split_whitespace()
        .filter_map(|w| u64::from_str_radix(w.strip_prefix("0x")?, 16).ok())
        .collect();
    values.len().checked_sub(2).map(|i| values[i])
}

#[cfg(windows)]
impl Knob for PowerPlan {
    fn read(&self) -> Result<u64, String> {
        let text = powercfg(&["/query", "SCHEME_CURRENT", "SUB_PROCESSOR", "PROCTHROTTLEMAX"])?;
        parse_ac_setting(&text).ok_or_else(|| "cannot read the processor limit".into())
    }
    fn write(&self, value: u64) -> Result<(), String> {
        let v = value.to_string();
        powercfg(&["/setacvalueindex", "SCHEME_CURRENT", "SUB_PROCESSOR", "PROCTHROTTLEMAX", &v])?;
        powercfg(&["/setactive", "SCHEME_CURRENT"]).map(drop)
    }
    fn scaled(&self, percent: u8) -> Result<u64, String> {
        Ok(u64::from(percent))
    }
}

#[cfg(windows)]
fn knobs() -> Vec<Box<dyn Knob>> {
    vec![Box::new(PowerPlan)]
}

#[cfg(not(windows))]
fn knobs() -> Vec<Box<dyn Knob>> {
    let rapl: Vec<Box<dyn Knob>> = packages(Path::new("/sys/class/powercap"))
        .into_iter()
        .filter(|d| d.join("constraint_0_max_power_uw").exists())
        .map(|d| {
            Box::new(SysFile {
                file: d.join("constraint_0_power_limit_uw"),
                full: d.join("constraint_0_max_power_uw"),
            }) as Box<dyn Knob>
        })
        .collect();
    if !rapl.is_empty() {
        return rapl;
    }
    entries(Path::new("/sys/devices/system/cpu"))
        .into_iter()
        .map(|d| d.join("cpufreq"))
        .filter(|d| d.join("scaling_max_freq").exists())
        .map(|d| {
            Box::new(SysFile {
                file: d.join("scaling_max_freq"),
                full: d.join("cpuinfo_max_freq"),
            }) as Box<dyn Knob>
        })
        .collect()
}

fn values(text: &str) -> Vec<u64> {
    text.split(',').filter_map(|v| v.trim().parse().ok()).collect()
}

fn joined(v: &[u64]) -> String {
    v.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
}

/// Holds the CPU lock; dropping it restores the previous settings.
pub struct CpuGuard {
    _lock: File,
    dir: PathBuf,
    knobs: Vec<Box<dyn Knob>>,
    original: Vec<u64>,
}

impl CpuGuard {
    /// Caps to `percent` (20..=100) of full power, never above the value
    /// that was set before this guard.
    pub fn set(&self, percent: u8) -> Result<(), String> {
        let percent = percent.clamp(20, 100);
        let wanted = self
            .knobs
            .iter()
            .zip(&self.original)
            .map(|(k, &o)| Ok(k.scaled(percent)?.min(o)))
            .collect::<Result<Vec<u64>, String>>()?;
        // Journal first, so a crash during the writes can be recovered.
        let record = format!("{}\n{}", joined(&self.original), joined(&wanted));
        fs::write(power::journal(&self.dir, ID), record).map_err(|e| format!("journal: {e}"))?;
        self.knobs.iter().zip(&wanted).try_for_each(|(k, &v)| k.write(v))
    }
}

impl Drop for CpuGuard {
    fn drop(&mut self) {
        let restored = self
            .knobs
            .iter()
            .zip(&self.original)
            .filter(|(k, &o)| k.write(o).is_err())
            .count();
        // Keep the journal if anything failed, so `recover` can retry.
        if restored == 0 {
            let _ = fs::remove_file(power::journal(&self.dir, ID));
        }
    }
}

/// Undoes a cap left by a killed process, only where our value is still set.
fn restore_stale(dir: &Path, knobs: &[Box<dyn Knob>]) -> Result<bool, String> {
    let path = power::journal(dir, ID);
    let Ok(record) = fs::read_to_string(&path) else {
        return Ok(false);
    };
    let (original, ours) = record.split_once('\n').unwrap_or_default();
    let (original, ours) = (values(original), values(ours));
    let mut restored = false;
    if original.len() == knobs.len() && ours.len() == knobs.len() {
        for ((knob, &original), &ours) in knobs.iter().zip(&original).zip(&ours) {
            if knob.read()? == ours && original != ours {
                knob.write(original)?;
                restored = true;
            }
        }
    }
    fs::remove_file(&path).map_err(|e| format!("journal: {e}"))?;
    Ok(restored)
}

fn guard_in(dir: &Path, knobs: Vec<Box<dyn Knob>>) -> Result<CpuGuard, String> {
    if knobs.is_empty() {
        return Err("this system offers no way to cap the CPU".into());
    }
    let lock = power::lock(dir, ID)?;
    restore_stale(dir, &knobs)?;
    let original = knobs.iter().map(|k| k.read()).collect::<Result<_, _>>()?;
    Ok(CpuGuard {
        _lock: lock,
        dir: dir.to_path_buf(),
        knobs,
        original,
    })
}

/// Takes control of the CPU cap. Fails while another program holds it.
pub fn guard() -> Result<CpuGuard, String> {
    guard_in(&power::state_dir(), knobs())
}

/// Restores a cap left behind by a killed process.
pub fn recover() -> Result<bool, String> {
    let dir = power::state_dir();
    let _lock = power::lock(&dir, ID)?;
    restore_stale(&dir, &knobs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("x3mem-cpu-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn knob(dir: &Path) -> Vec<Box<dyn Knob>> {
        vec![Box::new(SysFile {
            file: dir.join("limit"),
            full: dir.join("max"),
        })]
    }

    #[test]
    fn caps_restores_and_locks() {
        let dir = temp("cap");
        fs::write(dir.join("limit"), "90").unwrap();
        fs::write(dir.join("max"), "100").unwrap();
        let guard = guard_in(&dir, knob(&dir)).unwrap();
        assert!(guard_in(&dir, knob(&dir)).is_err());
        guard.set(50).unwrap();
        assert_eq!(number(&dir.join("limit")), Some(50.0));
        guard.set(100).unwrap();
        assert_eq!(number(&dir.join("limit")), Some(90.0));
        guard.set(60).unwrap();
        drop(guard);
        assert_eq!(number(&dir.join("limit")), Some(90.0));
    }

    #[test]
    fn recovers_only_our_own_value() {
        let dir = temp("stale");
        for (now, expected) in [("50", 90.0), ("70", 70.0)] {
            fs::write(dir.join("limit"), now).unwrap();
            fs::write(power::journal(&dir, ID), "90\n50").unwrap();
            restore_stale(&dir, &knob(&dir)).unwrap();
            assert_eq!(number(&dir.join("limit")), Some(expected));
        }
    }

    #[test]
    fn reads_the_hottest_cpu_sensor() {
        let dir = temp("hwmon");
        for (hw, name, value) in [("hwmon0", "nvme", "99000"), ("hwmon1", "k10temp", "61500")] {
            fs::create_dir_all(dir.join(hw)).unwrap();
            fs::write(dir.join(hw).join("name"), name).unwrap();
            fs::write(dir.join(hw).join("temp1_input"), value).unwrap();
        }
        assert_eq!(temperature_in(&dir), Some(61.5));
    }

    #[test]
    fn parses_powercfg_output() {
        let text = "Minimum: 0x00000000 Maximum: 0x00000064 AC: 0x00000063 DC: 0x00000050";
        assert_eq!(parse_ac_setting(text), Some(99));
    }
}
