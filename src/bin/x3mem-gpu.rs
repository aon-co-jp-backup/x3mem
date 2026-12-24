//! GPU memory compression for Windows, Linux and Android.
//! Copied to `installer.exe`, the same program installs itself on Windows.

#[path = "../gpu.rs"]
mod gpu;
#[path = "../vbench.rs"]
mod vbench;
#[path = "../vstore.rs"]
mod vstore;

use std::path::PathBuf;

const USAGE: &str = "\
x3mem-gpu - compressed virtual memory in GPU memory (experimental)

USAGE:
  x3mem-gpu bench [--backend auto|cuda|opencl] [--mib N] [--multiplier 1-4] [--threads N]
  x3mem-gpu install [directory]

This measures and checks a user-space store. It does not enlarge the memory
that Windows, Android or other programs see.
";

fn install(directory: Option<&String>) -> Result<(), String> {
    let directory = match directory {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set; give a directory")?)
            .join("Programs")
            .join("x3mem"),
    };
    let name = if cfg!(windows) { "x3mem-gpu.exe" } else { "x3mem-gpu" };
    let target = directory.join(name);
    let source = std::env::current_exe().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    std::fs::copy(source, &target).map_err(|e| e.to_string())?;
    println!("installed: {}", target.display());
    println!("to remove it, delete that file");
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let installer = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.eq_ignore_ascii_case("installer")))
        .unwrap_or(false);
    let result = match args.first().map(String::as_str) {
        None if installer => {
            let r = install(None);
            if let Err(e) = &r {
                eprintln!("{e}");
            }
            println!("press Enter to close");
            let _ = std::io::stdin().read_line(&mut String::new());
            r
        }
        Some("install") => install(args.get(1)),
        Some("bench") => vbench::command(&args[1..]),
        None | Some("help" | "--help" | "-h") => {
            print!("{USAGE}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command: {other}\n\n{USAGE}")),
    };
    if let Err(e) = result {
        eprintln!("x3mem-gpu: {e}");
        std::process::exit(1);
    }
}
