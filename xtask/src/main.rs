use std::env;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

const SCENES: &[&str] = &[
    "catalog",
    "catalog-offline",
    "engine-picker",
    "preflight",
    "pulling",
    "booting",
    "running-vm",
    "running-vm-gpu-fallback",
    "running-docker",
    "stopping",
    "failed",
    "settings",
    "remote-connect",
    "consent",
    "about",
    "confirm-stop",
    "confirm-quit",
];

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("snap-all") => {
            let out_dir = PathBuf::from(args.next().unwrap_or_else(|| "target/snaps".into()));
            let _ = std::fs::create_dir_all(&out_dir);
            for scene in SCENES {
                let path = out_dir.join(format!("{scene}.png"));
                let status = Command::new("cargo")
                    .args([
                        "run",
                        "-p",
                        "sciget-app-v2",
                        "--",
                        "--scene",
                        scene,
                        "--snap",
                        path.to_str().unwrap(),
                        "--settle",
                    ])
                    .status()
                    .expect("run sciget-app-v2");
                if !status.success() {
                    eprintln!("snapshot failed for scene {scene}");
                    return ExitCode::FAILURE;
                }
            }
            println!("Rendered {} scene snapshots to {}", SCENES.len(), out_dir.display());
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("Usage: cargo run -p xtask -- snap-all [OUT_DIR]");
            ExitCode::FAILURE
        }
    }
}
