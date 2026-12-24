//! Changes to the running system: create and remove the zram swap device.

use crate::plan::{Plan, PRIORITY};
use crate::stats::{self, ZramStat};
use std::fs;
use std::path::Path;
use std::process::Command;

const STATE_DIR: &str = "/run/x3mem";
const SWAPPINESS: &str = "/proc/sys/vm/swappiness";
const PAGE_CLUSTER: &str = "/proc/sys/vm/page-cluster";
const TUNED_SWAPPINESS: &str = "150";

/// The device x3mem created and the settings it replaced.
/// Kept in /run so that it disappears on reboot, like the device itself.
#[derive(Debug, PartialEq)]
pub struct State {
    pub device: u32,
    pub old_swappiness: String,
    pub old_page_cluster: String,
}

impl State {
    fn encode(&self) -> String {
        format!(
            "{} {} {}\n",
            self.device, self.old_swappiness, self.old_page_cluster
        )
    }

    fn decode(text: &str) -> Option<State> {
        let mut f = text.split_whitespace();
        Some(State {
            device: f.next()?.parse().ok()?,
            old_swappiness: f.next()?.to_string(),
            old_page_cluster: f.next()?.to_string(),
        })
    }
}

fn state_file() -> String {
    format!("{STATE_DIR}/state")
}

pub fn state() -> Option<State> {
    State::decode(&fs::read_to_string(state_file()).ok()?)
}

pub fn zram_stat() -> Option<ZramStat> {
    let id = state()?.device;
    stats::parse_mm_stat(&fs::read_to_string(format!("/sys/block/zram{id}/mm_stat")).ok()?)
}

fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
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
    match run("id", &["-u"])?.as_str() {
        "0" => Ok(()),
        _ => Err("this command must run as root".into()),
    }
}

/// Containers (OpenVZ, LXC, Docker) share the host kernel and cannot add swap.
pub fn container() -> Option<String> {
    // systemd-detect-virt exits non-zero when it finds no container.
    run("systemd-detect-virt", &["--container"]).ok()
}

pub fn apply(plan: Plan) -> Result<String, String> {
    require_root()?;
    if let Some(kind) = container() {
        return Err(format!(
            "running inside a container ({kind}); zram needs a full VM such as KVM"
        ));
    }
    if let Some(s) = state() {
        return Ok(format!("already active on /dev/zram{}", s.device));
    }
    run("modprobe", &["zram"])?;

    // Never touch a device somebody else configured: ask for a new one.
    let id: u32 = read("/sys/class/zram-control/hot_add")?
        .parse()
        .map_err(|_| "hot_add returned no device id".to_string())?;
    let sys = format!("/sys/block/zram{id}");
    let dev = format!("/dev/zram{id}");

    let setup = || -> Result<State, String> {
        let algorithms = read(&format!("{sys}/comp_algorithm"))?;
        if algorithms.contains("zstd") {
            write(&format!("{sys}/comp_algorithm"), "zstd")?;
        }
        write(&format!("{sys}/disksize"), &format!("{}K", plan.disksize_kb))?;
        write(&format!("{sys}/mem_limit"), &format!("{}K", plan.mem_limit_kb))?;
        run("mkswap", &[&dev])?;
        let state = State {
            device: id,
            old_swappiness: read(SWAPPINESS)?,
            old_page_cluster: read(PAGE_CLUSTER)?,
        };
        fs::create_dir_all(STATE_DIR).map_err(|e| format!("{STATE_DIR}: {e}"))?;
        write(&state_file(), &state.encode())?;
        run("swapon", &["-p", &PRIORITY.to_string(), &dev])?;
        Ok(state)
    };

    if let Err(e) = setup() {
        let _ = fs::remove_file(state_file());
        let _ = remove_device(id);
        return Err(e);
    }
    write(SWAPPINESS, TUNED_SWAPPINESS)?;
    write(PAGE_CLUSTER, "0")?;
    Ok(format!("virtual RAM enabled on {dev}"))
}

fn remove_device(id: u32) -> Result<(), String> {
    write(&format!("/sys/block/zram{id}/reset"), "1")?;
    write("/sys/class/zram-control/hot_remove", &id.to_string())
}

pub fn revert(force: bool) -> Result<String, String> {
    require_root()?;
    let Some(s) = state() else {
        return Ok("x3mem is not active".into());
    };
    let dev = format!("/dev/zram{}", s.device);
    if Path::new(&dev).exists() {
        let swaps = stats::swaps().map_err(|e| e.to_string())?;
        if let Some(sw) = swaps.iter().find(|sw| sw.name == dev) {
            let available = stats::meminfo().map_err(|e| e.to_string())?.available_kb;
            if !force && sw.used_kb > available {
                return Err(format!(
                    "{} kB are swapped to {dev} but only {available} kB of RAM are available; \
                     stop some services first, or use --force (may trigger the OOM killer)",
                    sw.used_kb
                ));
            }
            run("swapoff", &[&dev])?;
        }
        remove_device(s.device)?;
    }
    write(SWAPPINESS, &s.old_swappiness)?;
    write(PAGE_CLUSTER, &s.old_page_cluster)?;
    fs::remove_file(state_file()).map_err(|e| e.to_string())?;
    Ok(format!("virtual RAM removed from {dev}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trip() {
        let s = State {
            device: 1,
            old_swappiness: "30".into(),
            old_page_cluster: "3".into(),
        };
        assert_eq!(State::decode(&s.encode()), Some(s));
        assert_eq!(State::decode("x"), None);
    }
}
