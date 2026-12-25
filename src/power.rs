//! GPU power monitoring and power limits, shared by every tool in this family.
//!
//! Power limits are the one setting where two programs can fight over the same
//! card, so all changes go through [`set_limit`]: a per-GPU file lock (held as
//! long as the returned [`Guard`] lives) plus a journal of the original limit.
//! If a process dies without restoring (crash, Ctrl+C), the next [`recover`]
//! puts the old limit back.
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub enum Backend {
    /// `nvidia-smi` index.
    Nvidia(u32),
    /// Linux hwmon directory of an AMD or Intel card.
    Hwmon(PathBuf),
}

#[derive(Debug, Clone, PartialEq)]
pub struct PowerGpu {
    /// Stable within one boot: `nvidia0`, `card1`.
    pub id: String,
    pub name: String,
    pub backend: Backend,
    /// Watts. `None` when the driver does not report it.
    pub draw: Option<f64>,
    pub limit: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// Degrees Celsius.
    pub temp: Option<f64>,
}

pub fn parse_nvidia(csv: &str) -> Vec<PowerGpu> {
    csv.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split(',').map(str::trim).collect();
            if f.len() != 7 {
                return None;
            }
            let index: u32 = f[0].parse().ok()?;
            let watts = |s: &str| s.parse::<f64>().ok();
            Some(PowerGpu {
                id: format!("nvidia{index}"),
                name: f[1].to_string(),
                backend: Backend::Nvidia(index),
                draw: watts(f[2]),
                limit: watts(f[3]),
                min: watts(f[4]),
                max: watts(f[5]),
                temp: watts(f[6]).filter(|t| *t > 0.0), // 0 means not reported (GT 730)
            })
        })
        .collect()
}

fn microwatts(dir: &Path, file: &str) -> Option<f64> {
    let text = fs::read_to_string(dir.join(file)).ok()?;
    Some(text.trim().parse::<f64>().ok()? / 1e6)
}

/// AMD and Intel cards under `/sys/class/drm` (pass another root in tests).
pub fn hwmon_gpus(drm: &Path) -> Vec<PowerGpu> {
    let mut found = Vec::new();
    let Ok(cards) = fs::read_dir(drm) else { return found };
    for card in cards.flatten() {
        let id = card.file_name().to_string_lossy().into_owned();
        // `card0`, not the connector entries such as `card0-HDMI-A-1`.
        if !id.strip_prefix("card").is_some_and(|n| n.parse::<u32>().is_ok()) {
            continue;
        }
        let device = card.path().join("device");
        let vendor = fs::read_to_string(device.join("vendor")).unwrap_or_default();
        let name = match vendor.trim() {
            "0x1002" => "AMD",
            "0x8086" => "Intel",
            _ => continue, // NVIDIA is handled by nvidia-smi
        };
        let Ok(mons) = fs::read_dir(device.join("hwmon")) else { continue };
        for mon in mons.flatten() {
            let dir = mon.path();
            let limit = microwatts(&dir, "power1_cap").or_else(|| microwatts(&dir, "power1_max"));
            let draw = microwatts(&dir, "power1_average").or_else(|| microwatts(&dir, "power1_input"));
            if limit.is_none() && draw.is_none() {
                continue;
            }
            found.push(PowerGpu {
                id: id.clone(),
                name: format!("{name} {id}"),
                draw,
                limit,
                min: microwatts(&dir, "power1_cap_min"),
                max: microwatts(&dir, "power1_cap_max").or_else(|| microwatts(&dir, "power1_rated_max")),
                temp: fs::read_to_string(dir.join("temp1_input"))
                    .ok()
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .map(|v| v / 1000.0),
                backend: Backend::Hwmon(dir),
            });
            break;
        }
    }
    found.sort_by(|a, b| a.id.len().cmp(&b.id.len()).then(a.id.cmp(&b.id)));
    found
}

/// Every card whose power this machine can report. Windows: NVIDIA only.
pub fn list() -> Vec<PowerGpu> {
    let query = "--query-gpu=index,name,power.draw,power.limit,power.min_limit,power.max_limit,temperature.gpu";
    let mut gpus = Command::new("nvidia-smi")
        .args([query, "--format=csv,noheader,nounits"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_nvidia(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();
    if cfg!(target_os = "linux") {
        gpus.extend(hwmon_gpus(Path::new("/sys/class/drm")));
    }
    gpus
}

fn write_limit(backend: &Backend, watts: f64) -> Result<(), String> {
    match backend {
        Backend::Nvidia(i) => {
            let out = Command::new("nvidia-smi")
                .args(["-i", &i.to_string(), "-pl", &format!("{watts:.2}")])
                .output()
                .map_err(|e| format!("nvidia-smi: {e}"))?;
            if out.status.success() {
                Ok(())
            } else {
                let why = String::from_utf8_lossy(&out.stdout);
                Err(format!("nvidia-smi refused (administrator/root needed?): {}", why.trim()))
            }
        }
        Backend::Hwmon(dir) => {
            let file = ["power1_cap", "power1_max"]
                .map(|f| dir.join(f))
                .into_iter()
                .find(|p| p.exists())
                .ok_or("this driver has no power limit file")?;
            fs::write(&file, format!("{}", (watts * 1e6).round() as u64))
                .map_err(|e| format!("{}: {e} (root needed?)", file.display()))
        }
    }
}

/// One directory for every user and every tool, so the locks really exclude.
pub fn state_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
    } else {
        PathBuf::from("/tmp")
    };
    base.join("open-gpu-power")
}

pub(crate) fn lock(dir: &Path, id: &str) -> Result<File, String> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(format!("{id}.lock"));
    // Locking works on a read-only handle, so a file made by another user is fine.
    let file = File::open(&path)
        .or_else(|_| {
            // Windows refuses to lock an append-only handle, so ask for read too.
            OpenOptions::new().read(true).create(true).append(true).open(&path)
        })
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err(format!("{id}: another program is controlling this device's power"))
        }
        Err(TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
    }
}

type Writer<'a> = &'a dyn Fn(&Backend, f64) -> Result<(), String>;

pub(crate) fn journal(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.journal"))
}

/// Undo a change left by a dead process. Call only while holding the lock.
fn restore_stale(dir: &Path, gpu: &PowerGpu, write: Writer) -> Result<Option<f64>, String> {
    let path = journal(dir, &gpu.id);
    let Ok(text) = fs::read_to_string(&path) else { return Ok(None) };
    let mut values = text.split_whitespace().filter_map(|v| v.parse::<f64>().ok());
    let mut restored = None;
    if let (Some(original), Some(ours)) = (values.next(), values.next()) {
        // Someone changed it since: theirs wins.
        if gpu.limit.is_some_and(|now| (now - ours).abs() < 1.0) {
            write(&gpu.backend, original)?;
            restored = Some(original);
        }
    }
    fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(restored)
}

/// Holds the GPU's lock; dropping it restores the original limit unless kept.
pub struct Guard {
    _lock: File,
    dir: PathBuf,
    id: String,
    backend: Backend,
    original: f64,
    write: fn(&Backend, f64) -> Result<(), String>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        match (self.write)(&self.backend, self.original) {
            Ok(()) => {
                let _ = fs::remove_file(journal(&self.dir, &self.id));
            }
            // The journal stays, so a later run can try again.
            Err(e) => eprintln!("warning: {}: power limit not restored: {e}", self.id),
        }
    }
}

fn set_limit_in(
    dir: &Path,
    gpu: &PowerGpu,
    watts: f64,
    write: fn(&Backend, f64) -> Result<(), String>,
) -> Result<Guard, String> {
    if !watts.is_finite() || watts <= 0.0 {
        return Err(format!("{}: invalid power limit {watts}", gpu.id));
    }
    if gpu.min.is_some_and(|m| watts < m) || gpu.max.is_some_and(|m| watts > m) {
        let show = |v: Option<f64>| v.map_or("?".into(), |v| format!("{v:.0}"));
        return Err(format!(
            "{}: {watts:.0} W is outside the allowed {}..{} W",
            gpu.id,
            show(gpu.min),
            show(gpu.max)
        ));
    }
    let lock = lock(dir, &gpu.id)?;
    let original = restore_stale(dir, gpu, &write)?
        .or(gpu.limit)
        .ok_or_else(|| format!("{}: the driver reports no power limit", gpu.id))?;
    let path = journal(dir, &gpu.id);
    fs::write(&path, format!("{original} {watts}")).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Err(e) = write(&gpu.backend, watts) {
        let _ = fs::remove_file(&path);
        return Err(format!("{}: {e}", gpu.id));
    }
    Ok(Guard {
        _lock: lock,
        dir: dir.to_path_buf(),
        id: gpu.id.clone(),
        backend: gpu.backend.clone(),
        original,
        write,
    })
}

/// Set a limit for as long as the guard lives.
pub fn set_limit(gpu: &PowerGpu, watts: f64) -> Result<Guard, String> {
    set_limit_in(&state_dir(), gpu, watts, write_limit)
}

/// Restore limits left behind by crashed runs. Cards in use are left alone.
pub fn recover(gpus: &[PowerGpu]) -> Vec<String> {
    let dir = state_dir();
    let mut report = Vec::new();
    for gpu in gpus {
        if !journal(&dir, &gpu.id).exists() {
            continue;
        }
        let Ok(_held) = lock(&dir, &gpu.id) else { continue };
        match restore_stale(&dir, gpu, &write_limit) {
            Ok(Some(w)) => report.push(format!("{}: restored {w:.0} W left by an earlier run", gpu.id)),
            Ok(None) => {}
            Err(e) => report.push(format!("{}: could not restore: {e}", gpu.id)),
        }
    }
    report
}

pub fn describe(gpu: &PowerGpu) -> String {
    let w = |v: Option<f64>| v.map_or("n/a".into(), |v| format!("{v:.1}"));
    format!(
        "{:<9} {}: draw {} W, limit {} W (allowed {}..{}), temperature {} C",
        gpu.id,
        gpu.name,
        w(gpu.draw),
        w(gpu.limit),
        w(gpu.min),
        w(gpu.max),
        w(gpu.temp),
    )
}

/// Power limit a temperature guard should apply next: 10% lower while the
/// device is at or above `max_temp`, 5% back toward `original` once it is
/// 5 degrees below. Never leaves `min..=original`.
pub fn next_limit(temp: f64, max_temp: f64, current: f64, min: f64, original: f64) -> f64 {
    let floor = min.min(original);
    if temp >= max_temp {
        (current * 0.90).clamp(floor, original)
    } else if temp <= max_temp - 5.0 {
        (current * 1.05).clamp(floor, original)
    } else {
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("power-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn gpu(limit: f64) -> PowerGpu {
        PowerGpu {
            id: "nvidia0".into(),
            name: "test".into(),
            backend: Backend::Nvidia(0),
            draw: None,
            limit: Some(limit),
            min: Some(100.0),
            max: Some(300.0),
            temp: None,
        }
    }

    fn ok(_: &Backend, _: f64) -> Result<(), String> {
        Ok(())
    }

    #[test]
    fn parses_twelve_cards_and_missing_values() {
        let mut csv: String = (0..11)
            .map(|i| format!("{i}, RTX {i}, 120.5, 250.00, 100.00, 300.00, 55\n"))
            .collect();
        csv.push_str("11, GT 730, [N/A], [N/A], [N/A], [N/A], [N/A]\n");
        let gpus = parse_nvidia(&csv);
        assert_eq!(gpus.len(), 12);
        assert_eq!(gpus[3].limit, Some(250.0));
        assert_eq!(gpus[11].limit, None);
    }

    #[test]
    fn second_controller_is_refused_until_the_first_ends() {
        let dir = temp("lock");
        let first = set_limit_in(&dir, &gpu(250.0), 200.0, ok).unwrap();
        assert!(set_limit_in(&dir, &gpu(200.0), 150.0, ok).is_err());
        drop(first);
        assert!(!journal(&dir, "nvidia0").exists());
        assert!(set_limit_in(&dir, &gpu(250.0), 150.0, ok).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crashed_run_keeps_the_true_original() {
        let dir = temp("stale");
        fs::create_dir_all(&dir).unwrap();
        fs::write(journal(&dir, "nvidia0"), "250 180").unwrap();
        let guard = set_limit_in(&dir, &gpu(180.0), 150.0, ok).unwrap();
        assert_eq!(guard.original, 250.0);
        drop(guard);
        // Changed by someone else since the crash: not overwritten.
        fs::write(journal(&dir, "nvidia0"), "250 180").unwrap();
        assert_eq!(restore_stale(&dir, &gpu(220.0), &ok), Ok(None));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn out_of_range_is_refused() {
        let dir = temp("range");
        assert!(set_limit_in(&dir, &gpu(250.0), 50.0, ok).is_err());
        assert!(set_limit_in(&dir, &gpu(250.0), 400.0, ok).is_err());
        assert!(set_limit_in(&dir, &gpu(250.0), f64::NAN, ok).is_err());
    }

    #[test]
    fn guard_stays_inside_bounds() {
        assert_eq!(next_limit(90.0, 80.0, 200.0, 100.0, 200.0), 180.0);
        assert_eq!(next_limit(90.0, 80.0, 105.0, 100.0, 200.0), 100.0);
        assert_eq!(next_limit(77.0, 80.0, 150.0, 100.0, 200.0), 150.0);
        assert_eq!(next_limit(60.0, 80.0, 199.0, 100.0, 200.0), 200.0);
    }
}
