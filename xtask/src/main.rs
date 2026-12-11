//! Host-side build helper: `cargo xtask <command>`.
//!
//! * `run [--smp N] [--release] [--args "..."]` builds the kernel and boots it in QEMU.
//! * `test [--release]` boots every kernel demo at -smp 1 and -smp 4 and checks
//!   each one exits through SBI system reset with success and prints `PASS`.
//! * `gdb [--smp N]` starts QEMU halted with a GDB stub and attaches GDB.
//! * `trace [--smp N] [--release] [--input "..."]` boots the shell with the
//!   event trace on, types the input (default `run hello`), dumps the trace
//!   and writes `target/trace.dot` and `target/trace-chain.dot` (Graphviz)
//!   and `target/trace.json` (Perfetto), and prints the causal chain that ends at the last reply.

use std::env;
use std::path::PathBuf;
use std::process::{exit, Command, Stdio};
use std::time::{Duration, Instant};

mod trace;

const TARGET: &str = "riscv64gc-unknown-none-elf";

struct Opts {
    smp: u32,
    release: bool,
    args: String,
    input: Option<String>,
}

fn parse(mut it: impl Iterator<Item = String>) -> Opts {
    let mut o = Opts { smp: 4, release: false, args: String::new(), input: None };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--smp" => o.smp = it.next().and_then(|s| s.parse().ok()).expect("--smp N"),
            "--release" => o.release = true,
            "--args" => o.args = it.next().expect("--args \"...\""),
            "--input" => o.input = Some(it.next().expect("--input \"...\"")),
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

/// Host port forwarded to the guest's TCP and UDP port 7 (the echo
/// service): `STAGE_NET_PORT`, or 5555.
fn net_port() -> u16 {
    env::var("STAGE_NET_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(5555)
}

/// A port no one on the host is listening on, for a test run.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).unwrap_or(5555)
}

fn qemu(kernel: &PathBuf, smp: u32, args: &str, port: u16) -> Command {
    let mut c = Command::new("qemu-system-riscv64");
    c.args(["-machine", "virt", "-m", "128M", "-nographic", "-bios", "default"])
        .args(["-smp", &smp.to_string()])
        .arg("-kernel")
        .arg(kernel)
        // Milestone 7: the disk image the kernel build writes, as a modern
        // (virtio 1.0) virtio-mmio block device.
        .args(["-global", "virtio-mmio.force-legacy=false", "-drive"])
        .arg(format!("file={},if=none,format=raw,id=hd0,readonly=on", root().join("target/disk.img").display()))
        .args(["-device", "virtio-blk-device,drive=hd0"])
        // A virtio-net card on QEMU's user network (guest 10.0.2.15,
        // gateway 10.0.2.2), with host port `port` forwarded to the
        // guest's echo service on TCP and UDP port 7.
        .args(["-netdev"])
        .arg(format!("user,id=net0,hostfwd=tcp:127.0.0.1:{port}-:7,hostfwd=udp:127.0.0.1:{port}-:7"))
        .args(["-device", "virtio-net-device,netdev=net0"])
        // SSH design, step 4: an entropy source (QEMU's own random
        // generator behind a virtio-rng device).
        .args(["-device", "virtio-rng-device"]);
    // STAGE_PCAP=file records the card's traffic for Wireshark or tcpdump.
    if let Ok(pcap) = env::var("STAGE_PCAP") {
        c.arg("-object").arg(format!("filter-dump,id=dump0,netdev=net0,file={pcap}"));
    }
    if !args.is_empty() {
        c.args(["-append", args]);
    }
    c
}

struct Test {
    args: &'static str,
    secs: u64,
    /// Bytes typed into the console (QEMU's stdin).
    input: fn() -> Vec<u8>,
    /// Texts, separated by `|`, that must all appear in the output besides
    /// PASS.
    expect: &'static str,
    /// Output that means the kernel is ready for `input`.
    ready: &'static str,
    /// Before typing `input`, type the first string, wait for the second
    /// in the output, then talk to the guest's echo service over TCP and UDP.
    net: Option<(&'static str, &'static str)>,
    /// A further check of the output.
    check: Option<fn(&str) -> Result<String, String>>,
}

fn no_input() -> Vec<u8> {
    Vec::new()
}

/// A line, then a 3000-byte burst to cause an interrupt storm, then `q`.
fn echo_input() -> Vec<u8> {
    let mut v = b"hello stage\r".to_vec();
    v.extend(std::iter::repeat_n(b'x', 3000));
    v.extend(b"\rq");
    v
}

fn shell_input() -> Vec<u8> {
    b"help\recho hello from the shell\rtime\rspin\rls\rrun hello\rrun nothing\rtrace dump\rcrash blk\rls\rrun hello\rcrash fs\rls\rrun hello\rnames\rrevoke\rls\rrun hello\recho still responsive\rcrash\rexit\r"
        .to_vec()
}

/// Milestone 8: the trace of `run hello` shows the causal chain from the
/// UART interrupt to the disk read to the reply.
fn check_trace(out: &str) -> Result<String, String> {
    let t = trace::parse(out, &root());
    let chain = trace::check_run_chain(&t)?;
    Ok(format!("trace: {} events; `run hello` chain from UART interrupt to disk read to reply has {} steps", t.events.len(), chain.lines().count()))
}

/// Direction 10: `ls` works through the caretaker before `revoke` and
/// fails with `Dead` after it, while `run hello`, which reads the disk
/// through the root actor's own capability, still works.
fn check_revoke(out: &str) -> Result<String, String> {
    let at = |what: &str, from: usize| out[from..].find(what).map(|i| i + from).ok_or(format!("no \"{what}\" after byte {from}"));
    let listed = at("file(s)", 0)?;
    let revoked = at("revoke: the root actor revoked our file system capability", listed)?;
    let dead = at("ls: Dead", revoked)?;
    at("exited with code 0", dead)?;
    if out[listed..revoked].contains("ls: Dead") {
        return Err("ls failed before the revocation".into());
    }
    Ok("revoke: ls listed files, then failed with Dead after the revocation; run hello still worked".into())
}

/// Direction 11: `crash blk` and `crash fs` make the service fault; the
/// root actor's supervisor restarts it, and the next `ls` and `run hello`
/// work without a reboot (the file system finds the new driver by name,
/// the shell's caretaker forwards to the new file system).
fn check_supervise(out: &str) -> Result<String, String> {
    let at = |what: &str, from: usize| out[from..].find(what).map(|i| i + from).ok_or(format!("no \"{what}\" after byte {from}"));
    let blk = at("crash blk: the supervisor restarted blk (restart 1)", 0)?;
    let listed = at("file(s)\r\n", blk)?;
    let ran = at("exited with code 0", listed)?;
    let fs = at("crash fs: the supervisor restarted fs (restart 1)", ran)?;
    let listed = at("file(s)\r\n", fs)?;
    let ran = at("exited with code 0", listed)?;
    at("names: 2 registered", ran)?;
    Ok("supervise: after `crash blk` and after `crash fs` the supervisor restarted the service, and ls and run hello worked".into())
}

fn check_shell(out: &str) -> Result<String, String> {
    Ok(format!("{}\n       {}\n       {}", check_trace(out)?, check_supervise(out)?, check_revoke(out)?))
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// `demo=keys`: the guest's key must be the one the build put in
/// `target/ssh`, and its signature must check on the host.
fn check_keys(out: &str) -> Result<String, String> {
    let field = |name: &str| {
        let pre = format!("keys: {name} ");
        out.lines()
            .find_map(|l| l.split(pre.as_str()).nth(1))
            .and_then(|s| unhex(s.trim()))
            .ok_or(format!("no {name} printed"))
    };
    let (public, message, signature) = (field("public")?, field("message")?, field("signature")?);
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../target/ssh/ssh_host_ed25519_key.pub");
    let line = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let blob = line.split_whitespace().nth(1).ok_or("no key in the .pub file")?;
    let blob = base64(blob).ok_or("bad base64 in the .pub file")?;
    if blob.len() < 32 || blob[blob.len() - 32..] != public[..] {
        return Err("the guest's public key is not the one in target/ssh".into());
    }
    if !sshcrypto::ed25519::verify(&public, &message, &signature) {
        return Err("the signature does not check".into());
    }
    Ok("the host key matches target/ssh and its signature checks".into())
}

fn base64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for &c in s.as_bytes().iter().filter(|&&c| c != b'=') {
        acc = acc << 6 | val(c)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// The first bytes of the last `demo=entropy` boot, to compare the next
/// one with.
static ENTROPY_FIRST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn check_entropy(out: &str) -> Result<String, String> {
    let first = out
        .lines()
        .find_map(|l| l.split("entropy: first bytes ").nth(1))
        .map(|s| s.trim().to_string())
        .ok_or("no first bytes printed")?;
    let mut last = ENTROPY_FIRST.lock().unwrap();
    let r = match last.as_deref() {
        Some(prev) if prev == first => Err(format!("two boots began with the same bytes {first}")),
        Some(prev) => Ok(format!("first bytes {first}, the boot before began {prev}")),
        None => Ok(format!("first bytes {first}")),
    };
    *last = Some(first);
    r
}

fn net_input() -> Vec<u8> {
    b"ping\rping 10.0.2.2\rnetstat\rexit\r".to_vec()
}

const TESTS: &[Test] = &[
    Test { args: "demo=hello", secs: 20, input: no_input, expect: "", ready: "", check: None, net: None },
    Test { args: "demo=pingpong", secs: 120, input: no_input, expect: "", ready: "", check: None, net: None },
    Test { args: "demo=fanout", secs: 300, input: no_input, expect: "", ready: "", check: None, net: None },
    Test { args: "demo=notify", secs: 120, input: no_input, expect: "", ready: "", check: None, net: None },
    Test { args: "demo=timer", secs: 60, input: no_input, expect: "", ready: "", check: None, net: None },
    Test { args: "demo=paging", secs: 30, input: no_input, expect: "", ready: "", check: None, net: None },
    Test { args: "demo=user", secs: 30, input: no_input, expect: "RESULT user", ready: "", check: None, net: None },
    Test { args: "demo=bench", secs: 120, input: no_input, expect: "RESULT bench", ready: "", check: None, net: None },
    Test { args: "demo=proxy", secs: 30, input: no_input, expect: "RESULT proxy", ready: "", check: None, net: None },
    Test { args: "demo=revoke", secs: 30, input: no_input, expect: "RESULT revoke", ready: "", check: None, net: None },
    Test { args: "demo=supervise", secs: 60, input: no_input, expect: "RESULT supervise", ready: "", check: None, net: None },
    Test { args: "demo=reclaim", secs: 120, input: no_input, expect: "RESULT reclaim", ready: "", check: None, net: None },
    Test { args: "demo=unref", secs: 120, input: no_input, expect: "RESULT unref", ready: "", check: None, net: None },
    Test { args: "demo=banker", secs: 120, input: no_input, expect: "all four parts pass: true", ready: "", check: None, net: None },
    Test {
        args: "demo=shell trace=on",
        secs: 60,
        input: shell_input,
        expect: "still responsive|crash: the shell is still here|first primes: 2 3 5 7 11 13 17 19 23 29|exited with code 0|run: no such file",
        ready: "stage> ",
        check: Some(check_shell),
        net: None,
    },
    Test {
        args: "demo=net",
        secs: 60,
        input: net_input,
        expect: "host: tcp echo ok|host: udp echo ok|ping: reply from 10.0.2.2|1 tcp connection(s) accepted, 1 closed",
        ready: "stage> ",
        check: None,
        net: Some(("netloss 10\r", "netloss: dropping")),
    },
    // SSH design, step 1: two session shells with the user profile beside
    // the console shell, ended by exit and by killing their domains.
    Test { args: "demo=sessions", secs: 90, input: no_input, expect: "sessions: all|console shell still answers", ready: "", check: None, net: None },
    // SSH design, step 4: the entropy actor on virtio-rng; two boots must
    // not start with the same bytes.
    Test { args: "demo=keys", secs: 120, input: no_input, expect: "keys: all", ready: "", check: Some(check_keys), net: None },
    Test { args: "demo=entropy", secs: 120, input: no_input, expect: "entropy: all", ready: "", check: Some(check_entropy), net: None },
    Test { args: "demo=echo", secs: 60, input: echo_input, expect: "hello stage", ready: "end with q", check: None, net: None },
];

fn main() {
    let mut argv = env::args().skip(1);
    let cmd = argv.next().unwrap_or_else(|| "help".into());
    match cmd.as_str() {
        "run" => {
            let o = parse(argv);
            let k = build_kernel(o.release);
            println!("network: host port {} reaches the echo service (TCP and UDP port 7)", net_port());
            let st = qemu(&k, o.smp, &o.args, net_port()).status().expect("run qemu");
            exit(st.code().unwrap_or(1));
        }
        "gdb" => {
            let o = parse(argv);
            let k = build_kernel(o.release);
            let mut q = qemu(&k, o.smp, &o.args, net_port());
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
                // `--args demo=X` runs only that test.
                for t in TESTS.iter().filter(|t| o.args.is_empty() || t.args.starts_with(o.args.as_str())) {
                    let args = t.args;
                    // Tests run with a 100 ms handler slice: QEMU on a busy
                    // host can stretch a handler well past the 20 ms default
                    // (seen up to 40 ms). demo=banker sets 20 ms explicitly
                    // where it tests overruns.
                    let boot = format!("{args} slice=100");
                    let t0 = Instant::now();
                    let port = free_port();
                    let net = t.net.map(|(pre, marker)| (port, pre, marker));
                    let (ok, out) = run_with_timeout(qemu(&k, smp, &boot, port), Duration::from_secs(t.secs), &(t.input)(), t.ready, net);
                    let mut pass = ok && out.contains("PASS") && t.expect.split('|').all(|e| out.contains(e));
                    let checked = t.check.map(|c| c(&out));
                    pass &= !matches!(checked, Some(Err(_)));
                    println!("{} {args:<16} -smp {smp}  ({:.1}s)", if pass { "ok  " } else { "FAIL" }, t0.elapsed().as_secs_f64());
                    for line in out.lines().filter(|l| l.contains("RESULT") || l.contains("panic") || l.starts_with("host:") || l.contains("echod:") || l.starts_with("netstat:")) {
                        println!("       {line}");
                    }
                    match checked {
                        Some(Ok(m)) => println!("       {m}"),
                        Some(Err(e)) => println!("       check failed: {e}"),
                        None => {}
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
        "trace" => {
            let o = parse(argv);
            let k = build_kernel(o.release);
            let input = o.input.unwrap_or_else(|| "run hello".into());
            let typed = format!("{}\rtrace dump\rexit\r", input.replace('\n', "\r").trim_end_matches('\r'));
            let (_, out) = run_with_timeout(qemu(&k, o.smp, "demo=shell trace=on", free_port()), Duration::from_secs(60), typed.as_bytes(), "stage> ", None);
            let t = trace::parse(&out, &root());
            if t.events.is_empty() {
                println!("{out}\nno trace in the output");
                exit(1);
            }
            let dir = root().join("target");
            let chain = t.last("exited").or(t.events.len().checked_sub(1)).map(|end| t.chain(end)).unwrap_or_default();
            std::fs::write(dir.join("trace.dot"), t.dot(&chain)).expect("write trace.dot");
            std::fs::write(dir.join("trace-chain.dot"), t.chain_dot(&chain)).expect("write trace-chain.dot");
            std::fs::write(dir.join("trace.json"), t.perfetto()).expect("write trace.json");
            println!("{} events. Causal chain of the last reply:", t.events.len());
            for &i in &chain {
                println!("  {}", t.describe(&t.events[i]));
            }
            println!("wrote target/trace.dot (everything), target/trace-chain.dot (just the chain; dot -Tsvg ... > chain.svg) and target/trace.json (ui.perfetto.dev)");
        }
        _ => {
            eprintln!("usage: cargo xtask run|test|gdb|trace [--smp N] [--release] [--args \"demo=...\"]");
            exit(2);
        }
    }
}

/// Talk to the guest's echo service through the forwarded port: a line
/// over TCP (then close and wait for the guest to close too) and a
/// datagram over UDP. Returns what to add to the output.
fn net_check(port: u16) -> String {
    const BULK: usize = 64 * 1024;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Shutdown, TcpStream, UdpSocket};

    let mut report = String::new();
    let line = "hello over tcp from the host\n";
    let tcp = (|| -> std::io::Result<String> {
        let mut s = TcpStream::connect(("127.0.0.1", port))?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        s.write_all(line.as_bytes())?;
        let mut r = BufReader::new(s.try_clone()?);
        let mut got = String::new();
        r.read_line(&mut got).map_err(|e| std::io::Error::other(format!("reading the line back: {e}")))?;
        // Then 64 KiB at once, more than the stack's window and buffers,
        // written while the answer is read.
        let bulk: Vec<u8> = (0..BULK).map(|i| (i * 7 % 251) as u8).collect();
        let mut w = s.try_clone()?;
        let sent = bulk.clone();
        let writer = std::thread::spawn(move || w.write_all(&sent));
        let mut back = vec![0u8; BULK];
        let t0 = Instant::now();
        r.read_exact(&mut back).map_err(|e| std::io::Error::other(format!("reading {BULK} bytes back after {:?}: {e}", t0.elapsed())))?;
        writer.join().unwrap()?;
        if back != bulk {
            return Ok(format!("{BULK} bytes came back changed"));
        }
        s.shutdown(Shutdown::Write)?;
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).map_err(|e| std::io::Error::other(format!("waiting for the guest to close: {e}")))?;
        Ok(got)
    })();
    match tcp {
        Ok(got) if got == line => report.push_str("\nhost: tcp echo ok\n"),
        Ok(got) => report.push_str(&format!("\nhost: tcp echo returned {got:?}\n")),
        Err(e) => report.push_str(&format!("\nhost: tcp echo failed: {e}\n")),
    }
    let msg = b"hello over udp from the host";
    let udp = (|| -> std::io::Result<Vec<u8>> {
        let s = UdpSocket::bind("127.0.0.1:0")?;
        s.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut buf = [0u8; 256];
        // UDP may be lost: try a few times.
        for _ in 0..5 {
            s.send_to(msg, ("127.0.0.1", port))?;
            if let Ok((n, _)) = s.recv_from(&mut buf) {
                return Ok(buf[..n].to_vec());
            }
        }
        Err(std::io::Error::other("no answer"))
    })();
    match udp {
        Ok(got) if got == msg => report.push_str("host: udp echo ok\n"),
        Ok(got) => report.push_str(&format!("host: udp echo returned {:?}\n", String::from_utf8_lossy(&got))),
        Err(e) => report.push_str(&format!("host: udp echo failed: {e}\n")),
    }
    report
}

/// Run QEMU, typing `input` into the console once the kernel has printed
/// `ready` (the UART drops anything typed before its driver is up, as real
/// hardware does). Returns (exited successfully, combined output).
fn run_with_timeout(mut cmd: Command, limit: Duration, input: &[u8], ready: &str, net: Option<(u16, &'static str, &'static str)>) -> (bool, String) {
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    let mut child = cmd
        .stdin(if input.is_empty() { Stdio::null() } else { Stdio::piped() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run qemu");
    let out = Arc::new(Mutex::new(Vec::<u8>::new()));
    let readers: Vec<_> = [Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>, Box::new(child.stderr.take().unwrap())]
        .into_iter()
        .map(|mut r| {
            let out = out.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    out.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            })
        })
        .collect();
    if let Some(mut stdin) = child.stdin.take() {
        let (input, ready, out) = (input.to_vec(), ready.as_bytes().to_vec(), out.clone());
        std::thread::spawn(move || {
            let start = Instant::now();
            while !out.lock().unwrap().windows(ready.len().max(1)).any(|w| w == ready.as_slice()) {
                if start.elapsed() > Duration::from_secs(60) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if let Some((port, pre, marker)) = net {
                let _ = stdin.write_all(pre.as_bytes());
                let _ = stdin.flush();
                let start = Instant::now();
                while !String::from_utf8_lossy(&out.lock().unwrap()).contains(marker) && start.elapsed() < Duration::from_secs(30) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let report = net_check(port);
                out.lock().unwrap().extend_from_slice(report.as_bytes());
            }
            let _ = stdin.write_all(&input);
            let _ = stdin.flush();
            // Keep stdin open; QEMU exits on its own.
            std::thread::sleep(Duration::from_secs(600));
        });
    }
    let start = Instant::now();
    let ok = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st.success();
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            out.lock().unwrap().extend_from_slice(b"\n<timed out>");
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    for r in readers {
        let _ = r.join();
    }
    let s = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
    (ok, s)
}
