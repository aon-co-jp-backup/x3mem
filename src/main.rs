mod plan;
mod stats;
mod system;
mod web;

use plan::{Options, Plan};

const USAGE: &str = "\
x3mem - smartphone-style virtual RAM for Linux VPS servers

USAGE:
  x3mem status                 show memory and swap
  x3mem plan   [OPTIONS]       show what apply would do (changes nothing)
  x3mem apply  [OPTIONS]       enable virtual RAM (root)
  x3mem revert [--force]       disable it and restore settings (root)
  x3mem serve  [--port N]      status page on 127.0.0.1 (default 8150)

OPTIONS:
  --multiplier N       advertised memory / physical RAM, 1.5-4 (default 3)
  --limit-percent N    max RAM used for compressed data, 10-75 (default 50)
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
    check_flags(args, &["--multiplier", "--limit-percent"], &[])?;
    let d = Options::default();
    let options = Options {
        multiplier: value(args, "--multiplier", d.multiplier)?,
        limit_percent: value(args, "--limit-percent", d.limit_percent)?,
    };
    Plan::new(stats::meminfo().map_err(|e| e.to_string())?.total_kb, options)
}

fn dispatch(args: &[String]) -> Result<(), String> {
    let rest = args.get(1..).unwrap_or(&[]);
    let io = |e: std::io::Error| e.to_string();
    match args.first().map(String::as_str) {
        Some("status") => {
            check_flags(rest, &[], &[])?;
            let mem = stats::meminfo().map_err(io)?;
            println!("RAM      {} kB ({} kB available)", mem.total_kb, mem.available_kb);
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
            println!("zram device size    {} kB", p.disksize_kb);
            println!("zram RAM limit      {} kB", p.mem_limit_kb);
            println!("nominal memory      {} kB", p.nominal_kb());
            for r in [2.0, 3.0, 4.0] {
                println!("effective at {r}:1    {} kB", p.effective_kb(r));
            }
            if let Some(kind) = system::container() {
                println!("WARNING: inside a container ({kind}); apply will refuse");
            }
        }
        Some("apply") => println!("{}", system::apply(make_plan(rest)?)?),
        Some("revert") => {
            check_flags(rest, &[], &["--force"])?;
            println!("{}", system::revert(rest.iter().any(|a| a == "--force"))?);
        }
        Some("serve") => {
            check_flags(rest, &["--port"], &[])?;
            web::serve(value(rest, "--port", 8150)?).map_err(io)?;
        }
        Some("help" | "--help" | "-h") | None => print!("{USAGE}"),
        Some(other) => return Err(format!("unknown command: {other}\n\n{USAGE}")),
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = dispatch(&args) {
        eprintln!("x3mem: {e}");
        std::process::exit(1);
    }
}
