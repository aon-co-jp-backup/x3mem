//! Optional, experimental: use a graphics card's memory as extra swap.
//!
//! x3mem maps a PCI memory BAR of an unused display device and serves it to
//! the kernel as a network block device (NBD) over a socket pair. The stock
//! kernels of most server distributions ship `nbd` but not `phram`.
//!
//! The server holds swapped pages, so it locks itself in RAM, never allocates
//! while serving, and only disconnects after `swapoff` has succeeded.

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

const PCI: &str = "/sys/bus/pci/devices";
const BLOCK: usize = 4096;
const CHUNK: usize = 1 << 20;
/// Between zram (100) and the storage extension (10).
const PRIORITY: i32 = 50;
const SWAP_FLAG_PREFER: i32 = 0x8000;

const NBD_SET_SOCK: u64 = 0xab00;
const NBD_SET_BLKSIZE: u64 = 0xab01;
const NBD_DO_IT: u64 = 0xab03;
const NBD_CLEAR_SOCK: u64 = 0xab04;
const NBD_SET_SIZE_BLOCKS: u64 = 0xab07;
const NBD_DISCONNECT: u64 = 0xab08;
const REQUEST_MAGIC: u32 = 0x2560_9513;
const REPLY_MAGIC: u32 = 0x6744_6698;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Bar {
    index: usize,
    start: u64,
    size: u64,
}

/// The largest prefetchable memory BAR in a sysfs `resource` file.
fn largest_bar(resource: &str) -> Option<Bar> {
    resource
        .lines()
        .take(6)
        .enumerate()
        .filter_map(|(index, line)| {
            let mut v = line
                .split_whitespace()
                .map(|f| u64::from_str_radix(f.trim_start_matches("0x"), 16));
            let start = v.next()?.ok()?;
            let end = v.next()?.ok()?;
            let flags = v.next()?.ok()?;
            let usable = start != 0 && end > start && flags & 0x200 != 0 && flags & 0x2000 != 0;
            usable.then(|| Bar {
                index,
                start,
                size: end - start + 1,
            })
        })
        .max_by_key(|b| b.size)
}

/// Who else claims part of the BAR according to `/proc/iomem`, for example a
/// firmware framebuffer, which has no PCI driver but still writes there.
fn other_owner(iomem: &str, address: &str, bar: Bar) -> Option<String> {
    iomem.lines().find_map(|line| {
        let (range, name) = line.trim().split_once(" : ")?;
        let (a, b) = range.split_once('-')?;
        let a = u64::from_str_radix(a, 16).ok()?;
        let b = u64::from_str_radix(b, 16).ok()?;
        let inside = a >= bar.start && b < bar.start + bar.size;
        let foreign = name != address && !name.starts_with("PCI ");
        (inside && foreign).then(|| name.to_string())
    })
}

fn driver_of(dir: &std::path::Path) -> Option<String> {
    let link = fs::read_link(dir.join("driver")).ok()?;
    Some(link.file_name()?.to_string_lossy().into_owned())
}

fn list() -> Result<(), String> {
    let mut found = false;
    for entry in fs::read_dir(PCI)
        .map_err(|e| format!("{PCI}: {e}"))?
        .flatten()
    {
        let dir = entry.path();
        let class = fs::read_to_string(dir.join("class")).unwrap_or_default();
        if !class.starts_with("0x03") {
            continue;
        }
        found = true;
        let resource = fs::read_to_string(dir.join("resource")).unwrap_or_default();
        let memory = match largest_bar(&resource) {
            Some(b) => format!("BAR{} {} MiB", b.index, b.size >> 20),
            None => "no usable BAR".to_string(),
        };
        let driver = match driver_of(&dir) {
            Some(d) => format!("in use by {d}"),
            None => "no driver".to_string(),
        };
        println!(
            "{}  {memory}, {driver}",
            entry.file_name().to_string_lossy()
        );
    }
    if !found {
        println!("no display device found: VRAM swap is not available on this machine");
    }
    Ok(())
}

/// Mapped device memory.
struct Vram {
    base: *mut u8,
    len: usize,
}

// The mapping is only touched by one thread at a time.
unsafe impl Send for Vram {}

impl Vram {
    fn map(path: &std::path::Path, len: usize) -> Result<Vram, String> {
        let fail = |e: io::Error| {
            format!(
                "cannot map {}: {e} (Secure Boot lockdown blocks this)",
                path.display()
            )
        };
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(fail)?;
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(fail(io::Error::last_os_error()));
        }
        Ok(Vram {
            base: base.cast(),
            len,
        })
    }

    fn fits(&self, from: u64, len: usize) -> bool {
        from.checked_add(len as u64)
            .is_some_and(|end| end <= self.len as u64)
    }

    fn write(&mut self, from: usize, data: &[u8]) {
        assert!(self.fits(from as u64, data.len()));
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.base.add(from), data.len()) }
    }

    fn read(&self, from: usize, out: &mut [u8]) {
        assert!(self.fits(from as u64, out.len()));
        unsafe { std::ptr::copy_nonoverlapping(self.base.add(from), out.as_mut_ptr(), out.len()) }
    }

    /// Writes the whole region first and verifies afterwards, so that address
    /// ranges which alias each other are caught too.
    fn self_test(&mut self, buf: &mut [u8]) -> Result<(), String> {
        let word = |at: usize| (at as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5a5a;
        for from in (0..self.len).step_by(buf.len()) {
            let n = buf.len().min(self.len - from);
            for (i, w) in buf[..n].as_chunks_mut::<8>().0.iter_mut().enumerate() {
                w.copy_from_slice(&word(from + i * 8).to_le_bytes());
            }
            self.write(from, &buf[..n]);
        }
        unsafe { std::arch::asm!("") };
        for from in (0..self.len).step_by(buf.len()) {
            let n = buf.len().min(self.len - from);
            self.read(from, &mut buf[..n]);
            for (i, w) in buf[..n].as_chunks::<8>().0.iter().enumerate() {
                if *w != word(from + i * 8).to_le_bytes() {
                    return Err(format!(
                        "device memory failed the read-back test at {:#x}; not using it",
                        from + i * 8
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
struct Request {
    kind: u16,
    handle: [u8; 8],
    from: u64,
    len: u32,
}

fn parse_request(h: &[u8; 28]) -> Option<Request> {
    if h[0..4] != REQUEST_MAGIC.to_be_bytes() {
        return None;
    }
    Some(Request {
        kind: u16::from_be_bytes([h[6], h[7]]),
        handle: h[8..16].try_into().ok()?,
        from: u64::from_be_bytes(h[16..24].try_into().ok()?),
        len: u32::from_be_bytes(h[24..28].try_into().ok()?),
    })
}

fn reply(sock: &mut UnixStream, handle: [u8; 8], error: i32) -> io::Result<()> {
    let mut r = [0u8; 16];
    r[0..4].copy_from_slice(&REPLY_MAGIC.to_be_bytes());
    r[4..8].copy_from_slice(&(error as u32).to_be_bytes());
    r[8..16].copy_from_slice(&handle);
    sock.write_all(&r)
}

/// Answers the kernel's requests until it disconnects.
fn serve(mut sock: UnixStream, mut vram: Vram, mut buf: Vec<u8>) -> io::Result<()> {
    loop {
        let mut header = [0u8; 28];
        sock.read_exact(&mut header)?;
        let req = parse_request(&header).ok_or(io::ErrorKind::InvalidData)?;
        let len = req.len as usize;
        let ok = vram.fits(req.from, len);
        match req.kind {
            // read
            0 => {
                reply(&mut sock, req.handle, if ok { 0 } else { libc::EINVAL })?;
                if ok {
                    for done in (0..len).step_by(buf.len()) {
                        let n = buf.len().min(len - done);
                        vram.read(req.from as usize + done, &mut buf[..n]);
                        sock.write_all(&buf[..n])?;
                    }
                }
            }
            // write
            1 => {
                for done in (0..len).step_by(buf.len()) {
                    let n = buf.len().min(len - done);
                    sock.read_exact(&mut buf[..n])?;
                    if ok {
                        vram.write(req.from as usize + done, &buf[..n]);
                    }
                }
                reply(&mut sock, req.handle, if ok { 0 } else { libc::EINVAL })?;
            }
            // disconnect
            2 => return Ok(()),
            // flush and anything else
            3 => reply(&mut sock, req.handle, 0)?,
            _ => reply(&mut sock, req.handle, libc::EINVAL)?,
        }
    }
}

fn ioctl(fd: i32, request: u64, arg: u64) -> io::Result<()> {
    let r = unsafe { libc::ioctl(fd, request as libc::Ioctl, arg as libc::c_ulong) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Claims the first free `/dev/nbdN` for the socket.
fn attach(sock: &OwnedFd) -> Result<(usize, fs::File), String> {
    let _ = Command::new("modprobe").arg("nbd").status();
    for n in 0..16 {
        if PathBuf::from(format!("/sys/block/nbd{n}/pid")).exists() {
            continue;
        }
        let Ok(dev) = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/dev/nbd{n}"))
        else {
            continue;
        };
        if ioctl(dev.as_raw_fd(), NBD_SET_SOCK, sock.as_raw_fd() as u64).is_ok() {
            return Ok((n, dev));
        }
    }
    Err("no free NBD device (is the nbd module available?)".to_string())
}

/// Keeps the server resident and last in line for the OOM killer.
fn harden() -> Result<(), String> {
    if unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) } != 0 {
        return Err(format!(
            "cannot lock memory: {} (run as root)",
            io::Error::last_os_error()
        ));
    }
    // PR_SET_IO_FLUSHER: our allocations must not wait for swap we serve.
    unsafe { libc::prctl(57, 1, 0, 0, 0) };
    let _ = fs::write("/proc/self/oom_score_adj", "-1000");
    Ok(())
}

fn swapon(dev: &str) -> Result<(), String> {
    let made = Command::new("mkswap")
        .arg(dev)
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("mkswap: {e}"))?;
    if !made.success() {
        return Err("mkswap failed".to_string());
    }
    let path = std::ffi::CString::new(dev).map_err(|e| e.to_string())?;
    let flags = SWAP_FLAG_PREFER | PRIORITY;
    if unsafe { libc::swapon(path.as_ptr(), flags) } != 0 {
        return Err(format!("swapon: {}", io::Error::last_os_error()));
    }
    Ok(())
}

fn run_server(address: &str, size_mib: Option<u64>) -> Result<(), String> {
    if std::path::Path::new("/etc/x3mem.disable").exists() {
        println!("/etc/x3mem.disable exists: doing nothing");
        return Ok(());
    }
    if address.is_empty()
        || !address
            .chars()
            .all(|c| c.is_ascii_hexdigit() || ":.".contains(c))
    {
        return Err(format!("not a PCI address: {address}"));
    }
    let dir = PathBuf::from(PCI).join(address);
    let class = fs::read_to_string(dir.join("class")).map_err(|e| format!("{address}: {e}"))?;
    if !class.starts_with("0x03") {
        return Err(format!("{address} is not a display device"));
    }
    if let Some(d) = driver_of(&dir) {
        return Err(format!(
            "{address} is in use by the {d} driver; writing to it would corrupt data. \
             Only a device without a driver can be used"
        ));
    }
    let resource = fs::read_to_string(dir.join("resource")).map_err(|e| e.to_string())?;
    let bar = largest_bar(&resource).ok_or("the device has no usable memory BAR")?;
    let iomem = fs::read_to_string("/proc/iomem").map_err(|e| e.to_string())?;
    if let Some(owner) = other_owner(&iomem, address, bar) {
        return Err(format!(
            "this memory is also claimed by {owner}; not using it"
        ));
    }
    let wanted = size_mib.map_or(bar.size, |m| m.saturating_mul(1 << 20).min(bar.size));
    let len = wanted as usize / BLOCK * BLOCK;
    if len < CHUNK {
        return Err("at least 1 MiB is needed".to_string());
    }

    // Block the stop signals before any thread exists; main waits for them.
    let mut signals: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigemptyset(&mut signals);
        libc::sigaddset(&mut signals, libc::SIGTERM);
        libc::sigaddset(&mut signals, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &signals, std::ptr::null_mut());
    }
    harden()?;

    fs::write(dir.join("enable"), "1").map_err(|e| format!("cannot enable {address}: {e}"))?;
    let wc = dir.join(format!("resource{}_wc", bar.index));
    let path = if wc.exists() {
        wc
    } else {
        dir.join(format!("resource{}", bar.index))
    };
    let mut vram = Vram::map(&path, len)?;
    let mut buf = vec![0u8; CHUNK];
    vram.self_test(&mut buf)?;

    let (ours, kernel) = UnixStream::pair().map_err(|e| e.to_string())?;
    let kernel = OwnedFd::from(kernel);
    let (n, dev) = attach(&kernel)?;
    let fd = dev.as_raw_fd();
    let setup = ioctl(fd, NBD_SET_BLKSIZE, BLOCK as u64)
        .and_then(|()| ioctl(fd, NBD_SET_SIZE_BLOCKS, (len / BLOCK) as u64));
    if let Err(e) = setup {
        let _ = ioctl(fd, NBD_CLEAR_SOCK, 0);
        return Err(format!("/dev/nbd{n}: {e}"));
    }

    let thread = |name: &str| {
        std::thread::Builder::new()
            .name(name.into())
            .stack_size(256 << 10)
    };
    let server = thread("vram-serve")
        .spawn(move || {
            if let Err(e) = serve(ours, vram, buf) {
                eprintln!("x3mem vram: server stopped: {e}");
            }
        })
        .map_err(|e| e.to_string())?;
    let link = thread("vram-nbd")
        .spawn(move || {
            // Returns when the device is disconnected.
            let _ = ioctl(fd, NBD_DO_IT, 0);
            unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
        })
        .map_err(|e| e.to_string())?;

    for _ in 0..100 {
        if PathBuf::from(format!("/sys/block/nbd{n}/pid")).exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let device = format!("/dev/nbd{n}");
    let started = swapon(&device);
    if started.is_ok() {
        println!(
            "x3mem vram: {} MiB of {address} active as swap on {device} (priority {PRIORITY})",
            len >> 20
        );
        let path = std::ffi::CString::new(device.clone()).map_err(|e| e.to_string())?;
        loop {
            let mut signal = 0;
            unsafe { libc::sigwait(&signals, &mut signal) };
            if unsafe { libc::swapoff(path.as_ptr()) } == 0 {
                break;
            }
            let e = io::Error::last_os_error();
            // EINVAL: somebody else already switched it off.
            if e.raw_os_error() == Some(libc::EINVAL) {
                break;
            }
            eprintln!("x3mem vram: swapoff {device}: {e}; still serving, stop again later");
        }
    }

    let _ = ioctl(fd, NBD_DISCONNECT, 0);
    let _ = ioctl(fd, NBD_CLEAR_SOCK, 0);
    let _ = link.join();
    drop(kernel);
    let _ = server.join();
    started?;
    println!("x3mem vram: {device} removed");
    Ok(())
}

pub fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        None | Some("list") if args.len() <= 1 => list(),
        Some("serve") => {
            let rest = &args[1..];
            let (mut device, mut size) = (None, None);
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                let value = it.next().ok_or(format!("{a} needs a value"))?;
                match a.as_str() {
                    "--device" => device = Some(value.as_str()),
                    "--size-mib" => {
                        size = Some(value.parse().map_err(|_| format!("bad size: {value}"))?)
                    }
                    _ => return Err(format!("unknown argument: {a}")),
                }
            }
            run_server(device.ok_or("--device is required")?, size)
        }
        Some(other) => Err(format!("unknown vram command: {other}")),
        None => list(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESOURCE: &str = "\
0x00000000fd000000 0x00000000fdffffff 0x0000000000042208
0x0000000000000000 0x0000000000000000 0x0000000000000000
0x00000000febd0000 0x00000000febd0fff 0x0000000000040200
";

    #[test]
    fn picks_the_prefetchable_bar() {
        let bar = largest_bar(RESOURCE).unwrap();
        assert_eq!((bar.index, bar.size), (0, 16 << 20));
        assert_eq!(largest_bar("0x0 0x0 0x0\n"), None);
    }

    #[test]
    fn notices_a_firmware_framebuffer() {
        let bar = largest_bar(RESOURCE).unwrap();
        let free = "  fd000000-fdffffff : 0000:00:02.0\n";
        assert_eq!(other_owner(free, "0000:00:02.0", bar), None);
        let used = "  fd000000-fdffffff : 0000:00:02.0\n    fd000000-fd2fffff : BOOTFB\n";
        assert_eq!(
            other_owner(used, "0000:00:02.0", bar).as_deref(),
            Some("BOOTFB")
        );
    }

    #[test]
    fn parses_an_nbd_request() {
        let mut h = [0u8; 28];
        h[0..4].copy_from_slice(&REQUEST_MAGIC.to_be_bytes());
        h[7] = 1;
        h[23] = 8;
        h[26] = 16;
        let r = parse_request(&h).unwrap();
        assert_eq!((r.kind, r.from, r.len), (1, 8, 4096));
        h[0] = 0;
        assert_eq!(parse_request(&h), None);
    }
}
