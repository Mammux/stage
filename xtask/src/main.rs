//! Host-side build helper: `cargo xtask <command>`.
//!
//! * `run [--smp N] [--release] [--args "..."]` builds the kernel and boots it in QEMU.
//! * `test [--release]` boots every kernel demo at -smp 1 and -smp 4 and checks
//!   each one exits through SBI system reset with success and prints `PASS`.
//! * `gdb [--smp N]` starts QEMU halted with a GDB stub and attaches GDB.

use std::env;
use std::path::PathBuf;
use std::process::{exit, Command, Stdio};
use std::time::{Duration, Instant};

const TARGET: &str = "riscv64gc-unknown-none-elf";

struct Opts {
    smp: u32,
    release: bool,
    args: String,
}

fn parse(mut it: impl Iterator<Item = String>) -> Opts {
    let mut o = Opts { smp: 4, release: false, args: String::new() };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--smp" => o.smp = it.next().and_then(|s| s.parse().ok()).expect("--smp N"),
            "--release" => o.release = true,
            "--args" => o.args = it.next().expect("--args \"...\""),
            other => {
                eprintln!("unknown option {other}");
                exit(2)
            }
        }
    }
    o
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn build_kernel(release: bool) -> PathBuf {
    let mut cmd = Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cmd.current_dir(root()).args(["build", "-p", "stage-kernel", "--target", TARGET]);
    if release {
        cmd.arg("--release");
    }
    let st = cmd.status().expect("run cargo");
    if !st.success() {
        exit(1);
    }
    root().join("target").join(TARGET).join(if release { "release" } else { "debug" }).join("stage-kernel")
}

fn qemu(kernel: &PathBuf, smp: u32, args: &str) -> Command {
    let mut c = Command::new("qemu-system-riscv64");
    c.args(["-machine", "virt", "-m", "128M", "-nographic", "-bios", "default"])
        .args(["-smp", &smp.to_string()])
        .arg("-kernel")
        .arg(kernel);
    if !args.is_empty() {
        c.args(["-append", args]);
    }
    c
}

/// (bootargs, expected minimum seconds budget)
const TESTS: &[(&str, u64)] = &[("demo=hello", 20), ("demo=pingpong", 120), ("demo=fanout", 300), ("demo=notify", 120)];

fn main() {
    let mut argv = env::args().skip(1);
    let cmd = argv.next().unwrap_or_else(|| "help".into());
    match cmd.as_str() {
        "run" => {
            let o = parse(argv);
            let k = build_kernel(o.release);
            let st = qemu(&k, o.smp, &o.args).status().expect("run qemu");
            exit(st.code().unwrap_or(1));
        }
        "gdb" => {
            let o = parse(argv);
            let k = build_kernel(o.release);
            let mut q = qemu(&k, o.smp, &o.args);
            q.args(["-s", "-S"]).stdin(Stdio::null());
            let mut child = q.spawn().expect("run qemu");
            let gdb = ["riscv64-unknown-elf-gdb", "gdb-multiarch"]
                .into_iter()
                .find(|g| Command::new(g).arg("--version").stdout(Stdio::null()).status().is_ok())
                .expect("no riscv64-unknown-elf-gdb or gdb-multiarch on PATH");
            let _ = Command::new(gdb)
                .arg(&k)
                .args(["-ex", "set architecture riscv:rv64", "-ex", "target remote :1234"])
                .status();
            let _ = child.kill();
        }
        "test" => {
            let o = parse(argv);
            let k = build_kernel(o.release);
            let mut failed = 0;
            for smp in [1, 4] {
                for (args, secs) in TESTS {
                    let t0 = Instant::now();
                    let (ok, out) = run_with_timeout(qemu(&k, smp, args), Duration::from_secs(*secs));
                    let pass = ok && out.contains("PASS");
                    println!(
                        "{} {args:<16} -smp {smp}  ({:.1}s)",
                        if pass { "ok  " } else { "FAIL" },
                        t0.elapsed().as_secs_f64()
                    );
                    for line in out.lines().filter(|l| l.contains("RESULT") || l.contains("panic")) {
                        println!("       {line}");
                    }
                    if !pass {
                        failed += 1;
                        println!("----- output -----\n{out}\n------------------");
                    }
                }
            }
            if failed > 0 {
                println!("{failed} test(s) failed");
                exit(1);
            }
            println!("all tests passed");
        }
        _ => {
            eprintln!("usage: cargo xtask run|test|gdb [--smp N] [--release] [--args \"demo=...\"]");
            exit(2);
        }
    }
}

fn run_with_timeout(mut cmd: Command, limit: Duration) -> (bool, String) {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run qemu");
    let start = Instant::now();
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            let out = child.wait_with_output().unwrap();
            let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
            s.push_str(&String::from_utf8_lossy(&out.stderr));
            return (st.success(), s);
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
            s.push_str("\n<timed out>");
            return (false, s);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
