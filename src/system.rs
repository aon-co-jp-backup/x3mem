//! Changes to the running system: create, grow and remove zram swap devices,
//! and the optional storage-backed swap file.
//!
//! zram is added in small chunks and no `mem_limit` is set: a zram device that
//! hits its limit fails writes, and failed swap writes can hang the server.

use crate::plan::{self, Action, Chunk, Options, Plan, PRIORITY, SWAPPINESS_NORMAL};
use crate::stats::{self, ZramStat};
use std::{
    fs::{self, File, TryLockError},
    io,
    path::Path,
    process::Command,
    thread,
    time::Duration,
};

/// Android keeps device nodes under /dev/block, has no /run or /var/lib,
/// and /etc is read-only, so a few paths differ there.
pub fn android() -> bool {
    std::path::Path::new("/system/build.prop").exists()
}

fn zram_node(id: u32) -> String {
    if android() {
        format!("/dev/block/zram{id}")
    } else {
        format!("/dev/zram{id}")
    }
}

fn state_dir() -> &'static str {
    if android() {
        "/dev/x3mem"
    } else {
        "/run/x3mem"
    }
}

fn extension_dir() -> &'static str {
    if android() {
        "/data/adb/x3mem"
    } else {
        "/var/lib/x3mem"
    }
}

/// The only swap file x3mem ever creates or removes.
pub fn extension_path() -> &'static str {
    if android() {
        "/data/adb/x3mem/swapfile"
    } else {
        "/var/lib/x3mem/swapfile"
    }
}
const SWAPPINESS: &str = "/proc/sys/vm/swappiness";
const PAGE_CLUSTER: &str = "/proc/sys/vm/page-cluster";

/// The devices x3mem created and the settings it replaced.
/// Kept in /run so that it disappears on reboot, like the devices themselves.
#[derive(Debug, Clone, PartialEq)]
struct State {
    old_swappiness: String,
    old_page_cluster: String,
    options: Options,
    devices: Vec<String>,
    /// The storage-backed swap file, when one is active.
    extension: Option<String>,
}

impl State {
    fn encode(&self) -> String {
        let mut text = format!(
            "v2 {} {} {} {}\n",
            self.old_swappiness,
            self.old_page_cluster,
            self.options.multiplier,
            self.options.limit_percent
        );
        for dev in &self.devices {
            text.push_str(dev);
            text.push('\n');
        }
        if let Some(path) = &self.extension {
            text.push_str(&format!("file {path}\n"));
        }
        text
    }

    /// Also reads the v1 format (`<id> swappiness page-cluster`), so that V2
    /// can remove a device that V1 created.
    fn decode(text: &str) -> Option<State> {
        let mut lines = text.lines();
        let extension = text
            .lines()
            .find_map(|l| l.strip_prefix("file ").map(String::from));
        let mut f = lines.next()?.split_whitespace();
        let first = f.next()?;
        if first == "v2" {
            Some(State {
                old_swappiness: f.next()?.to_string(),
                old_page_cluster: f.next()?.to_string(),
                options: Options {
                    multiplier: f.next()?.parse().ok()?,
                    limit_percent: f.next()?.parse().ok()?,
                    ..Options::default()
                },
                devices: lines
                    .filter(|l| !l.is_empty() && !l.starts_with("file "))
                    .map(String::from)
                    .collect(),
                extension,
            })
        } else {
            let id: u32 = first.parse().ok()?;
            Some(State {
                old_swappiness: f.next()?.to_string(),
                old_page_cluster: f.next()?.to_string(),
                options: Options::default(),
                devices: vec![zram_node(id)],
                extension: None,
            })
        }
    }
}

fn state_file() -> String {
    format!("{}/state", state_dir())
}

fn state() -> Option<State> {
    State::decode(&fs::read_to_string(state_file()).ok()?)
}

fn save(state: &State) -> Result<(), String> {
    let tmp = format!("{}/state.tmp", state_dir());
    write(&tmp, &state.encode())?;
    fs::rename(&tmp, state_file()).map_err(|e| format!("{}: {e}", state_file()))
}

fn lock_file(name: &str) -> Result<File, String> {
    let dir = state_dir();
    fs::create_dir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
    let path = format!("{dir}/{name}");
    File::create(&path).map_err(|e| format!("{path}: {e}"))
}

/// Keeps `apply`, `revert` and the daemon from changing devices at the same time.
/// The lock is released when the returned file is dropped.
fn lock() -> Result<File, String> {
    let file = lock_file("lock")?;
    file.lock().map_err(|e| format!("lock: {e}"))?;
    Ok(file)
}

/// `Ok(None)` when another process or thread holds the lock.
fn try_lock(name: &str) -> Result<Option<File>, String> {
    let file = lock_file(name)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(format!("{name}: {e}")),
    }
}

/// Held while pages are recompressed. Devices must not be removed meanwhile.
const RECOMPRESS_LOCK: &str = "recompress.lock";

/// Waits for a running recompression to end.
fn recompress_lock() -> Result<File, String> {
    let file = lock_file(RECOMPRESS_LOCK)?;
    file.lock().map_err(|e| format!("{RECOMPRESS_LOCK}: {e}"))?;
    Ok(file)
}

fn device_name(dev: &str) -> &str {
    dev.rsplit('/').next().unwrap_or(dev)
}

fn stat_of(devices: &[String]) -> Option<ZramStat> {
    devices
        .iter()
        .filter_map(|d| {
            let path = format!("/sys/block/{}/mm_stat", device_name(d));
            stats::parse_mm_stat(&fs::read_to_string(path).ok()?)
        })
        .reduce(|a, b| a.add(&b))
}

/// Sum over all x3mem devices, or `None` when x3mem is not active.
pub fn zram_stat() -> Option<ZramStat> {
    stat_of(&state()?.devices)
}

pub fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("{cmd}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{cmd} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn write(path: &str, value: &str) -> Result<(), String> {
    fs::write(path, value).map_err(|e| format!("{path} <- {value}: {e}"))
}

fn read(path: &str) -> Result<String, String> {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("{path}: {e}"))
}

fn require_root() -> Result<(), String> {
    // Read directly: spawning `id` needs memory, and this runs on every tick.
    let status = read("/proc/self/status")?;
    let euid = status
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|ids| ids.split_whitespace().nth(1));
    match euid {
        Some("0") => Ok(()),
        _ => Err("this command must run as root".into()),
    }
}

/// Containers (OpenVZ, LXC, Docker) share the host kernel and cannot add swap.
pub fn container() -> Option<String> {
    // systemd-detect-virt exits non-zero when it finds no container.
    run("systemd-detect-virt", &["--container"]).ok()
}

/// After hot_add, udev or ueventd creates the node a moment later.
fn wait_for_node(dev: &str) {
    for _ in 0..50 {
        if std::path::Path::new(dev).exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn setup_device(id: u32, size_kb: u64) -> Result<(), String> {
    let sys = format!("/sys/block/zram{id}");
    let dev = zram_node(id);
    wait_for_node(&dev);
    let algorithms = read(&format!("{sys}/comp_algorithm"))?;
    // Both attributes can only be changed before disksize is set.
    let recomp = format!("{sys}/recomp_algorithm");
    let tiered = algorithms.contains("zstd")
        && algorithms.contains("lz4")
        && Path::new(&recomp).exists()
        && write(&format!("{sys}/comp_algorithm"), "lz4").is_ok()
        && write(&recomp, "algo=zstd priority=1").is_ok();
    if !tiered && algorithms.contains("zstd") {
        write(&format!("{sys}/comp_algorithm"), "zstd")?;
    }
    write(&format!("{sys}/disksize"), &format!("{size_kb}K"))?;
    run("mkswap", &[&dev])?;
    run("swapon", &["-p", &PRIORITY.to_string(), &dev])?;
    Ok(())
}

/// Recompresses the pages left untouched since the previous call with zstd,
/// then marks every page idle for the next call (an access clears the mark).
/// Returns the number of devices handled.
pub fn recompress() -> Result<usize, String> {
    require_root()?;
    // Recompression can take long: keep the main lock only to read the state, so
    // the daemon can still add swap meanwhile. Only device removal has to wait.
    let main_lock = lock()?;
    let Some(_recompressing) = try_lock(RECOMPRESS_LOCK)? else {
        return Ok(0);
    };
    let Some(state) = state() else {
        return Ok(0);
    };
    drop(main_lock);
    let mem = stats::meminfo().map_err(|e| e.to_string())?;
    if !plan::can_recompress(mem.total_kb, mem.available_kb) {
        return Ok(0);
    }
    // One thread per device: each write blocks until its device is done.
    let results: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = state
            .devices
            .iter()
            .map(|dev| {
                let sys = format!("/sys/block/{}", device_name(dev));
                scope.spawn(move || recompress_device(&sys))
            })
            .collect();
        workers
            .into_iter()
            .map(|w| {
                w.join()
                    .unwrap_or_else(|_| Err("recompression thread panicked".into()))
            })
            .collect()
    });
    let mut count = 0;
    let mut errors = Vec::new();
    for result in results {
        match result {
            Ok(true) => count += 1,
            Ok(false) => {}
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() {
        Ok(count)
    } else {
        Err(errors.join("; "))
    }
}

/// `Ok(false)`: the device has no secondary algorithm (old kernel or old setup).
fn recompress_device(sys: &str) -> Result<bool, String> {
    let configured = read(&format!("{sys}/recomp_algorithm")).is_ok_and(|a| a.contains("[zstd]"));
    if !configured {
        return Ok(false);
    }
    // Recompress first: marking first would make every page look idle.
    let done = write(&format!("{sys}/recompress"), "type=idle priority=1");
    write(&format!("{sys}/idle"), "all")?;
    done.map(|()| true)
}

fn add_chunk(size_kb: u64) -> Result<String, String> {
    // Never touch a device somebody else configured: ask for a new one.
    let id: u32 = read("/sys/class/zram-control/hot_add")?
        .parse()
        .map_err(|_| "hot_add returned no device id".to_string())?;
    if let Err(e) = setup_device(id, size_kb) {
        let _ = remove_device(&zram_node(id));
        return Err(e);
    }
    Ok(zram_node(id))
}

fn remove_device(dev: &str) -> Result<(), String> {
    let name = device_name(dev);
    let id = name
        .strip_prefix("zram")
        .ok_or_else(|| format!("{dev}: not a zram device"))?;
    write_when_free(&format!("/sys/block/{name}/reset"), "1")?;
    write_when_free("/sys/class/zram-control/hot_remove", id)
}

/// Right after swapoff the device can still be open for a moment (udev probes
/// it), and the kernel then refuses to reset or remove it with EBUSY.
fn write_when_free(path: &str, value: &str) -> Result<(), String> {
    retry_busy(50, Duration::from_millis(100), || fs::write(path, value))
        .map_err(|e| format!("{path} <- {value}: {e}"))
}

fn retry_busy(
    attempts: u32,
    delay: Duration,
    mut op: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    for _ in 1..attempts {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::ResourceBusy => thread::sleep(delay),
            result => return result,
        }
    }
    op()
}

// The swap file on storage that extends memory, like a phone's "RAM plus".

/// Free space that must remain on the filesystem after the file is created.
const DISK_MARGIN_KB: u64 = 2 * 1024 * 1024;

fn extension_active() -> Option<u64> {
    stats::swaps()
        .ok()?
        .into_iter()
        .find(|s| s.name == extension_path())
        .map(|s| s.used_kb)
}

/// Removes a file left behind by a reboot. An active one is left alone.
fn remove_stale_extension() {
    if extension_active().is_none() {
        let _ = fs::remove_file(extension_path());
    } else {
        eprintln!(
            "warning: {} is already in use as swap; leaving it",
            extension_path()
        );
    }
}

fn free_disk_kb(dir: &str) -> Result<u64, String> {
    let out = std::process::Command::new("df")
        .args(["-Pk", dir])
        .output()
        .map_err(|e| format!("df: {e}"))?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .nth(1)
        .and_then(|l| l.split_whitespace().nth(3)?.parse().ok())
        .ok_or_else(|| "cannot read free disk space".to_string())
}

fn add_extension(size_kb: u64) -> Result<(), String> {
    if extension_active().is_some() {
        return Err(format!("{} is already in use", extension_path()));
    }
    let dir = extension_dir();
    fs::create_dir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
    let free = free_disk_kb(dir)?;
    if free < size_kb + DISK_MARGIN_KB {
        return Err(format!(
            "not enough disk space: {} MiB free, {} MiB needed",
            free / 1024,
            (size_kb + DISK_MARGIN_KB) / 1024
        ));
    }
    let made = run(
        "fallocate",
        &["-l", &format!("{size_kb}KiB"), extension_path()],
    )
    .and_then(|_| run("chmod", &["600", extension_path()]))
    .and_then(|_| run("mkswap", &[extension_path()]))
    // Below zram, above ordinary disk swap.
    .and_then(|_| run("swapon", &["-p", "10", extension_path()]));
    if made.is_err() {
        let _ = fs::remove_file(extension_path());
    }
    made.map(|_| ())
}

fn remove_extension(force: bool) -> Result<(), String> {
    if let Some(used_kb) = extension_active() {
        let mem = stats::meminfo().map_err(|e| e.to_string())?;
        if !force && used_kb + mem.total_kb / 20 > mem.available_kb {
            return Err(format!(
                "not enough free RAM to take back {} MiB from {}; stop some programs or use --force",
                used_kb / 1024, extension_path()
            ));
        }
        run("swapoff", &[extension_path()])?;
    }
    match fs::remove_file(extension_path()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}: {e}", extension_path()))
        }
        _ => Ok(()),
    }
}

pub fn apply(plan: Plan, force: bool) -> Result<(), String> {
    require_root()?;
    if let Some(kind) = container() {
        return Err(format!(
            "running inside a container ({kind}); zram needs a full VM such as KVM"
        ));
    }
    let _lock = lock()?;
    let _no_recompression = recompress_lock()?;
    if state().is_some() {
        return Err("already active; run `x3mem revert` first".into());
    }
    remove_stale_extension();
    let disk_swap = stats::swaps()
        .map_err(|e| e.to_string())?
        .iter()
        .any(|s| !s.name.contains("zram") && s.name != extension_path());
    if !force {
        let mem = stats::meminfo().map_err(|e| e.to_string())?;
        plan::check_apply(mem.total_kb, mem.available_kb, disk_swap)?;
    }
    run("modprobe", &["zram"])?;
    let old_swappiness = read(SWAPPINESS)?;
    let old_page_cluster = read(PAGE_CLUSTER)?;
    let dev = add_chunk(plan.chunk_kb)?;
    let mut state = State {
        old_swappiness,
        old_page_cluster,
        options: plan.options,
        devices: vec![dev.clone()],
        extension: None,
    };
    if let Err(e) = save(&state) {
        let _ = run("swapoff", &[&dev]);
        let _ = remove_device(&dev);
        return Err(e);
    }
    write(SWAPPINESS, &SWAPPINESS_NORMAL.to_string())?;
    write(PAGE_CLUSTER, "0")?;
    if !disk_swap {
        println!("WARNING: no disk swap; keep a swap file as a last resort");
    }
    if plan.extend_kb > 0 {
        match add_extension(plan.extend_kb) {
            Ok(()) => {
                state.extension = Some(extension_path().to_string());
                save(&state)?;
                println!(
                    "added {} MiB of storage-backed swap at {}",
                    plan.extend_kb / 1024,
                    extension_path()
                );
            }
            Err(e) => eprintln!("warning: no storage extension, zram only: {e}"),
        }
    }
    println!("virtual RAM enabled on {dev}; run `x3mem daemon` to let it grow");
    Ok(())
}

/// One step of the daemon: adjust swappiness and add or remove at most one chunk.
pub fn tick() -> Result<Option<String>, String> {
    require_root()?;
    // `apply` or `revert` is running: look again at the next tick.
    let Some(_lock) = try_lock("lock")? else {
        return Ok(None);
    };
    let Some(mut state) = state() else {
        return Ok(None);
    };
    let mem = stats::meminfo().map_err(|e| e.to_string())?;
    let plan = Plan::new(mem.total_kb, state.options)?;
    let swaps = stats::swaps().map_err(|e| e.to_string())?;
    // Forget devices someone else swapped off, and free the memory they still hold.
    let before = state.devices.len();
    // One that cannot be removed yet stays recorded and is tried again.
    state.devices.retain(|dev| {
        swaps.iter().any(|s| s.name == *dev) || (device_exists(dev) && remove_device(dev).is_err())
    });
    if state.devices.len() != before {
        save(&state)?;
    }
    let (names, chunks): (Vec<String>, Vec<Chunk>) = swaps
        .iter()
        .filter(|s| state.devices.contains(&s.name))
        .map(|s| {
            let chunk = Chunk {
                disksize_kb: s.size_kb,
                used_kb: s.used_kb,
            };
            (s.name.clone(), chunk)
        })
        .unzip();
    let stat = stat_of(&state.devices);
    let decision = plan::decide(
        &plan,
        &chunks,
        stat.as_ref().and_then(ZramStat::ratio),
        stat.as_ref().map_or(0, |z| z.used_total / 1024),
        mem.available_kb,
    );
    write(SWAPPINESS, &decision.swappiness.to_string())?;
    match decision.action {
        Action::Keep => Ok(None),
        Action::Grow => {
            let dev = add_chunk(plan.chunk_kb)?;
            state.devices.push(dev.clone());
            if let Err(e) = save(&state) {
                // An unrecorded device could never be reverted.
                let _ = run("swapoff", &[&dev]);
                let _ = remove_device(&dev);
                return Err(e);
            }
            Ok(Some(format!("added {dev}")))
        }
        Action::Remove(i) => {
            let Some(_no_recompression) = try_lock(RECOMPRESS_LOCK)? else {
                return Ok(None);
            };
            let dev = names[i].clone();
            run("swapoff", &[&dev])?;
            remove_device(&dev)?;
            state.devices.retain(|d| *d != dev);
            save(&state)?;
            Ok(Some(format!("removed {dev}")))
        }
    }
}

fn shutting_down() -> bool {
    // `is-system-running` exits non-zero while stopping, so read its output.
    std::process::Command::new("systemctl")
        .arg("is-system-running")
        .output()
        .is_ok_and(|o| o.stdout.starts_with(b"stopping"))
}

pub fn revert(force: bool) -> Result<(), String> {
    require_root()?;
    // At shutdown, draining can stall for minutes and a reboot clears zram anyway.
    if !force && shutting_down() {
        println!("system is shutting down; leaving zram in place");
        return Ok(());
    }
    let _lock = lock()?;
    let _no_recompression = recompress_lock()?;
    let Some(mut state) = state() else {
        // Not an error: `systemctl stop` after a manual revert must not fail the unit.
        println!("x3mem is not active");
        return Ok(());
    };
    // Put the settings back before draining: swapoff can take many minutes, and
    // nothing after it runs if the process is killed (e.g. a systemd timeout).
    let restored =
        write(SWAPPINESS, &state.old_swappiness).and(write(PAGE_CLUSTER, &state.old_page_cluster));
    drain(&mut state, force)?;
    restored?;
    if state.extension.is_some() {
        remove_extension(force)?;
        state.extension = None;
        save(&state)?;
    }
    fs::remove_file(state_file()).map_err(|e| e.to_string())?;
    println!("virtual RAM removed");
    Ok(())
}

fn device_exists(dev: &str) -> bool {
    Path::new("/sys/block").join(device_name(dev)).exists()
}

/// Removes the devices one by one. Those that cannot be removed stay in the
/// state file, so that a later `revert` can finish the job.
fn drain(state: &mut State, force: bool) -> Result<(), String> {
    let swaps = stats::swaps().map_err(|e| e.to_string())?;
    let used = |dev: &str| swaps.iter().find(|s| s.name == dev).map(|s| s.used_kb);
    let mut devices = state.devices.clone();
    devices.sort_by_key(|d| used(d).unwrap_or(0));

    let mut kept = Vec::new();
    let mut errors = Vec::new();
    for dev in devices {
        let current = stats::swaps().map_err(|e| e.to_string())?;
        if let Some(sw) = current.iter().find(|s| s.name == dev) {
            let mem = stats::meminfo().map_err(|e| e.to_string())?;
            let needed = sw.used_kb + mem.total_kb / 20;
            if (!force && needed > mem.available_kb) || run("swapoff", &[&dev]).is_err() {
                kept.push(dev);
                continue;
            }
        }
        if device_exists(&dev) {
            if let Err(e) = remove_device(&dev) {
                errors.push(e);
                continue;
            }
        }
        state.devices.retain(|d| *d != dev);
        save(state)?;
        println!("removed {dev}");
    }
    if !kept.is_empty() {
        errors.push(format!(
            "not enough free RAM to drain {}; stop some services and retry, \
             or use --force (may trigger the OOM killer)",
            kept.join(", ")
        ));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recompress_needs_zstd_as_secondary() {
        let dir = std::env::temp_dir().join(format!("x3mem-recomp-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let sys = dir.to_str().unwrap();
        // No recomp_algorithm attribute at all, as on an old kernel.
        assert_eq!(recompress_device(sys), Ok(false));
        fs::write(dir.join("recomp_algorithm"), "#1: lzo lz4 [zstd]\n").unwrap();
        assert_eq!(recompress_device(sys), Ok(true));
        assert_eq!(
            fs::read_to_string(dir.join("recompress")).unwrap(),
            "type=idle priority=1"
        );
        assert_eq!(fs::read_to_string(dir.join("idle")).unwrap(), "all");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn retries_only_while_busy() {
        let run = |busy: u32, last: Option<io::ErrorKind>| {
            let mut calls = 0;
            let result = retry_busy(3, Duration::ZERO, || {
                calls += 1;
                if calls <= busy {
                    return Err(io::ErrorKind::ResourceBusy.into());
                }
                last.map_or(Ok(()), |kind| Err(kind.into()))
            });
            (calls, result.map_err(|e| e.kind()))
        };
        assert_eq!(run(2, None), (3, Ok(())));
        assert_eq!(run(9, None), (3, Err(io::ErrorKind::ResourceBusy)));
        let denied = io::ErrorKind::PermissionDenied;
        assert_eq!(run(0, Some(denied)), (1, Err(denied)));
    }

    #[test]
    fn state_round_trip() {
        let s = State {
            old_swappiness: "30".into(),
            old_page_cluster: "3".into(),
            options: Options::default(),
            devices: vec!["/dev/zram1".into(), "/dev/zram2".into()],
            extension: Some(extension_path().into()),
        };
        assert_eq!(State::decode(&s.encode()), Some(s));
        assert_eq!(State::decode("x"), None);
    }

    #[test]
    fn reads_v1_state() {
        let s = State::decode("1 60 3\n").unwrap();
        assert_eq!(s.devices, ["/dev/zram1"]);
    }
}
