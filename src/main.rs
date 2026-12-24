mod doctor;
mod plan;
mod stats;
mod system;
mod vram;
mod web;

use plan::{Options, Plan};

const USAGE: &str = "\
x3mem - smartphone-style virtual RAM for Linux VPS servers

USAGE:
  x3mem status                 show memory and swap
  x3mem plan   [OPTIONS]       show what apply would do (changes nothing)
  x3mem apply  [--force] [OPTIONS]  enable virtual RAM (root)
  x3mem daemon                 grow and shrink it as needed (root)
  x3mem revert [--force]       disable it and restore settings (root)
  x3mem serve  [--port N]      status page on 127.0.0.1 (default 8150)
  x3mem hw                     show the CPU and GPU that were detected
  x3mem doctor                 check whether x3mem can work on this device
  x3mem vram list              show GPU memory that could be used as swap
  x3mem vram serve --device <pci address> [--size-mib N]
                               use it as swap (experimental)

OPTIONS:
  --multiplier N       advertised memory / physical RAM, 1.5-4 (default 3)
  --limit-percent N    max RAM used for compressed data, 10-75 (default 40)
  --extend-percent N   add disk-backed virtual memory, % of RAM, 0-200
                       (default 0 = off; 100 about doubles the memory)
";

fn value<T: std::str::FromStr>(args: &[String], name: &str, default: T) -> Result<T, String> {
    match args.iter().position(|a| a == name) {
        None => Ok(default),
        Some(i) => args
            .get(i + 1)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| format!("{name} needs a number")),
    }
}

/// A mistyped option must not silently fall back to a default on `apply`.
fn check_flags(args: &[String], with_value: &[&str], switches: &[&str]) -> Result<(), String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if with_value.contains(&a.as_str()) {
            it.next();
        } else if !switches.contains(&a.as_str()) {
            return Err(format!("unknown argument: {a}"));
        }
    }
    Ok(())
}

fn make_plan(args: &[String]) -> Result<Plan, String> {
    check_flags(
        args,
        &["--multiplier", "--limit-percent", "--extend-percent"],
        &[],
    )?;
    let d = Options::default();
    let options = Options {
        multiplier: value(args, "--multiplier", d.multiplier)?,
        limit_percent: value(args, "--limit-percent", d.limit_percent)?,
        extend_percent: value(args, "--extend-percent", d.extend_percent)?,
    };
    Plan::new(
        stats::meminfo().map_err(|e| e.to_string())?.total_kb,
        options,
    )
}

fn dispatch(args: &[String]) -> Result<(), String> {
    let rest = args.get(1..).unwrap_or(&[]);
    let io = |e: std::io::Error| e.to_string();
    match args.first().map(String::as_str) {
        Some("status") => {
            check_flags(rest, &[], &[])?;
            let mem = stats::meminfo().map_err(io)?;
            println!(
                "RAM      {} kB ({} kB available)",
                mem.total_kb, mem.available_kb
            );
            for s in stats::swaps().map_err(io)? {
                println!(
                    "swap     {} {} kB, {} kB used, priority {}",
                    s.name, s.size_kb, s.used_kb, s.priority
                );
            }
            match system::zram_stat() {
                Some(z) => match z.ratio() {
                    Some(r) => println!("x3mem    active, compression {r:.2}:1"),
                    None => println!("x3mem    active, too little data to measure compression"),
                },
                None => println!("x3mem    not active"),
            }
        }
        Some("plan") => {
            let p = make_plan(rest)?;
            println!("physical RAM        {} kB", p.ram_kb);
            println!("max zram size       {} kB", p.max_disksize_kb);
            println!("zram RAM budget     {} kB", p.budget_kb);
            println!("chunk size          {} kB", p.chunk_kb);
            println!("max nominal memory  {} kB", p.ram_kb + p.max_disksize_kb);
            println!("disk virtual memory {} kB", p.extend_kb);
            for r in [2.0, 3.0, 4.0] {
                println!(
                    "zram allowed at {r}:1 {} kB",
                    p.allowed_disksize_kb(Some(r))
                );
            }
            if let Some(kind) = system::container() {
                println!("WARNING: inside a container ({kind}); apply will refuse");
            }
        }
        Some("apply") => {
            let force = rest.iter().any(|a| a == "--force");
            let options: Vec<String> = rest.iter().filter(|a| *a != "--force").cloned().collect();
            system::apply(make_plan(&options)?, force)?;
        }
        Some("revert") => {
            check_flags(rest, &[], &["--force"])?;
            system::revert(rest.iter().any(|a| a == "--force"))?;
        }
        Some("daemon") => {
            check_flags(rest, &[], &[])?;
            runtime()?.block_on(daemon())?;
        }
        Some("serve") => {
            check_flags(rest, &["--port"], &[])?;
            let port = value(rest, "--port", 8150)?;
            runtime()?.block_on(web::serve(port)).map_err(io)?;
        }
        Some("vram") => vram::run(rest)?,
        Some("doctor") => doctor::run()?,
        Some("hw") => {
            check_flags(rest, &[], &[])?;
            hardware();
        }
        Some("help" | "--help" | "-h") | None => print!("{USAGE}"),
        Some(other) => return Err(format!("unknown command: {other}\n\n{USAGE}")),
    }
    Ok(())
}

/// Multi-threaded: one worker per CPU.
fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio: {e}"))
}

/// Keeps the daemon resident: it must still respond while the machine is swapping.
fn lock_memory() {
    let flags = libc::MCL_CURRENT | libc::MCL_FUTURE | libc::MCL_ONFAULT;
    // SAFETY: mlockall takes no pointers.
    if unsafe { libc::mlockall(flags) } != 0 {
        eprintln!("x3mem: mlockall: {}", std::io::Error::last_os_error());
    }
}

async fn daemon() -> Result<(), String> {
    lock_memory();
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut timer = tokio::time::interval(std::time::Duration::from_secs(5));
    // swapoff can take long; do not fire a burst of ticks afterwards.
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Its first tick is immediate and, with nothing marked yet, only marks pages.
    let mut idle_timer = tokio::time::interval(std::time::Duration::from_secs(3600));
    idle_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Recompression runs beside the ticks; never more than one at a time.
    let mut recompression: Option<tokio::task::JoinHandle<Result<usize, String>>> = None;
    println!("x3mem daemon started");
    let result = loop {
        tokio::select! {
            _ = term.recv() => break Ok(()),
            _ = tokio::signal::ctrl_c() => break Ok(()),
            _ = timer.tick() => {}
            _ = idle_timer.tick() => {
                if recompression.is_none() {
                    recompression = Some(tokio::task::spawn_blocking(system::recompress));
                }
                continue;
            }
            done = async { recompression.as_mut().unwrap().await }, if recompression.is_some() => {
                recompression = None;
                match done {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => eprintln!("x3mem: recompress: {e}"),
                    Err(e) => break Err(e.to_string()),
                }
                continue;
            }
        }
        // Not inside select!: a change in progress is finished before stopping.
        match tokio::task::spawn_blocking(system::tick).await {
            Ok(Ok(Some(message))) => println!("x3mem: {message}"),
            Ok(Ok(None)) => {}
            Ok(Err(e)) => eprintln!("x3mem: {e}"),
            Err(e) => break Err(e.to_string()),
        }
    };
    // A write to sysfs cannot be cancelled: let it finish before exiting.
    if let Some(running) = recompression {
        let _ = running.await;
    }
    result
}

fn hardware() {
    println!("CPU      {}", open_cpu::detect().summary());
    if let Ok(n) = std::thread::available_parallelism() {
        println!("threads  {n}");
    }
    let gpu = ["/dev/dri", "/dev/nvidia0"]
        .iter()
        .any(|p| std::path::Path::new(p).exists());
    println!("GPU      {}", if gpu { "present" } else { "none" });
    println!("note     zram compression runs on the CPUs in the kernel; no GPU is used");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = dispatch(&args) {
        eprintln!("x3mem: {e}");
        std::process::exit(1);
    }
}
