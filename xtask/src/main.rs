//! Host-side build helper: `cargo xtask <command>`.
//!
//! * `run [--smp N] [--release] [--args "..."] [--gui] [--keymap us|no]` builds the kernel and boots it in QEMU;
//!   `--gui` adds the GPU and input devices and shows the screen (`gui.rs`);
//!   `--keymap` (or `STAGE_KEYMAP`) sets the keyboard layout.
//! * `test [--release]` boots every kernel demo at -smp 1 and -smp 4 and checks
//!   each one exits through SBI system reset with success and prints `PASS`.
//! * `gdb [--smp N]` starts QEMU halted with a GDB stub and attaches GDB.
//! * `trace [--smp N] [--release] [--input "..."]` boots the shell with the
//!   event trace on, types the input (default `run hello`), dumps the trace
//!   and writes `target/trace.dot` and `target/trace-chain.dot` (Graphviz)
//!   and `target/trace.json` (Perfetto), and prints the causal chain that ends at the last reply.
//! * `load [--conns N] [--requests M] [--size B] [--http PATH] ...` drives a
//!   running guest's network services with many connections at once (`load.rs`).
//! * `run --raw` puts the network card on a Unix socket instead of slirp,
//!   and `rawload [--conns N] [--requests M] ...` speaks Ethernet frames to
//!   it (`raw.rs`).
//! * `font BDF` writes `user/rt/src/font.rs` from Cozette's BDF file (`font.rs`).

use std::env;
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Stdio};
use std::time::{Duration, Instant};

mod amqp;
mod font;
mod gui;
mod load;
mod raw;
mod services;
mod trace;

const TARGET: &str = "riscv64gc-unknown-none-elf";

struct Opts {
    smp: u32,
    release: bool,
    args: String,
    input: Option<String>,
    raw: bool,
    gui: bool,
    /// `--keymap NAME`: the keyboard layout (`keymap=` in the boot
    /// arguments).
    keymap: Option<String>,
}

/// `--gui`: boot the shell with the GPU and input devices, shown in a
/// window (GUI design).
fn gui_args(o: &mut Opts) {
    if o.args.is_empty() {
        o.args = "demo=shell".into();
    }
    o.args.push_str(" gui=on");
    // QEMU's window reports its own size (640x480 before the guest sets
    // a mode); ask for the default screen instead, unless the boot names one.
    if !o.args.split_whitespace().any(|w| w.starts_with("screen=")) {
        let (w, h) = (gui::WIDTH, gui::HEIGHT);
        o.args.push_str(&format!(" screen={w}x{h}"));
    }
}

fn parse(mut it: impl Iterator<Item = String>) -> Opts {
    let mut o = Opts { smp: 4, release: false, args: String::new(), input: None, raw: false, gui: false, keymap: None };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--smp" => o.smp = it.next().and_then(|s| s.parse().ok()).expect("--smp N"),
            "--release" => o.release = true,
            "--args" => o.args = it.next().expect("--args \"...\""),
            "--input" => o.input = Some(it.next().expect("--input \"...\"")),
            "--raw" => o.raw = true,
            "--gui" => o.gui = true,
            "--keymap" => o.keymap = Some(it.next().expect("--keymap us|no")),
            other => {
                eprintln!("unknown option {other}");
                exit(2)
            }
        }
    }
    if o.gui {
        gui_args(&mut o);
    }
    // `--keymap`, or for `--gui` `STAGE_KEYMAP` if the boot names none.
    let keymap = o.keymap.clone().or_else(|| env::var("STAGE_KEYMAP").ok().filter(|_| o.gui && !o.args.contains("keymap=")));
    if let Some(k) = keymap {
        o.args = format!("{} keymap={k}", o.args).trim().to_string();
    }
    o
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

/// Named links, step 3: a `name=` the build makes no link key for by
/// default (see `kernel/build_keys.rs`), set by `run`.
static LINK_NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// `args` with `linkkey=HEX`, the seed of `name=`'s link host key from
/// `target/link/NAME.seed`, when there is a name and no key yet.
fn with_link_key(args: &str) -> String {
    let name = args.split(' ').find_map(|a| a.strip_prefix("name="));
    let seed = name.and_then(|n| std::fs::read(root().join(format!("target/link/{n}.seed"))).ok());
    match seed {
        Some(s) if s.len() == 32 && !args.contains("linkkey=") => format!("{args} linkkey={}", s.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        _ => args.to_string(),
    }
}

fn build_kernel(release: bool) -> PathBuf {
    let mut cmd = Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cmd.current_dir(root()).args(["build", "-p", "stage-kernel", "--target", TARGET]);
    if let Some(n) = LINK_NAME.get() {
        cmd.env("STAGE_LINK_NAMES", n);
    }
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

/// Host port forwarded to the web server (guest TCP port 80): the one
/// after the echo service's.
fn http_port(port: u16) -> u16 {
    port + 1
}

/// The host port forwarded to the guest's SSH server (SSH design,
/// step 6): the echo port + 2.
fn ssh_port(port: u16) -> u16 {
    port + 2
}

/// The host port forwarded to the guest's telnet server (SSH design,
/// step 3): the echo port + 3.
fn telnet_port(port: u16) -> u16 {
    port + 3
}

/// The host port forwarded to the AMQP broker (guest TCP port 5672,
/// `amqpd`): the echo port + 5.
fn amqp_port(port: u16) -> u16 {
    port + 5
}

/// The host port forwarded to guest TCP port 7000, where `nc -l`
/// listens: the echo port + 6.
fn listen_port(port: u16) -> u16 {
    port + 6
}

/// The host ports forwarded to the traditional small services on shard 0
/// (`user/inetd`): discard 9 (+7), daytime 13 (+8), qotd 17 (+9),
/// chargen 19 (+10), time 37 (+11) and finger 79 (+12).
fn discard_port(port: u16) -> u16 {
    port + 7
}
fn daytime_port(port: u16) -> u16 {
    port + 8
}
fn qotd_port(port: u16) -> u16 {
    port + 9
}
fn chargen_port(port: u16) -> u16 {
    port + 10
}
fn time_port(port: u16) -> u16 {
    port + 11
}
fn finger_port(port: u16) -> u16 {
    port + 12
}

/// The Unix socket of the network card in raw-frame mode:
/// `STAGE_RAW_SOCKET`, or `target/net.sock`.
fn raw_socket() -> PathBuf {
    env::var("STAGE_RAW_SOCKET").map(PathBuf::from).unwrap_or_else(|_| root().join("target/net.sock"))
}

/// A port no one on the host is listening on, with the twelve after it
/// free too (web server, SSH, telnet, link, AMQP, `nc -l` and the small
/// services), for a test run.
fn free_port() -> u16 {
    for _ in 0..20 {
        let Ok(p) = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()) else { break };
        let tcp = (0..=12).all(|k| std::net::TcpListener::bind(("127.0.0.1", p + k)).is_ok());
        let udp = (0..=12).all(|k| std::net::UdpSocket::bind(("127.0.0.1", p + k)).is_ok());
        if p < u16::MAX - 12 && tcp && udp {
            return p;
        }
    }
    5555
}

/// QEMU for `kernel`. The network card is on slirp with ports forwarded
/// from `port`, or with `raw`, on that Unix socket (QEMU listens; frames
/// go with a 4-byte length in front).
/// The disk QEMU gets: the image the build made, with writes thrown away
/// when QEMU exits (`None`, for tests), or a file of its own that keeps
/// them (direction 13).
fn disk_arg(disk: Option<&Path>) -> String {
    match disk {
        Some(p) => format!("file={},if=none,format=raw,id=hd0", p.display()),
        None => format!("file={},if=none,format=raw,id=hd0,snapshot=on", root().join("target/disk.img").display()),
    }
}

/// The disk `cargo xtask run` and `gdb` use (direction 13): a copy of the
/// build's image that keeps what the guest writes. It is made afresh when
/// it is missing or when the build's image has different contents (the
/// programs or web files on it changed), not on every build.
fn working_disk() -> PathBuf {
    use std::hash::{Hash, Hasher};
    let built = root().join("target/disk.img");
    let disk = root().join("target/disk-rw.img");
    let from = root().join("target/disk-rw.from");
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::fs::read(&built).expect("the build's disk image").hash(&mut h);
    let id = format!("{:016x}", h.finish());
    if !disk.exists() || std::fs::read_to_string(&from).ok().as_deref() != Some(id.as_str()) {
        std::fs::copy(&built, &disk).expect("copy the disk image");
        std::fs::write(&from, &id).expect("write target/disk-rw.from");
        println!("disk: fresh copy of the build's image in {} (writes are kept there)", disk.display());
    } else {
        println!("disk: {} (writes are kept; delete it to start over)", disk.display());
    }
    disk
}

fn qemu(kernel: &PathBuf, smp: u32, args: &str, port: u16, raw: Option<&PathBuf>, disk: Option<&Path>) -> Command {
    qemu_with(kernel, smp, args, port, raw, disk, "")
}

/// `qemu` with more of QEMU's user-network options after the usual
/// forwards (`extra` starts with a comma).
fn qemu_with(kernel: &PathBuf, smp: u32, args: &str, port: u16, raw: Option<&PathBuf>, disk: Option<&Path>, extra: &str) -> Command {
    let mut c = Command::new("qemu-system-riscv64");
    c.args(["-machine", "virt", "-m", "256M", "-bios", "default"])
        .args(["-smp", &smp.to_string()])
        .arg("-kernel")
        .arg(kernel)
        // Milestone 7: the disk image the kernel build writes, as a modern
        // (virtio 1.0) virtio-mmio block device; writable since direction 13.
        .args(["-global", "virtio-mmio.force-legacy=false", "-drive"])
        .arg(disk_arg(disk))
        .args(["-device", "virtio-blk-device,drive=hd0"])
        // A virtio-net card on QEMU's user network (guest 10.0.2.15,
        // gateway 10.0.2.2), with host port `port` forwarded to the
        // guest's echo service on TCP and UDP port 7, and the next one to
        // the web server on TCP port 80.
        .args(["-netdev"])
        .arg(match raw {
            Some(p) => format!("stream,id=net0,server=on,addr.type=unix,addr.path={}", p.display()),
            None => {
                let mut fwd = format!("user,id=net0,hostfwd=tcp:127.0.0.1:{port}-:7,hostfwd=udp:127.0.0.1:{port}-:7");
                for (proto, host, guest) in [
                    ("tcp", http_port(port), 80),
                    ("tcp", ssh_port(port), 22),
                    ("tcp", telnet_port(port), 23),
                    ("tcp", amqp_port(port), 5672),
                    ("tcp", listen_port(port), 7000),
                    ("tcp", discard_port(port), 9),
                    ("udp", discard_port(port), 9),
                    ("tcp", daytime_port(port), 13),
                    ("udp", daytime_port(port), 13),
                    ("tcp", qotd_port(port), 17),
                    ("udp", qotd_port(port), 17),
                    ("tcp", chargen_port(port), 19),
                    ("udp", chargen_port(port), 19),
                    ("tcp", time_port(port), 37),
                    ("udp", time_port(port), 37),
                    ("tcp", finger_port(port), 79),
                ] {
                    fwd.push_str(&format!(",hostfwd={proto}:127.0.0.1:{host}-:{guest}"));
                }
                fwd.push_str(extra);
                fwd
            }
        })
        .args(["-device", "virtio-net-device,netdev=net0"])
        // SSH design, step 4: an entropy source (QEMU's own random
        // generator behind a virtio-rng device).
        .args(["-device", "virtio-rng-device"]);
    // GUI design: a GPU and input devices for the GUI demos and `--gui`;
    // without them, no display at all.
    gui::add_devices(&mut c, args, port);
    if let Some(p) = raw {
        let _ = std::fs::remove_file(p);
    }
    // STAGE_PCAP=file records the card's traffic for Wireshark or tcpdump.
    if let Ok(pcap) = env::var("STAGE_PCAP") {
        c.arg("-object").arg(format!("filter-dump,id=dump0,netdev=net0,file={pcap}"));
    }
    if !args.is_empty() {
        c.args(["-append", &with_link_key(args)]);
    }
    c
}

/// Talks to the guest over the network, given the forwarded host port
/// and a way to type into the guest's console; returns lines for the
/// output.
type Talk = fn(u16, &mut dyn FnMut(&[u8])) -> String;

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
    /// in the output, then talk to the guest over the network with the
    /// function (given the forwarded host port), adding what it returns to
    /// the output.
    net: Option<(&'static str, &'static str, Talk)>,
    /// A further check of the output.
    check: Option<fn(&str) -> Result<String, String>>,
}

fn no_input() -> Vec<u8> {
    Vec::new()
}

/// An empty line, for a demo whose guest ends the console shell itself.
fn enter() -> Vec<u8> {
    b"\r".to_vec()
}

fn just_exit() -> Vec<u8> {
    b"exit\r".to_vec()
}

/// `exit` with a newline, for the care test whose host typing also uses
/// newlines (QEMU's serial input on the test hosts accepts both).
fn newline_exit() -> Vec<u8> {
    b"exit\n".to_vec()
}

/// A line, then a 3000-byte burst to cause an interrupt storm, then `q`.
fn echo_input() -> Vec<u8> {
    let mut v = b"hello stage\r".to_vec();
    v.extend(std::iter::repeat_n(b'x', 3000));
    v.extend(b"\rq");
    v
}

fn shell_input() -> Vec<u8> {
    b"help\rlisp\r(define lispcheck 135791113)\r(+ lispcheck 2468)\r,quit\recho hello from the shell\rtime\rspin\rls\rrun hello\rrun primes\rrun primes 25\rrun primes 5000\rrun nothing\rtrace dump\rcrash blk\rls\rrun hello\rcrash fs\rls\rrun hello\rnames\rrevoke\rls\rrun hello\recho still responsive\rcrash\rexit\r"
        .to_vec()
}

/// Capability manifests: `notes` asks for its own directory and a
/// read-only view of `www`; `hello` asks for nothing and gets its console.
fn notes_input() -> Vec<u8> {
    b"run notes\rrun notes add first note\rrun notes add second note\rrun notes\rrun notes www\rls data\rrun hello\rexit\r".to_vec()
}

/// The pure `checksum` actor: SHA-256 and SHA-512, an empty message, a
/// message with a space, an unknown algorithm and no arguments.
fn checksum_input() -> Vec<u8> {
    b"run checksum SHA256 hello\rrun checksum SHA512 hello\rrun checksum SHA256\rrun checksum SHA256 hello world\rrun checksum MD5 hello\rrun checksum\rexit\r".to_vec()
}

/// `pprimes` against `primes`: the same 5,000 primes with one worker,
/// one per hart and four, with a worker that crashes and one that hangs,
/// then N of 1 and 0, a usage error, and 100,000 primes quietly with one
/// worker and with four, for the times.
fn pprimes_input() -> Vec<u8> {
    b"run primes 5000\rrun pprimes 5000 1\rrun pprimes 5000\rrun pprimes 5000 4\rrun pprimes 5000 4 crash\rrun pprimes 5000 4 hang\rrun pprimes 1\rrun pprimes 0\rrun pprimes 5000 9\rrun pprimes 100000 1 quiet\rrun pprimes 100000 4 quiet\rexit\r".to_vec()
}

/// Every line of `primes 5000` appears six times (`primes` and five
/// `pprimes` runs), so no prime is lost, doubled or out of order, also
/// when a worker crashes or hangs and is restarted; the times of the
/// quiet runs from the kernel log.
fn check_pprimes(out: &str) -> Result<String, String> {
    let primes: Vec<u64> = (2u64..).filter(|&n| (2..).take_while(|k| k * k <= n).all(|k| n % k != 0)).take(5000).collect();
    let lines: Vec<&str> = out.lines().map(|l| l.trim_end_matches('\r')).collect();
    for chunk in primes.chunks(10) {
        let want = chunk.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(" ");
        let seen = lines.iter().filter(|l| **l == want).count();
        if seen != 6 {
            return Err(format!("the line {want:?} appears {seen} time(s), not 6"));
        }
    }
    for (what, line) in [("crash", "pprimes: 1 worker restart(s), 0 time-out(s)"), ("hang", "pprimes: 1 worker restart(s), 1 time-out(s)")] {
        if !lines.iter().any(|l| *l == line) {
            return Err(format!("pprimes {what}: no {line:?}"));
        }
    }
    if !lines.iter().any(|l| *l == "2") {
        return Err("pprimes 1 did not print 2".into());
    }
    let times: Vec<&str> = lines.iter().filter_map(|l| l.split("pprimes: 100000 primes with ").nth(1)).collect();
    if times.len() != 2 || lines.iter().filter(|l| l.starts_with("prime 100000 is 1299709:")).count() != 2 {
        return Err(format!("quiet runs: {times:?}"));
    }
    Ok(format!("pprimes: 5,000 primes as primes prints them with 1, the default and 4 workers, and with a worker that crashes or hangs and is restarted; 100,000 primes with {}", times.join(", with ")))
}

/// Direction 13, first boot on a fresh copy of the disk: copy 1 MiB from
/// the fragmented disk (compaction makes room for it), write a file, replace
/// it, write and remove another.
/// Then directories: make two, write and copy into them, move around with
/// `cd`, and try what must fail.
const STORAGE_1: &str = "ls\rcp www/large.txt big\rwrite notes.txt hello from the first boot\rcat notes.txt\rwrite notes.txt hello again from the first boot\rwrite scratch short-lived\rrm scratch\rls\r\
mkdir docs\rmkdir docs/old\rcd docs\rpwd\rwrite plan written inside a directory\rcp ../readme old/readme\rcd old\rpwd\rcat ../plan\rls ..\rcd /\rls docs\r\
mkdir docs\rrm docs\rcat docs\rcat readme/x\rcd readme\rcd nowhere\rls www\rexit\r";
/// Second boot: read it all back, then start another 1 MiB copy, during
/// which the test kills QEMU.
const STORAGE_2: &str = "ls\rcat notes.txt\rsum www/large.txt\rsum big\rcp www/large.txt torn\r";
const STORAGE_KILL: &str = "cp: copying 1048576 byte(s) from www/large.txt to torn";
/// Third boot: what the crash left.
/// Then move and rename files and directories, and remove whole trees.
const STORAGE_3: &str = "ls\rcat notes.txt\rsum big\rrm big\rls\rcat docs/plan\rsum docs/old/readme\rsum readme\r\
mv docs/plan docs/old\rcat docs/old/plan\rmv docs/old archive\rls archive\rmv archive archive/inner\rmkdir keep\rmv notes.txt keep/n\rcat keep/n\rmv keep/n renamed\r\
rm -r archive\rrm -r keep\rrmdir docs\rls\rexit\r";

/// Direction 13: three boots on one writable copy of the disk image. The
/// output is all three, plus `host: storage:` lines for what only the
/// host can compare across boots.
/// Wait until a guest shell has printed `stage> `, sending an empty line
/// now and then. The UART is shared byte at a time with kernel logs, so a
/// first prompt that races a boot log can be split; after the input the
/// shell prints a fresh prompt.
fn wait_prompt(child: &mut std::process::Child, out: &std::sync::Arc<std::sync::Mutex<Vec<u8>>>, limit: Duration) -> bool {
    use std::io::Write;
    let start = Instant::now();
    let mut last_line = Instant::now() - Duration::from_millis(250);
    loop {
        if String::from_utf8_lossy(&out.lock().unwrap()).contains("stage> ") {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        if last_line.elapsed() >= Duration::from_millis(250) {
            if let Some(stdin) = child.stdin.as_mut() {
                let _ = stdin.write_all(b"\r");
                let _ = stdin.flush();
            }
            last_line = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Networked messages (`demo=link`, named links): four QEMUs on QEMU's
/// user network, all 10.0.2.15. `beta` accepts links (`link=listen`) on
/// a free host port its QEMU forwards to port 4433; the others connect to
/// that port on the host (10.0.2.2 from inside).
///
/// 1. `gamma` links from its shell (`link connect`), and an impostor that
///    calls itself gamma with a key not in `peers` (mallory's) is
///    refused. beta's shell lists its links, reads gamma's disk, and
///    tampers with a frame to gamma, which must end the link.
/// 2. `alpha` connects at boot (`link=connect:PORT`) and runs root's
///    checks through the link, while beta's shell reads alpha's disk
///    through `alpha:` names (`PEER_SHELL`). When alpha asks, beta's QEMU
///    is frozen (SIGSTOP), so the link goes silent and the keepalive has
///    to notice; then alpha exits and the others are killed.
fn link_test(k: &PathBuf, smp: u32, boot: &str, t: &Test) -> (bool, String) {
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    let link_port = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).unwrap_or(4433);
    let spawn = |mut cmd: Command| {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("run qemu");
        let out = Arc::new(Mutex::new(Vec::<u8>::new()));
        for r in [Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>, Box::new(child.stderr.take().unwrap())] {
            let (out, mut r) = (out.clone(), r);
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    out.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
        }
        (child, out)
    };
    let has = |out: &Arc<Mutex<Vec<u8>>>, what: &str| String::from_utf8_lossy(&out.lock().unwrap()).contains(what);
    let wait = |out: &Arc<Mutex<Vec<u8>>>, what: &str, limit: Duration| {
        let start = Instant::now();
        while !has(out, what) && start.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(50));
        }
        has(out, what)
    };
    let typed = |child: &mut std::process::Child, text: &str| {
        if let Some(stdin) = child.stdin.as_mut() {
            let _ = stdin.write_all(text.as_bytes());
            let _ = stdin.flush();
        }
    };
    let start = Instant::now();
    let limit = Duration::from_secs(t.secs);
    let fwd = format!(",hostfwd=tcp:127.0.0.1:{link_port}-:4433");
    let (mut peer, peer_out) = spawn(qemu_with(k, smp, &format!("{boot} name=beta link=listen"), free_port(), None, None, &fwd));
    let (mut gamma, gamma_out) = spawn(qemu(k, smp, &format!("{boot} name=gamma"), free_port(), None, None));
    // The impostor: gamma's name, mallory's key.
    let mallory = std::fs::read(root().join("target/link/untrusted/mallory.seed")).unwrap_or_default();
    let hex: String = mallory.iter().map(|b| format!("{b:02x}")).collect();
    let (mut impostor, impostor_out) = spawn(qemu(k, smp, &format!("{boot} name=gamma linkkey={hex}"), free_port(), None, None));
    let mut ok = wait_prompt(&mut peer, &peer_out, Duration::from_secs(60));
    let connect = format!("link connect {link_port}\r");
    ok &= wait_prompt(&mut gamma, &gamma_out, Duration::from_secs(60));
    typed(&mut gamma, &connect);
    ok &= wait(&gamma_out, "link: up with beta", Duration::from_secs(30));
    ok &= wait_prompt(&mut impostor, &impostor_out, Duration::from_secs(60));
    typed(&mut impostor, &connect);
    let _ = wait(&impostor_out, "link: refused", Duration::from_secs(30));
    // Programs on gamma for beta, the last killed by its CPU budget; then
    // one on beta for gamma, ended when beta tampers with the link.
    typed(&mut peer, "links\rls gamma:\rgamma:run hello\rgamma:run beta:hello\rgamma:run burn\r");
    let _ = wait(&peer_out, "run: it used its CPU budget", Duration::from_secs(60));
    typed(&mut gamma, "beta:run burn\r");
    let _ = wait(&peer_out, "started for gamma", Duration::from_secs(20));
    typed(&mut peer, "link tamper gamma\r");
    let _ = wait(&gamma_out, "link: lost beta", Duration::from_secs(15));
    let _ = wait(&peer_out, "link: lost gamma", Duration::from_secs(15));
    // The outbound side (gamma) reconnects by itself as a new session;
    // the inbound side (beta) takes over the session number.
    let _ = wait(&gamma_out, "link: reconnected to beta (session 2)", Duration::from_secs(15));
    let _ = wait(&peer_out, "link: reconnected to gamma (session 2)", Duration::from_secs(15));
    typed(&mut peer, "links\r");
    let links_t = Instant::now();
    while links_t.elapsed() < Duration::from_secs(10) {
        let listed = String::from_utf8_lossy(&peer_out.lock().unwrap()).lines().any(|l| l.contains("links:   gamma") && l.contains(" up ") && l.contains("session 2"));
        if listed {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for c in [&mut gamma, &mut impostor] {
        let _ = c.kill();
        let _ = c.wait();
    }

    let (mut a, a_out) = spawn(qemu(k, smp, &format!("{boot} name=alpha link=connect:{link_port}"), free_port(), None, None));
    let mut frozen = false;
    let mut peer_typed = false;
    let mut asked: Option<Instant> = None;
    while ok && start.elapsed() < limit {
        if !peer_typed && has(&peer_out, "link: alpha's file system is fs@alpha") {
            typed(&mut peer, PEER_SHELL);
            peer_typed = true;
        }
        if !frozen && has(&a_out, "link: freeze the peer now") {
            // Not before the peer's shell is done (the checks wait up to
            // 60 s for the link to go, the keepalive takes about 5).
            let since = *asked.get_or_insert_with(Instant::now);
            let done = String::from_utf8_lossy(&peer_out.lock().unwrap()).contains("run: alpha:hello exited with code");
            if done || since.elapsed() > Duration::from_secs(30) {
                let _ = Command::new("kill").args(["-STOP", &peer.id().to_string()]).status();
                frozen = true;
            }
        }
        if has(&a_out, "link: all checks passed") || has(&a_out, "link: check failed") || has(&a_out, "panic") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // End the checking instance through its shell, as the other tests do.
    typed(&mut a, "exit\r");
    let exited = Instant::now();
    ok = loop {
        if let Some(st) = a.try_wait().unwrap() {
            break ok && st.success();
        }
        if exited.elapsed() > Duration::from_secs(30) || start.elapsed() > limit {
            let _ = a.kill();
            let _ = a.wait();
            a_out.lock().unwrap().extend_from_slice(b"\n<timed out>");
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = peer.kill();
    let _ = peer.wait();
    std::thread::sleep(Duration::from_millis(200));
    let text = |o: &Arc<Mutex<Vec<u8>>>| String::from_utf8_lossy(&o.lock().unwrap()).into_owned();
    let (a_text, peer_text, gamma_text, impostor_text) = (text(&a_out), text(&peer_out), text(&gamma_out), text(&impostor_out));
    let sum = |name: &str| {
        let p = format!("sum: {name} ");
        peer_text.lines().find_map(|l| l.split_once(p.as_str()).map(|(_, r)| r.trim().to_string()))
    };
    let mut report = String::new();
    let mut check = |what: &str, ok: bool| report.push_str(&format!("host: link: {what}{}\n", if ok { "" } else { " FAILED" }));
    check("gamma linked to beta from its shell, keys checked and sealed", gamma_text.contains("link: up with beta: its files are beta:NAME") && gamma_text.contains("key checked, sealed"));
    check("beta's links lists gamma up", peer_text.lines().any(|l| l.contains("links:   gamma") && l.contains(" up ")));
    check("beta's shell listed gamma's disk with ls gamma:", peer_text.split("stage> ls gamma:").nth(1).and_then(|r| r.split("link tamper").next()).is_some_and(|r| r.contains("  readme ")));
    let on_gamma = peer_text.split("stage> ls gamma:").nth(1).and_then(|r| r.split("gamma:run burn").next()).unwrap_or("");
    check("beta ran hello on gamma, and gamma ran beta:hello read from beta, both writing to beta's console", on_gamma.matches("hello: I was loaded from the disk image").count() == 2 && on_gamma.matches(" exited with code 0").count() == 2 && gamma_text.contains("root: run beta:hello for beta") && gamma_text.matches("relay: beta's program answered #exited").count() == 2);
    check("burn on gamma for beta was killed by its 10 s CPU budget", peer_text.contains("run: it used its CPU budget (10 s)") && gamma_text.contains("relay: beta's program ended: it used its CPU budget (10 s)"));
    let lost = gamma_text.split("beta:run burn").nth(1).unwrap_or("");
    // The relay may notice first, when a forward to gamma's console fails;
    // gamma's shell (#broken) and bridge (questions broken) can be mixed
    // into each other's lines on the serial console.
    check("burn on beta for gamma ended when the link was lost", peer_text.contains("relay: gamma's program ended: ") && lost.contains("broken"));
    check("an impostor with gamma's name and another key is refused", peer_text.contains("refused gamma: its key is not the one in peers") && impostor_text.contains("link: refused by the peer"));
    check("a tampered frame fails its check and ends the link", gamma_text.contains("failed its check") && gamma_text.contains("link: lost beta") && peer_text.contains("link: lost gamma"));
    check("the tampered link reconnected as session 2 and beta's links lists it up", gamma_text.contains("link: reconnected to beta (session 2)") && peer_text.lines().any(|l| l.contains("links:   gamma") && l.contains(" up ") && l.contains("session 2")));
    check("beta's shell listed alpha's disk with ls alpha:", peer_text.contains("  readme "));
    check("beta's shell read alpha's readme with cat alpha:readme", peer_text.contains("Stage disk image: programs"));
    let (theirs, copied) = (sum("alpha:readme"), sum("copied"));
    check("cp alpha:readme copied reads back the same", theirs.is_some() && theirs == copied);
    check("write alpha:fromb is refused: the published fs is read-only", peer_text.contains("write alpha:fromb: not permitted"));
    // What follows the shell's last command before it; not root's log
    // line, which the shell's echo of the command can cut in two (the
    // kernel's log and the console driver share the UART, a byte at a
    // time).
    let ran = after_sum_copied(&peer_text).unwrap_or("");
    check("run alpha:hello read hello over the link and ran it on beta", ran.contains("hello: I was loaded from the disk image") && ran.contains("run: alpha:hello exited with code 0"));
    // The relay reports any output it could not keep; 17389 is the
    // 2,000th prime, on the last line.
    check("primes 2000 on beta showed its output on alpha through the console relay, none lost", a_text.contains("17377 17383 17387 17389") && peer_text.contains("relay: alpha's program answered #exited") && !peer_text.contains("output lost"));
    (ok, format!("{a_text}\n----- beta -----\n{peer_text}\n----- gamma -----\n{gamma_text}\n----- the impostor -----\n{impostor_text}\n{report}"))
}

/// `demo=rwindow` (remote windows): beta listens for links with a plain
/// shell; alpha boots with a display, links to beta and runs the GUI
/// test, whose host side (`gui::rwindow_check`) types `beta:run clock &`
/// into alpha's terminal, checks the window, and kills beta to lose the
/// link.
fn rwindow_test(k: &PathBuf, smp: u32, boot: &str) -> (bool, String) {
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    let link_port = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).unwrap_or(4433);
    let spawn = |mut cmd: Command| {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("run qemu");
        let out = Arc::new(Mutex::new(Vec::<u8>::new()));
        for r in [Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>, Box::new(child.stderr.take().unwrap())] {
            let (out, mut r) = (out.clone(), r);
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    out.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
        }
        (child, out)
    };
    let has = |out: &Arc<Mutex<Vec<u8>>>, what: &str| String::from_utf8_lossy(&out.lock().unwrap()).contains(what);
    let wait = |out: &Arc<Mutex<Vec<u8>>>, what: &str, limit: Duration| {
        let start = Instant::now();
        while !has(out, what) && start.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(50));
        }
        has(out, what)
    };
    let fwd = format!(",hostfwd=tcp:127.0.0.1:{link_port}-:4433");
    let beta_boot = boot.replace("demo=rwindow", "demo=shell");
    let (mut beta, beta_out) = spawn(qemu_with(k, smp, &format!("{beta_boot} name=beta link=listen"), free_port(), None, None, &fwd));
    let mut ok = wait_prompt(&mut beta, &beta_out, Duration::from_secs(60));
    let port = free_port();
    let (mut alpha, alpha_out) = spawn(qemu(k, smp, &format!("{boot} name=alpha link=connect:{link_port}"), port, None, None));
    ok &= wait(&alpha_out, "rwindow: ready", Duration::from_secs(60));
    ok &= wait(&alpha_out, "link: up with beta", Duration::from_secs(30));
    let beta_pid = beta.id();
    let mut report = if ok {
        gui::rwindow_check(port, &mut || {
            let _ = Command::new("kill").args(["-KILL", &beta_pid.to_string()]).status();
        })
    } else {
        "host: rwindow: alpha linked to beta and showed its terminal FAILED\n".to_string()
    };
    let _ = beta.kill();
    let _ = beta.wait();
    // Alpha's root ends its boot itself once its checks are done.
    let start = Instant::now();
    ok = loop {
        if let Some(st) = alpha.try_wait().unwrap() {
            break ok && st.success();
        }
        if start.elapsed() > Duration::from_secs(60) {
            let _ = alpha.kill();
            let _ = alpha.wait();
            alpha_out.lock().unwrap().extend_from_slice(b"\n<timed out>");
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    std::thread::sleep(Duration::from_millis(200));
    let text = |o: &Arc<Mutex<Vec<u8>>>| String::from_utf8_lossy(&o.lock().unwrap()).into_owned();
    let (a_text, b_text) = (text(&alpha_out), text(&beta_out));
    for l in b_text.lines().filter(|l| l.contains("clock: a ") || l.contains("term: a list window") || l.contains("monitor: window at")) {
        report.push_str(&format!("host: rwindow: beta says {}\n", l.split("] ").last().unwrap_or(l).trim()));
    }
    (ok, format!("{a_text}\n----- beta -----\n{b_text}\n{report}"))
}

/// `demo=users`: two linked instances and host SSH sessions. `alpha` has
/// the local account `alice` (key `id_test_user`). Checks local alice's
/// namespace, a remote `alice@alpha` login on beta before delegation
/// (transient local home), delegation from alpha (`delegate beta`), the
/// delegated home mounted on beta back to alpha, revocation, and a new
/// remote login falling back to a transient local home.
fn users_test(k: &PathBuf, smp: u32, boot: &str) -> (bool, String) {
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    let link_port = std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).unwrap_or(4433);
    let spawn = |mut cmd: Command| {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("run qemu");
        let out = Arc::new(Mutex::new(Vec::<u8>::new()));
        for r in [Box::new(child.stdout.take().unwrap()) as Box<dyn Read + Send>, Box::new(child.stderr.take().unwrap())] {
            let (out, mut r) = (out.clone(), r);
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    out.lock().unwrap().extend_from_slice(&buf[..n]);
                }
            });
        }
        (child, out)
    };
    let text = |o: &Arc<Mutex<Vec<u8>>>| String::from_utf8_lossy(&o.lock().unwrap()).into_owned();
    let has = |o: &Arc<Mutex<Vec<u8>>>, what: &str| text(o).contains(what);
    let wait = |o: &Arc<Mutex<Vec<u8>>>, what: &str, limit: Duration| {
        let start = Instant::now();
        while !has(o, what) && start.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(50));
        }
        has(o, what)
    };
    let wait_count = |o: &Arc<Mutex<Vec<u8>>>, what: &str, n: usize, limit: Duration| {
        let start = Instant::now();
        while text(o).matches(what).count() < n && start.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(50));
        }
        text(o).matches(what).count() >= n
    };
    let fwd = format!(",hostfwd=tcp:127.0.0.1:{link_port}-:4433");
    let mut beta_port = free_port();
    while beta_port.abs_diff(link_port) < 32 {
        beta_port = free_port();
    }
    let mut alpha_port = free_port();
    while alpha_port.abs_diff(beta_port) < 32 || alpha_port.abs_diff(link_port) < 32 {
        alpha_port = free_port();
    }
    let (mut beta, beta_out) = spawn(qemu_with(k, smp, &format!("{boot} name=beta link=listen"), beta_port, None, None, &fwd));
    let mut ok = wait_prompt(&mut beta, &beta_out, Duration::from_secs(30));
    let (mut alpha, alpha_out) = spawn(qemu(k, smp, &format!("{boot} name=alpha link=connect:{link_port}"), alpha_port, None, None));
    ok &= wait_prompt(&mut alpha, &alpha_out, Duration::from_secs(30));
    ok &= wait(&alpha_out, "link: up with beta", Duration::from_secs(20));
    ok &= wait(&beta_out, "link: up with alpha", Duration::from_secs(20));
    ok &= wait(&alpha_out, "beta's users service is users@beta", Duration::from_secs(20));
    ok &= wait(&beta_out, "alpha's users service is users@alpha", Duration::from_secs(20));

    let mut report = String::new();
    let mut step = |what: &str, good: bool| {
        report.push_str(&format!("host: users: {what}{}\n", if good { "" } else { " FAILED" }));
        good
    };
    let beta_ssh = ssh_port(beta_port);
    let alpha_ssh = ssh_port(alpha_port);

    // Local account alice on alpha: namespace mounts, home writes and the
    // manifest's data and read-only www directories.
    let mut alpha_sess = Sess::open_as(alpha_ssh, "alice", "user", "curve25519-sha256");
    let mut local_ok = alpha_sess.as_ref().is_some_and(|s| s.until("Type help.", 10) && s.until("stage> ", 10));
    if let Some(s) = alpha_sess.as_mut() {
        s.say("ls\n");
        local_ok &= s.until("director(ies)", 15);
        s.say("write home/hello from alice\n");
        local_ok &= s.until("write: home/hello now has", 15);
        s.say("cat home/hello\n");
        local_ok &= s.until("from alice", 15);
        s.say("write system/nope x\n");
        local_ok &= s.until("write system/nope: not permitted", 15);
        s.say("cat system/accounts\n");
        local_ok &= s.until("cat system/accounts: no such file", 15);
        let before = s.bytes();
        let lses = s.count("file(s)");
        s.say("ls system\n");
        local_ok &= s.until_n("file(s)", lses + 1, 15);
        if let Ok(seen) = s.seen.lock() {
            let text = String::from_utf8_lossy(&seen[before.min(seen.len())..]);
            local_ok &= !text.contains("accounts") && !text.contains("  home/") && !text.contains("  tmp/");
        }
        s.say("run notes add local note\n");
        local_ok &= s.until("noted (", 20);
        s.say("run notes\n");
        local_ok &= s.until("- local note", 20);
    }
    ok &= step("local alice gets a per-user namespace and writes its home and data", local_ok);

    // Remote login on beta before delegation: identity comes through the
    // link, home is the transient local fallback.
    let mut beta_trans = Sess::open_as(beta_ssh, "alice@alpha", "user", "curve25519-sha256");
    let mut trans_ok = beta_trans.as_ref().is_some_and(|s| s.until("Type help.", 20) && s.until("stage> ", 10));
    trans_ok &= wait(&beta_out, "transient local home", Duration::from_secs(20));
    if let Some(s) = beta_trans.as_mut() {
        s.say("ls\n");
        trans_ok &= s.until("director(ies)", 15);
        s.say("write home/note beta transient\n");
        trans_ok &= s.until("write: home/note now has", 15);
        s.say("cat home/note\n");
        trans_ok &= s.until("beta transient", 15);
        s.say("write system/nope x\n");
        trans_ok &= s.until("write system/nope: not permitted", 15);
        s.say("delegate beta\n");
        trans_ok &= s.until("delegate: not permitted", 15);
        s.say("exit\n");
        trans_ok &= s.ended(15).is_some_and(|st| st.success());
    }
    ok &= step("remote alice@alpha logs in over the link with a transient local home", trans_ok);

    // Delegate alpha's home to beta, then a remote session sees it as /home.
    let mut delegate_ok = true;
    if let Some(s) = alpha_sess.as_mut() {
        s.say("delegate beta\n");
        delegate_ok &= s.until("delegate: granted home to beta", 15);
        s.say("write home/fromalpha hello from alpha\n");
        delegate_ok &= s.until("write: home/fromalpha now has", 15);
    } else {
        delegate_ok = false;
    }
    ok &= step("alpha delegates alice's home to beta", delegate_ok);

    let mut beta_del = Sess::open_as(beta_ssh, "alice@alpha", "user", "curve25519-sha256");
    let mut del_ok = beta_del.as_ref().is_some_and(|s| s.until("Type help.", 20) && s.until("stage> ", 10));
    del_ok &= wait(&beta_out, "delegated home", Duration::from_secs(20));
    if let Some(s) = beta_del.as_mut() {
        s.say("cat home/fromalpha\n");
        del_ok &= s.until("hello from alpha", 15);
        s.say("write home/frombeta hello from beta\n");
        del_ok &= s.until("write: home/frombeta now has", 15);
    }
    let mut alpha_sees = false;
    if let Some(s) = alpha_sess.as_mut() {
        s.say("cat home/frombeta\n");
        alpha_sees = s.until("hello from beta", 15);
    }
    ok &= step("the delegated session on beta reads and writes alpha's home", del_ok && alpha_sees);

    // Revoke while the beta session is open: its mount stops working, and
    // a new remote login falls back to a fresh transient local home.
    let mut revoke_ok = false;
    if let Some(s) = alpha_sess.as_mut() {
        s.say("undelegate beta\n");
        revoke_ok = s.until("undelegate: revoked home from beta", 15);
    }
    let mut blocked = false;
    if let Some(s) = beta_del.as_mut() {
        s.say("write home/shouldfail x\n");
        blocked = s.until("write home/shouldfail: ", 10);
        s.say("exit\n");
        revoke_ok &= s.ended(15).is_some_and(|st| st.success());
    }
    let mut beta_fallback = Sess::open_as(beta_ssh, "alice@alpha", "user", "curve25519-sha256");
    let mut fallback_ok = beta_fallback.as_ref().is_some_and(|s| s.until("Type help.", 20) && s.until("stage> ", 10));
    fallback_ok &= wait_count(&beta_out, "transient local home", 2, Duration::from_secs(20));
    if let Some(s) = beta_fallback.as_mut() {
        s.say("cat home/fromalpha\n");
        fallback_ok &= s.until("no such file", 15);
        s.say("exit\n");
        fallback_ok &= s.ended(15).is_some_and(|st| st.success());
    }
    ok &= step("undelegate revokes the mounted home and a new login gets a transient one", revoke_ok && blocked && fallback_ok);

    if let Some(s) = alpha_sess.as_mut() {
        s.say("exit\n");
        ok &= s.ended(15).is_some_and(|st| st.success());
    }

    // End alpha through its console shell so its demo reports PASS.
    if let Some(stdin) = alpha.stdin.as_mut() {
        let _ = stdin.write_all(b"exit\n");
        let _ = stdin.flush();
    }
    let start = Instant::now();
    ok = loop {
        if let Some(st) = alpha.try_wait().unwrap() {
            break ok && st.success();
        }
        if start.elapsed() > Duration::from_secs(30) {
            let _ = alpha.kill();
            let _ = alpha.wait();
            alpha_out.lock().unwrap().extend_from_slice(b"\n<timed out>");
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = beta.kill();
    let _ = beta.wait();
    std::thread::sleep(Duration::from_millis(200));
    let (a_text, b_text) = (text(&alpha_out), text(&beta_out));
    (ok, format!("{a_text}\n----- beta -----\n{b_text}\n{report}"))
}

/// What the listening instance's shell (`beta`) types in `demo=link`:
/// alpha's disk, through `alpha:` names. Root publishes the read-only
/// `fs`, so the write is refused.
/// The peer's console after `sum copied` answered, the command before
/// `run alpha:hello` in `PEER_SHELL`.
fn after_sum_copied(peer: &str) -> Option<&str> {
    peer.split("sum: copied ").nth(1)
}

const PEER_SHELL: &str = "ls alpha:\rcat alpha:readme\rwrite alpha:fromb written from the other instance\rcp alpha:readme copied\rsum alpha:readme\rsum copied\rrun alpha:hello\r";

/// Add dummy 512 KiB files between free runs under 1 MiB, so a 1 MiB copy
/// needs compaction before `#create` can reserve a run for it; returns the
/// largest free run and total free bytes before compaction.
fn fragment_storage_disk(disk: &Path) -> (u64, u64) {
    use abi::disk;
    let mut img = std::fs::read(disk).expect("read the disk image");
    let sup = disk::parse_super(&img[..disk::SECTOR]).expect("valid superblock");
    let a = disk::DIR_SLOT[0] as usize * disk::SECTOR;
    let b = disk::DIR_SLOT[1] as usize * disk::SECTOR;
    let (slot, h) = disk::current(&img[a..a + disk::DIR_BYTES], &img[b..b + disk::DIR_BYTES]).expect("valid directory");
    let at = disk::DIR_SLOT[slot] as usize * disk::SECTOR;
    let mut entries: Vec<disk::Entry> = (0..h.count as usize).map(|i| disk::entry(&img[at..at + disk::DIR_BYTES], i)).collect();
    let span = |e: &disk::Entry| e.len.div_ceil(disk::SECTOR as u64).max(1) * disk::SECTOR as u64;
    let end = entries.iter().filter(|e| !e.is_dir()).map(|e| (e.offset + span(e)) / disk::SECTOR as u64).max().unwrap_or(sup.data_start);
    let free = sup.sectors - end;
    let file_secs = 1024u64;
    let mut layout = None;
    let mut n = 1u64;
    while entries.len() + n as usize + 1 < disk::MAX_ENTRIES {
        if let Some(rem) = free.checked_sub(n * file_secs) {
            let base = rem / (n + 1);
            let extra = rem % (n + 1);
            if (0..=n).all(|i| (file_secs..2048).contains(&(base + u64::from(i < extra)))) {
                layout = Some((n, base, extra));
                break;
            }
        }
        n += 1;
    }
    let (n, base, extra) = layout.expect("space for a fragmented test layout");
    let mut next_id = entries.iter().map(|e| e.id).max().unwrap_or(0) + 1;
    let mut cur = end;
    let mut largest_gap = 0u64;
    for i in 0..=n {
        let gap = base + u64::from(i < extra);
        largest_gap = largest_gap.max(gap * disk::SECTOR as u64);
        cur += gap;
        if i == n {
            break;
        }
        let off = cur * disk::SECTOR as u64;
        let len = file_secs * disk::SECTOR as u64 - 128;
        let start = off as usize;
        img[start..start + len as usize].fill(b'A' + i as u8);
        let name = format!("frag{i:02}");
        entries.push(disk::Entry::new(name.as_bytes(), disk::ROOT, next_id, disk::FILE, off, len));
        next_id += 1;
        cur += file_secs;
    }
    assert_eq!(cur, sup.sectors);
    let total_free = free * disk::SECTOR as u64;
    assert!(largest_gap < 1_048_576 && total_free > 1_048_576 * 2);
    let next = 1 - slot;
    let at = disk::DIR_SLOT[next] as usize * disk::SECTOR;
    let _ = disk::write_dir(&mut img[at..at + disk::DIR_BYTES], h.seq + 1, &entries);
    std::fs::write(disk, img).expect("write the fragmented disk image");
    (largest_gap, total_free)
}

fn storage_test(k: &PathBuf, smp: u32, boot: &str, t: &Test) -> (bool, String) {
    let disk = root().join(format!("target/storage-test-{smp}.img"));
    std::fs::copy(root().join("target/disk.img"), &disk).expect("copy the disk image");
    let (largest_gap, total_free) = fragment_storage_disk(&disk);
    let limit = Duration::from_secs(t.secs);
    let run = |input: &str, stop| run_until(qemu(k, smp, boot, free_port(), None, Some(&disk)), limit, input.as_bytes(), t.ready, None, stop);
    let (ok1, out1) = run(STORAGE_1, None);
    let (_, out2) = run(STORAGE_2, Some(STORAGE_KILL));
    let (ok3, out3) = run(STORAGE_3, None);
    let _ = std::fs::remove_file(&disk);
    let sum = |out: &str, name: &str| {
        let p = format!("sum: {name} ");
        out.lines().find_map(|l| l.split_once(p.as_str()).map(|(_, r)| r.trim().to_string()))
    };
    let dir = |out: &str| out.lines().find(|l| l.contains("fs: ") && l.contains(" in slot ")).and_then(|l| l.split_once(" table ").map(|(_, r)| r.to_string()));
    let mut report = String::new();
    let mut check = |what: &str, ok: bool| report.push_str(&format!("host: storage: {what}{}\n", if ok { "" } else { " FAILED" }));
    check("the disk started fragmented, with no 1 MiB free run and more than 2 MiB free", largest_gap < 1_048_576 && total_free > 2 * 1_048_576);
    check("the second boot reads notes.txt as the first boot left it", out2.contains("hello again from the first boot"));
    let (orig, copy) = (sum(&out2, "www/large.txt"), sum(&out2, "big"));
    check("the 1 MiB copy reads back the same after a reboot", orig.is_some() && orig == copy);
    check("the second boot was killed during a copy", out2.contains("<killed>") && !out2.contains("byte(s) to torn"));
    check("after the kill, the torn copy is not on the disk", !out3.contains("  torn ") && out3.contains("hello again from the first boot"));
    check("after the kill, the directory is the one from before", dir(&out2).is_some() && dir(&out2) == dir(&out3));
    check("after the kill, the earlier copy is intact", sum(&out3, "big") == orig && orig.is_some());
    // Directories (out1 and out3; the shell's own lines are checked by
    // the test's expect list).
    check("the working directory follows cd", out1.contains("\n/docs\r") && out1.contains("\n/docs/old\r"));
    check("a directory lists its files and directories", out1.contains("  plan ") && out1.contains("  old/ 1"));
    check("the third boot reads the files in directories", out3.contains("written inside a directory") && sum(&out3, "docs/old/readme").is_some() && sum(&out3, "docs/old/readme") == sum(&out3, "readme"));
    let last_ls = out3.rsplit("rm: removed docs").next().unwrap_or("");
    check("moved and renamed entries read back", out3.matches("written inside a directory").count() >= 2 && out3.matches("hello again from the first boot").count() >= 2);
    check("rm -r and rmdir leave no directories", out3.contains("rm: removed archive (3 entr(ies))") && out3.contains("rm: removed docs\r") && !last_ls.contains("  docs/") && !last_ls.contains("  archive/") && !last_ls.contains("  keep/") && last_ls.contains("  renamed "));
    let out = format!("{out1}\n----- second boot -----\n{out2}\n----- third boot -----\n{out3}\n{report}");
    (ok1 && ok3, out)
}

/// AMQP durability: two boots on the same writable disk. The first makes
/// durable exchanges, queues, bindings and persistent messages; the
/// second checks that only those survived and that the unacknowledged
/// message came back redelivered.
fn amqp_durable_setup(port: u16, _: &mut dyn FnMut(&[u8])) -> String {
    match amqp::durable_setup(amqp_port(port)) {
        Ok(s) => s,
        Err(e) => format!("host: amqp durable setup failed: {e}\n"),
    }
}

fn amqp_durable_verify(port: u16, _: &mut dyn FnMut(&[u8])) -> String {
    match amqp::durable_verify(amqp_port(port)) {
        Ok(s) => s,
        Err(e) => format!("host: amqp durable verify failed: {e}\n"),
    }
}

fn amqp_durable_test(k: &PathBuf, smp: u32, boot: &str, t: &Test) -> (bool, String) {
    let disk = root().join(format!("target/amqp-durable-{smp}.img"));
    std::fs::copy(root().join("target/disk.img"), &disk).expect("copy the disk image");
    let limit = Duration::from_secs(t.secs);
    let run = |pre: &'static str, marker: &'static str, talk: Talk| {
        let port = free_port();
        let cmd = qemu(k, smp, boot, port, None, Some(&disk));
        run_until(cmd, limit, b"exit\n", "stage> ", Some((port, pre, marker, talk)), None)
    };
    let (ok1, out1) = run("run amqpd &\n", "amqpd: listening on tcp port 5672", amqp_durable_setup);
    let (ok2, out2) = run("run amqpd &\n", "amqpd: listening on tcp port 5672", amqp_durable_verify);
    let _ = std::fs::remove_file(&disk);
    let mut report = String::new();
    let mut check = |what: &str, ok: bool| report.push_str(&format!("host: amqp durable: {what}{}\n", if ok { "" } else { " FAILED" }));
    check("setup ok", out1.contains("host: amqp durable: setup ok"));
    check("recovered 1 durable queue(s), 2 message(s)", out2.contains("amqpd: recovered 1 durable queue(s), 2 message(s)"));
    check("durable queue held 2 messages", out2.contains("host: amqp durable: durable queue held 2 messages"));
    check("non-durable queue gone", out2.contains("host: amqp durable: non-durable queue gone"));
    check("two redelivered and three kept", out2.contains("host: amqp durable: two redelivered and three kept"));
    check("acknowledged message gone", out2.contains("host: amqp durable: acknowledged message gone"));
    check("binding survived with four", out2.contains("host: amqp durable: binding survived with four"));
    let out = format!("{out1}\n----- second boot -----\n{out2}\n{report}");
    (ok1 && ok2, out)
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
    let listed = at("file(s), ", 0)?;
    if !out[..listed].lines().any(|line| line.trim_start().starts_with("hello ")) {
        return Err("ls did not show the hello file".into());
    }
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
    let listed = at("file(s), ", blk)?;
    let ran = at("exited with code 0", listed)?;
    let fs = at("crash fs: the supervisor restarted fs (restart 1)", ran)?;
    let listed = at("file(s), ", fs)?;
    let ran = at("exited with code 0", listed)?;
    // blk and fs, then the web workers when the network is up (one per hart).
    at(" registered: blk fs", ran)?;
    Ok("supervise: after `crash blk` and after `crash fs` the supervisor restarted the service, and ls and run hello worked".into())
}

fn check_shell(out: &str) -> Result<String, String> {
    if !out.contains("135793581") {
        return Err("the Lisp REPL did not evaluate its persistent binding".into());
    }
    Ok(format!("{}\n       {}\n       {}", check_trace(out)?, check_supervise(out)?, check_revoke(out)?))
}

/// The SSH client to test with: `$STAGE_SSH`, or `ssh`. The hybrid key
/// exchange needs OpenSSH 9.9 or later.
fn ssh_client() -> String {
    env::var("STAGE_SSH").unwrap_or_else(|_| "ssh".into())
}

/// The host's OpenSSH against the guest (SSH design, step 6): once with
/// each key exchange, without any key to log in with, so each run ends at
/// user authentication. `ssh -v` tells how far it got.
/// `ssh` with the test's options: the guest's host key from
/// `target/ssh/known_hosts`, no prompts.
fn ssh_cmd(port: u16, extra: &[&str]) -> Command {
    let known = root().join("target/ssh/known_hosts");
    let mut c = Command::new(ssh_client());
    // The null device: no config file, no global known hosts.
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    c.args(["-F", null, "-p", &port.to_string()])
        .args(["-o", &format!("UserKnownHostsFile={}", known.display()), "-o", &format!("GlobalKnownHostsFile={null}")])
        .args(["-o", "StrictHostKeyChecking=yes", "-o", "BatchMode=yes", "-o", "ConnectTimeout=20"])
        .args(extra);
    c
}

fn ssh_key(name: &str) -> String {
    root().join(format!("target/ssh/id_test_{name}")).display().to_string()
}

/// An interactive SSH session (`ssh -tt`) driven through its stdin, its
/// output collected by a thread.
struct Sess {
    child: std::process::Child,
    input: std::process::ChildStdin,
    seen: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl Sess {
    /// Log in with test key `who` (`port` is the SSH host port).
    fn open(port: u16, who: &str, kex: &str) -> Option<Sess> {
        Self::open_as(port, "stage", who, kex)
    }

    /// Log in as login name `user` with test key `who`.
    fn open_as(port: u16, user: &str, who: &str, kex: &str) -> Option<Sess> {
        use std::io::Read;
        let mut child = ssh_cmd(port, &["-tt", "-i", &ssh_key(who), "-o", "IdentitiesOnly=yes", "-o", &format!("KexAlgorithms={kex}"), "-l", user, "127.0.0.1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let input = child.stdin.take()?;
        let mut stdout = child.stdout.take()?;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s2 = seen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16384];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 {
                    break;
                }
                s2.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Some(Sess { child, input, seen })
    }

    /// How many times `want` has been seen.
    fn count(&self, want: &str) -> usize {
        self.seen.lock().unwrap().windows(want.len()).filter(|w| *w == want.as_bytes()).count()
    }

    /// Wait until `want` has been seen `n` times.
    fn until_n(&self, want: &str, n: usize, secs: u64) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(secs) {
            if self.count(want) >= n {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn until(&self, want: &str, secs: u64) -> bool {
        self.until_n(want, 1, secs)
    }

    fn say(&mut self, text: &str) {
        use std::io::Write;
        let _ = self.input.write_all(text.as_bytes());
        let _ = self.input.flush();
    }

    /// Did the client end by itself within `secs`, and how?
    fn ended(&mut self, secs: u64) -> Option<std::process::ExitStatus> {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(secs) {
            if let Ok(Some(st)) = self.child.try_wait() {
                return Some(st);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        None
    }

    fn bytes(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}


fn talk_ssh(port: u16, type_in: &mut dyn FnMut(&[u8])) -> String {
    use std::io::Read;
    let port = ssh_port(port);
    let ssh = ssh_client();
    let base = |extra: &[&str]| ssh_cmd(port, extra);
    let key = ssh_key;
    let mut out = String::from("\n");
    // A connection that never logs in: the server ends it after 30 s.
    let idle = std::net::TcpStream::connect(("127.0.0.1", port));
    let idle_t0 = Instant::now();
    // The transport with both key exchanges, up to user authentication.
    for kex in ["mlkem768x25519-sha256", "curve25519-sha256"] {
        let run = base(&["-v", "-o", "PubkeyAuthentication=no", "-o", &format!("KexAlgorithms={kex}"), "stage@127.0.0.1", "true"]).stdin(Stdio::null()).output();
        let Ok(o) = run else {
            out.push_str(&format!("host: ssh: cannot run {ssh}\n"));
            return out;
        };
        let log = String::from_utf8_lossy(&o.stderr);
        let step = |what: &str, ok: bool| format!("host: ssh {kex}: {what}{}\n", if ok { "" } else { " FAILED" });
        out.push_str(&step("key exchange", log.contains(&format!("kex: algorithm: {kex}"))));
        out.push_str(&step("host key known", log.contains(&format!("'[127.0.0.1]:{port}' is known and matches the ED25519 host key"))));
        out.push_str(&step("server-sig-algs", log.contains("server-sig-algs=<ssh-ed25519>")));
        out.push_str(&step("user authentication reached", log.contains("SSH2_MSG_SERVICE_ACCEPT received") && log.contains("Authentications that can continue: publickey")));
        if !log.contains("Authentications that can continue") {
            for l in log.lines().filter(|l| !l.starts_with("debug1: Reading") && !l.contains("identity file")).take(60) {
                out.push_str(&format!("host: ssh: {l}\n"));
            }
        }
    }
    let step = |name: &str, ok: bool, out: &mut String| out.push_str(&format!("host: ssh {name}{}\n", if ok { "" } else { " FAILED" }));
    // A key that is not in authorized_keys.
    let stranger = key("stranger");
    let o = base(&["-i", &stranger, "-o", "IdentitiesOnly=yes", "stage@127.0.0.1", "true"]).stdin(Stdio::null()).output();
    let refused = o.as_ref().is_ok_and(|o| !o.status.success() && String::from_utf8_lossy(&o.stderr).contains("Permission denied (publickey)"));
    step("stranger: key refused", refused, &mut out);
    // Two sessions at once: a (user key, hybrid exchange) and b (admin
    // key, curve25519).
    let open = |who: &str, kex: &str| Sess::open(port, who, kex);
    let Some(mut a) = open("user", "mlkem768x25519-sha256") else {
        out.push_str("host: ssh: cannot start a session\n");
        return out;
    };
    step("a (user): logged in, prompt", a.until("Type help.", 20) && a.until("stage> ", 10), &mut out);
    let Some(mut b) = open("admin", "curve25519-sha256") else {
        out.push_str("host: ssh: cannot start a second session\n");
        return out;
    };
    step("b (admin): logged in, prompt", b.until("Type help.", 20) && b.until("stage> ", 10), &mut out);
    a.say("ls\n");
    step("a (user): ls listed the disk", a.until("file(s)", 10), &mut out);
    a.say("run hello\n");
    step("a (user): run hello ran", a.until("exited with code 0", 15), &mut out);
    a.say("revoke\n");
    step("a (user): revoke not permitted", a.until("revoke: not permitted", 10), &mut out);
    a.say("names\n");
    step("a (user): names not permitted", a.until("names: not permitted", 10), &mut out);
    b.say("names\n");
    step("b (admin): names answered", b.until("names:", 10) && !b.until("names: not permitted", 1), &mut out);
    // Direction 13: only the admin profile's file system capability writes.
    a.say("write a.txt from a\n");
    step("a (user): write not permitted", a.until("write a.txt: not permitted", 10), &mut out);
    b.say("write b.txt from b\n");
    step("b (admin): write permitted", b.until("write: b.txt now has", 10), &mut out);
    b.say("revoke\n");
    step("b (admin): revoke permitted", b.until("revoke: the root actor revoked", 10), &mut out);
    // Kill a's connection actor's domain mid-session: a ends, b goes on.
    type_in(b"crash ssh\r");
    let a_end = a.ended(15);
    step("a (user): ended when its connection actor was killed", a_end.is_some(), &mut out);
    b.say("run hello\n");
    step("b (admin): still works after a was killed", b.until("exited with code 0", 15), &mut out);
    b.say("exit\n");
    let b_end = b.ended(15);
    step("b (admin): exit ended the session with status 0", b_end.is_some_and(|s| s.success()), &mut out);
    // By now the idle connection is over its grace time.
    let idle_closed = idle.is_ok_and(|mut s| {
        let _ = s.set_read_timeout(Some(Duration::from_secs(40).saturating_sub(idle_t0.elapsed()).max(Duration::from_secs(1))));
        let mut buf = [0u8; 4096];
        loop {
            match s.read(&mut buf) {
                Ok(0) => break idle_t0.elapsed() >= Duration::from_secs(29),
                Ok(_) => continue,
                Err(e) => break e.kind() == std::io::ErrorKind::ConnectionReset && idle_t0.elapsed() >= Duration::from_secs(29),
            }
        }
    });
    step("idle: closed after the 30 s login grace time", idle_closed, &mut out);
    let shown = |s: &Sess| String::from_utf8_lossy(&s.seen.lock().unwrap()).replace('\r', "").lines().map(|l| format!("host: ssh |{l}\n")).collect::<String>();
    if out.contains("FAILED") {
        out.push_str(&shown(&a));
        out.push_str(&shown(&b));
    }
    // Let teardown finish, then measure again.
    std::thread::sleep(Duration::from_secs(3));
    type_in(b"mem\r");
    std::thread::sleep(Duration::from_secs(1));
    out
}

/// SSH design, step 8: limits, trace events, numbers and churn. One
/// address may hold at most 4 connections that have not logged in; the
/// trace shows a login's `#logged_in` and `#ended`; then 100 logins in a
/// row, `run hello` ten times and 1 MiB of output in one session, and the
/// console's `mem` before and after.
fn talk_logins(port: u16, type_in: &mut dyn FnMut(&[u8])) -> String {
    use std::io::Read;
    use std::net::TcpStream;
    let port = ssh_port(port);
    let mut out = String::from("\n");
    let step = |name: &str, ok: bool, out: &mut String| out.push_str(&format!("host: ssh logins: {name}{}\n", if ok { "" } else { " FAILED" }));
    // Four half-open connections from one address, then a fifth.
    let greeted = |s: &mut TcpStream| {
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let mut buf = [0u8; 64];
        matches!(s.read(&mut buf), Ok(n) if n > 0 && buf.starts_with(b"SSH-2.0-"))
    };
    let mut held: Vec<TcpStream> = (0..4).filter_map(|_| TcpStream::connect(("127.0.0.1", port)).ok()).collect();
    let four = held.len() == 4 && held.iter_mut().all(greeted);
    step("four half-open connections from one address are served", four, &mut out);
    let fifth = TcpStream::connect(("127.0.0.1", port)).is_ok_and(|mut s| {
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let mut buf = [0u8; 64];
        matches!(s.read(&mut buf), Ok(0) | Err(_))
    });
    step("a fifth is closed at once", fifth, &mut out);
    drop(held);
    std::thread::sleep(Duration::from_secs(2));
    // One login with the trace on.
    type_in(b"trace on\r");
    std::thread::sleep(Duration::from_secs(1));
    let traced = Sess::open(port, "user", "curve25519-sha256").is_some_and(|mut s| {
        let ok = s.until("stage> ", 20);
        s.say("exit\n");
        ok && s.ended(15).is_some_and(|st| st.success())
    });
    step("a login with the trace on", traced, &mut out);
    std::thread::sleep(Duration::from_secs(1));
    type_in(b"trace dump\r");
    std::thread::sleep(Duration::from_secs(4));
    // 100 logins in a row: login and shell up to the prompt, then exit.
    let mut times = Vec::new();
    let mut good = 0;
    for _ in 0..100 {
        let t0 = Instant::now();
        let Some(mut s) = Sess::open(port, "user", "mlkem768x25519-sha256") else { continue };
        let up = s.until("stage> ", 20);
        let t = t0.elapsed();
        s.say("exit\n");
        if up && s.ended(15).is_some_and(|st| st.success()) {
            good += 1;
            times.push(t.as_secs_f64() * 1000.0);
        }
    }
    step(&format!("100 logins in a row: {good} logged in and exited"), good == 100, &mut out);
    if !times.is_empty() {
        times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mean = times.iter().sum::<f64>() / times.len() as f64;
        out.push_str(&format!("host: ssh logins: login to prompt (ssh process start, hybrid key exchange, publickey, shell): mean {mean:.0} ms, median {:.0} ms, min {:.0} ms, max {:.0} ms\n", times[times.len() / 2], times[0], times[times.len() - 1]));
    }
    // Throughput in one session.
    match Sess::open(port, "admin", "mlkem768x25519-sha256") {
        Some(mut s) => {
            let up = s.until("stage> ", 20);
            let t0 = Instant::now();
            let mut ran = 0;
            for k in 1..=10 {
                s.say("run hello\n");
                if s.until_n("exited with code 0", k, 15) {
                    ran += 1;
                }
            }
            let hello = t0.elapsed().as_secs_f64() * 1000.0 / 10.0;
            step(&format!("run hello ten times: {ran} ran, {hello:.0} ms each"), up && ran == 10, &mut out);
            let before = s.bytes();
            let t0 = Instant::now();
            s.say("run spew\n");
            let done = s.until("spew: done", 120);
            let secs = t0.elapsed().as_secs_f64();
            let got = s.bytes() - before;
            step(&format!("1 MiB of output: {got} bytes in {:.2} s, {:.2} MiB/s", secs, got as f64 / secs / 1048576.0), done && got >= 1 << 20, &mut out);
            s.say("exit\n");
            step("the throughput session exited", s.ended(15).is_some_and(|st| st.success()), &mut out);
        }
        None => step("throughput session", false, &mut out),
    }
    std::thread::sleep(Duration::from_secs(4));
    type_in(b"mem\r");
    std::thread::sleep(Duration::from_secs(1));
    out
}

/// After `talk_logins`: frames, actors and domains back where they were,
/// and the trace has the login's `#logged_in` and `#ended`.
fn check_logins(out: &str) -> Result<String, String> {
    let frames = check_telnet(out)?;
    let counts: Vec<(u64, u64)> = out
        .lines()
        .filter_map(|l| l.split("mem: ").nth(1))
        .filter_map(|r| {
            let mut w = r.split(' ');
            let a = w.next()?.parse().ok()?;
            (w.next()? == "actor(s),").then_some(())?;
            Some((a, w.next()?.parse().ok()?))
        })
        .collect();
    let (Some(a), Some(b)) = (counts.first(), counts.last()) else {
        return Err("no actor and domain counts from mem".into());
    };
    if counts.len() < 2 || a != b {
        return Err(format!("actors and domains before and after: {counts:?}"));
    }
    let tag = |name: &str| format!("{:x}", abi::tag_of(name));
    let traced = |name: &str| out.lines().filter_map(|l| l.split("TRACE ").nth(1)).filter(|r| r.split(' ').nth(5) == Some(tag(name).as_str())).count();
    let (login, ended) = (traced("logged_in"), traced("ended"));
    if login == 0 || ended == 0 {
        return Err(format!("trace: {login} #logged_in, {ended} #ended"));
    }
    Ok(format!("{frames}; {} actor(s) and {} domain(s) before and after; trace: {login} #logged_in, {ended} #ended", a.0, a.1))
}

/// Two telnet sessions (SSH design, step 3). Session a looks around,
/// runs a program and exits; session b is dropped while a program runs.
/// Then the console shell's `mem` again, for `check_telnet`.
fn talk_telnet(port: u16, type_in: &mut dyn FnMut(&[u8])) -> String {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    let port = telnet_port(port);
    let mut out = String::from("\n");
    // Read until `want` shows up (or the peer closes, or 10 s pass).
    fn until(s: &mut TcpStream, seen: &mut Vec<u8>, want: &str) -> bool {
        let t0 = Instant::now();
        let mut buf = [0u8; 4096];
        while t0.elapsed() < Duration::from_secs(10) {
            if seen.windows(want.len()).any(|w| w == want.as_bytes()) {
                return true;
            }
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => break,
            }
        }
        seen.windows(want.len()).any(|w| w == want.as_bytes())
    }
    let open = || -> std::io::Result<TcpStream> {
        let s = TcpStream::connect(("127.0.0.1", port))?;
        s.set_read_timeout(Some(Duration::from_millis(200)))?;
        Ok(s)
    };
    let (Ok(mut a), Ok(mut b)) = (open(), open()) else {
        out.push_str("host: telnet: cannot connect\n");
        return out;
    };
    let (mut sa, mut sb) = (Vec::new(), Vec::new());
    let step = |name: &str, ok: bool, out: &mut String| out.push_str(&format!("host: telnet {name}{}\n", if ok { "" } else { " FAILED" }));
    step("a: greeted", until(&mut a, &mut sa, "Type help.") && until(&mut a, &mut sa, "stage> "), &mut out);
    step("b: greeted", until(&mut b, &mut sb, "Type help."), &mut out);
    // Telnet negotiation came first: IAC WILL ECHO.
    step("a: offered to echo", sa.windows(3).any(|w| w == [255, 251, 1]), &mut out);
    let _ = a.write_all(b"ls\r\n");
    step("a: ls listed the disk", until(&mut a, &mut sa, "file(s)"), &mut out);
    let _ = a.write_all(b"run hello\r\0");
    step("a: run hello ran", until(&mut a, &mut sa, "exited with code 0"), &mut out);
    let _ = a.write_all(b"revoke\r\n");
    step("a: revoke not permitted", until(&mut a, &mut sa, "revoke: not permitted"), &mut out);
    let _ = b.write_all(b"run hello\r\n");
    drop(b);
    step("b: dropped during run hello", true, &mut out);
    let _ = a.write_all(b"exit\r\n");
    let mut rest = Vec::new();
    let _ = a.set_read_timeout(Some(Duration::from_secs(10)));
    let closed = a.read_to_end(&mut rest).is_ok();
    sa.extend_from_slice(&rest);
    step("a: exit closed the connection", closed && sa.windows(3).any(|w| w == b"bye"), &mut out);
    // Let both sessions' teardown finish, then measure again.
    std::thread::sleep(Duration::from_secs(3));
    type_in(b"mem\r");
    std::thread::sleep(Duration::from_secs(1));
    out
}

/// Every frame the telnet sessions used came back: the console shell's
/// `mem` shows as many frames in use after the sessions as before.
fn check_telnet(out: &str) -> Result<String, String> {
    let frames: Vec<u64> = out
        .lines()
        .filter_map(|l| l.split("mem: kernel heap").nth(1))
        .filter_map(|r| r.split("; ").nth(1)?.split(' ').next()?.parse().ok())
        .collect();
    match (frames.first(), frames.last()) {
        (Some(a), Some(b)) if frames.len() >= 2 && b <= a => Ok(format!("frames in use: {a} before the sessions, {b} after")),
        _ => Err(format!("frames in use before and after the sessions: {frames:?}")),
    }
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

fn exit_input() -> Vec<u8> {
    // `netstat` again after the load, to see every connection gone.
    b"netstat\rexit\r".to_vec()
}

/// 1,000 connections open at once, each echoing 10 exchanges of 64 bytes;
/// then 8 connections echoing 4 KiB exchanges, more than the window, to
/// keep the bulk path honest. Afterwards the shell's `netstat` must show
/// every connection gone and every send chunk back.
fn load_echo(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    let mut out = String::from("\n");
    out.push_str(&load::run(&load::Spec::echo(port, 1000, 10, 64)).lines());
    out.push_str(&load::run(&load::Spec::echo(port, 8, 20, 4096)).lines());
    // Let the last FINs be acknowledged before the shell asks.
    std::thread::sleep(Duration::from_secs(2));
    out
}

/// The web server (direction 9b, step 3): 2,000 connections open at
/// once, each with 20 keep-alive requests for the index page, every body
/// checked; then 8 connections fetching a 20 KB file (more than one
/// connection may have unacknowledged), and `/stats`.
fn load_http(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    let port = http_port(port);
    let www = root().join("www");
    let index = std::fs::read(www.join("index.html")).expect("www/index.html");
    let big = std::fs::read(www.join("big.txt")).expect("www/big.txt");
    let mut out = String::from("\n");
    out.push_str(&load::run(&load::Spec::http(port, 2000, 20, "/", index)).lines());
    out.push_str(&load::run(&load::Spec::http(port, 8, 5, "/big.txt", big)).lines());
    match load::get(port, "/stats") {
        Ok(s) => s.lines().skip_while(|l| !l.is_empty()).skip(1).for_each(|l| out.push_str(&format!("host: stats: {l}\n"))),
        Err(e) => out.push_str(&format!("host: /stats failed: {e}\n")),
    }
    // The server closed `/stats` first: let its 2 s TIME-WAIT pass.
    std::thread::sleep(Duration::from_secs(3));
    out
}

/// The Unix socket of a raw-frame test run.
fn raw_test_socket(port: u16) -> PathBuf {
    root().join(format!("target/net-{port}.sock"))
}

/// Requests a second through raw frames at `-smp 1`, kept for the
/// `-smp 4` run to compare with.
static RAW_RATE: std::sync::Mutex<Option<f64>> = std::sync::Mutex::new(None);

/// The web server through raw frames: 2,000 connections at once, 20
/// requests each. The second run (`-smp 4`) reports its speed-up over the
/// first (`-smp 1`).
fn load_raw(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    let index = std::fs::read(root().join("www/index.html")).expect("www/index.html");
    let r = raw::run(&raw::Spec::http(raw_test_socket(port), 2000, 20, "/", Some(index)), &mut || {});
    let mut out = format!("\n{}", r.lines());
    let rate = r.exchanges as f64 / r.elapsed.as_secs_f64().max(1e-6);
    let mut first = RAW_RATE.lock().unwrap();
    match *first {
        Some(one) => out.push_str(&format!("host: raw scaling {:.2}x over the first run ({:.0}/s, now {:.0}/s)\n", rate / one, one, rate)),
        None => *first = Some(rate),
    }
    out
}

/// `www/large.txt` as kernel/build.rs makes it: 16,384 lines of 64 bytes.
fn large_file() -> Vec<u8> {
    (0..16384).flat_map(|k| format!("{k:063}\n").into_bytes()).collect()
}

/// Zero-copy files (design step 6): 500 raw-frame connections each fetch
/// the 1 MiB `large.txt`, every byte checked. Then 100 more while the
/// stack drops every 200th data segment it sends, so that retransmissions
/// read the file cache again.
fn load_large(port: u16, type_in: &mut dyn FnMut(&[u8])) -> String {
    let sock = raw_test_socket(port);
    let mut out = String::from("\n");
    for (conns, first, loss) in [(500, 0, false), (100, 500, true)] {
        if loss {
            type_in(b"netloss 200\r");
            std::thread::sleep(Duration::from_millis(500));
            out.push_str("host: now with every 200th segment lost\n");
        }
        let mut spec = raw::Spec::http(sock.clone(), conns, 1, "/large.txt", Some(large_file()));
        spec.first = first;
        spec.stall = Duration::from_secs(30);
        spec.deadline = Duration::from_secs(300);
        let t = std::time::Instant::now();
        let r = raw::run(&spec, &mut || {});
        // The run's own clock starts after the barrier, which a
        // one-request run never passes; time the whole run instead (it
        // ends with 0.5 s of waiting for the guest to fall quiet).
        let secs = t.elapsed().as_secs_f64() - 0.5;
        out.push_str(&r.lines());
        out.push_str(&format!("host: large file: {} MiB in {:.1} s, {:.0} MiB/s\n", r.answered, secs, r.answered as f64 / secs.max(1e-3)));
    }
    type_in(b"netloss 0\r");
    out
}

/// Every large body went by reference: 600 writes by reference of 1 MiB,
/// only headers copied from transmit chunks, and some retransmissions.
fn check_large(out: &str) -> Result<String, String> {
    check_mem(out)?;
    let line = out.lines().rev().find(|l| l.contains("write(s) by file-cache reference")).ok_or("no netstat line about references")?;
    let nums: Vec<u64> = line.split(|c: char| !c.is_ascii_digit()).filter_map(|w| w.parse().ok()).collect();
    let [writes, bytes, copied] = nums[..] else { return Err(format!("cannot read {line:?}")) };
    if writes < 600 || bytes < 600 * (1 << 20) || copied > 600 * 1024 {
        return Err(format!("expected 600 writes by reference of 1 MiB and only headers copied: {line:?}"));
    }
    let resent = out
        .lines()
        .rev()
        .find_map(|l| l.split(" retransmission(s)").next().filter(|_| l.contains(" retransmission(s)"))?.rsplit(' ').next()?.parse::<u64>().ok())
        .unwrap_or(0);
    if resent == 0 {
        return Err("no retransmissions, so none read the file cache".into());
    }
    Ok(format!("large: {writes} write(s) by reference, {bytes} bytes; {copied} bytes copied from transmit chunks; {resent} retransmission(s)"))
}

/// Idle connections (design step 4): 10,000 subscribe to `/events`
/// through raw frames and stay open for 60 s; then the shell's `push`
/// sends one event, which must reach every one of them.
fn load_events(port: u16, type_in: &mut dyn FnMut(&[u8])) -> String {
    let spec = raw::Spec::events(raw_test_socket(port), 10_000, Duration::from_secs(60), "hello-from-stage");
    let r = raw::run(&spec, &mut || type_in(b"push hello-from-stage\r"));
    format!("\n{}", r.lines())
}

/// Faults under load (design step 5), through raw frames. Phase 1: the
/// shell crashes web server worker 0 half way through a load; only its
/// shard's connections may fail, and only by a reset. Phase 2: the
/// restarted worker serves new connections. Phase 3: the shell crashes
/// the network card's driver half way through a load; no connection
/// fails, as TCP sends again what the old driver lost.
fn load_crash(port: u16, type_in: &mut dyn FnMut(&[u8])) -> String {
    let index = std::fs::read(root().join("www/index.html")).expect("www/index.html");
    let sock = raw_test_socket(port);
    let mut out = String::from("\nhost: phase 1, crash web during the load\n");
    let mut spec = raw::Spec::http(sock.clone(), 2000, 20, "/", Some(index.clone()));
    spec.trigger_after = Some(10_000);
    out.push_str(&raw::run(&spec, &mut || type_in(b"crash web\r")).lines());
    std::thread::sleep(Duration::from_secs(2));
    out.push_str("host: phase 2, new connections after the restart\n");
    let mut spec = raw::Spec::http(sock.clone(), 500, 5, "/", Some(index.clone()));
    spec.first = 2000;
    out.push_str(&raw::run(&spec, &mut || {}).lines());
    out.push_str("host: phase 3, crash net during the load\n");
    let mut spec = raw::Spec::http(sock, 2000, 20, "/", Some(index));
    spec.first = 2500;
    spec.trigger_after = Some(10_000);
    out.push_str(&raw::run(&spec, &mut || type_in(b"crash net\r")).lines());
    out
}

/// Phase 1 of `load_crash` lost connections only by resets, and phase 3
/// lost none.
fn check_crash(out: &str) -> Result<String, String> {
    let p1 = out.split("host: phase 1").nth(1).and_then(|s| s.split("host: phase 2").next()).ok_or("no phase 1")?;
    let p3 = out.split("host: phase 3").nth(1).ok_or("no phase 3")?;
    for l in p1.lines().filter(|l| l.contains("failed:")) {
        if !l.contains("reset by the guest") {
            return Err(format!("phase 1: {l}"));
        }
    }
    if let Some(l) = p3.lines().find(|l| l.contains("host: load") && l.contains("failed:")) {
        return Err(format!("phase 3: {l}"));
    }
    if !out.contains("the supervisor restarted web") || !out.contains("the supervisor restarted net") {
        return Err("a crash was not answered by a restart".into());
    }
    Ok("phase 1 lost connections only by resets, phase 3 none".into())
}

fn http_input() -> Vec<u8> {
    b"netstat\rmem\rexit\r".to_vec()
}

/// The kernel heap (outside the envelope pools, which keep nodes for
/// reuse) is back where it was before the load.
fn check_mem(out: &str) -> Result<String, String> {
    let heaps: Vec<&str> = out.lines().filter_map(|l| l.split("mem: kernel heap ").nth(1)).filter_map(|r| r.split(' ').next()).collect();
    match (heaps.first(), heaps.last()) {
        // A request in flight (the shell's own `mem`) may differ by a few
        // hundred bytes; a leak of anything per connection would be far
        // more.
        (Some(a), Some(b)) if heaps.len() >= 2 && b.parse::<i64>().unwrap_or(i64::MAX) <= a.parse::<i64>().unwrap_or(0) + 1024 => {
            Ok(format!("mem: kernel heap outside envelope pools {a} bytes before the load, {b} after"))
        }
        _ => Err(format!("kernel heap before and after the load: {:?}", heaps)),
    }
}

fn net_input() -> Vec<u8> {
    b"ping\rping 10.0.2.2\rnetstat\rexit\r".to_vec()
}

/// After `nc_check`: the stack's routes are all free again.
fn nc_input() -> Vec<u8> {
    b"netstat\rexit\r".to_vec()
}

/// `run nc check`, then `run nc` to a listener on the host (10.0.2.2 is
/// the host on QEMU's user network): it must send its line, print the
/// answer and close once the host has.
fn nc_check(base: u16, type_: &mut dyn FnMut(&[u8])) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    let r = (|| -> std::io::Result<String> {
        let l = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = l.local_addr()?.port();
        type_(b"run nc check\r");
        type_(format!("run nc 10.0.2.2 {port} hello from stage\r").as_bytes());
        l.set_nonblocking(true)?;
        let t0 = Instant::now();
        let s = loop {
            match l.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && t0.elapsed() < Duration::from_secs(60) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => return Err(std::io::Error::other(format!("no connection from nc: {e}"))),
            }
        };
        s.set_nonblocking(false)?;
        s.set_read_timeout(Some(Duration::from_secs(20)))?;
        let mut r = BufReader::new(s.try_clone()?);
        let mut line = String::new();
        r.read_line(&mut line)?;
        let mut w = s.try_clone()?;
        w.write_all(b"hello from the host\nbye\n")?;
        w.shutdown(std::net::Shutdown::Write)?;
        let mut rest = Vec::new();
        r.read_to_end(&mut rest).map_err(|e| std::io::Error::other(format!("waiting for nc to close: {e}")))?;
        let mut report = format!("\nhost: nc sent {:?}\nhost: nc closed its side ({} more byte(s))\n", line.trim_end(), rest.len());
        // `nc crash`: it dies with the connection open; the stack must
        // reset the connection at once, without waiting for the host.
        type_(format!("run nc crash 10.0.2.2 {port}\r").as_bytes());
        let t0 = Instant::now();
        let s = loop {
            match l.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && t0.elapsed() < Duration::from_secs(60) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => return Err(std::io::Error::other(format!("no connection from nc crash: {e}"))),
            }
        };
        s.set_nonblocking(false)?;
        s.set_read_timeout(Some(Duration::from_secs(20)))?;
        let mut r = BufReader::new(s.try_clone()?);
        let mut line = String::new();
        r.read_line(&mut line)?;
        // It dies with the connection open: the stack must reset it
        // without anything more from the host.
        let mut rest = Vec::new();
        match r.read_to_end(&mut rest) {
            // QEMU's user network turns the guest's RST into a close.
            Ok(0) => report.push_str("host: nc's connection ended after it crashed\n"),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => report.push_str("host: nc's connection ended after it crashed\n"),
            other => report.push_str(&format!("host: after nc crashed, the connection gave {other:?}\n")),
        }
        // `nc -l` (manifest `listen(7000)`): connect to it through the
        // forwarded port. slirp accepts the host's connect before the
        // guest listens, and closes it if the guest has nobody there, so
        // try until the greeting comes.
        type_(b"run nc -l\r");
        let t0 = Instant::now();
        let (s, greeting) = loop {
            if t0.elapsed() > Duration::from_secs(60) {
                return Err(std::io::Error::other("nc -l never answered"));
            }
            std::thread::sleep(Duration::from_millis(300));
            let Ok(s) = std::net::TcpStream::connect(("127.0.0.1", listen_port(base))) else { continue };
            s.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut line = String::new();
            if BufReader::new(s.try_clone()?).read_line(&mut line).is_ok_and(|n| n > 0) {
                break (s, line);
            }
        };
        report.push_str(&format!("host: nc -l said {:?}\n", greeting.trim_end()));
        let mut w = s.try_clone()?;
        w.write_all(b"hello, listener\n")?;
        w.shutdown(std::net::Shutdown::Write)?;
        let mut rest = Vec::new();
        s.set_read_timeout(Some(Duration::from_secs(20)))?;
        let _ = (&s).read_to_end(&mut rest);
        report.push_str("host: nc -l closed its side\n");
        // Give the shell a moment to print nc's last lines before netstat.
        std::thread::sleep(Duration::from_secs(1));
        Ok(report)
    })();
    r.unwrap_or_else(|e| format!("\nhost: nc failed: {e}\n"))
}

fn services_input() -> Vec<u8> {
    b"exit\n".to_vec()
}

fn amqp_input() -> Vec<u8> {
    b"exit\r".to_vec()
}

/// `demo=net amqp`: start `amqpd`, then talk AMQP 0-9-1 to it from the
/// host: a work queue, a fanout and a topic exchange.
fn amqp_check(base: u16, type_: &mut dyn FnMut(&[u8])) -> String {
    // A program that asks for service("amqp") does not start without
    // the broker.
    type_(b"run amqpcat get q\r");
    type_(b"run amqpd &\r");
    let port = amqp_port(base);
    let r = (|| -> amqp::Result<String> {
        let mut report = String::from("\n");
        let mut c = amqp::Client::connect(port, Duration::from_secs(60))?;
        report.push_str("host: amqp connection open\n");
        c.open(1)?;
        // A passive declare of a queue that does not exist closes the
        // channel with 404; the connection goes on.
        let code = c.passive(1, "nothing-here")?;
        report.push_str(&format!("host: amqp passive declare of a missing queue: {code:?}\n"));
        c.open(1)?;
        report.push_str(&amqp_work_queue(port, &mut c)?);
        report.push_str(&amqp_fanout(&mut c)?);
        report.push_str(&amqp_topic(&mut c)?);
        report.push_str(&amqp_basic(&mut c)?);
        report.push_str(&amqp_connections(port, &mut c)?);
        report.push_str(&amqp_bodies(port, &mut c)?);
        report.push_str(&amqp_native(port, &mut c, type_)?);
        report.push_str(&amqp_numbers(port)?);
        c.close()?;
        report.push_str("host: amqp connection closed\n");
        Ok(report)
    })();
    r.unwrap_or_else(|e| format!("\nhost: amqp failed: {e}\n"))
}

/// A 64 KiB body whose byte `i` is `i % 251` (as `amqpcat pub Q N #SIZE`
/// makes them).
fn amqp_pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Stage-native clients (`amqpcat`, `rt::amqp`): messages published
/// from the host reach a program, a program's reach a host consumer, a
/// 64 KiB body crosses both ways in 2 KiB events, and a program that
/// crashes gives its unacknowledged messages back.
fn amqp_native(port: u16, c: &mut amqp::Client, type_: &mut dyn FnMut(&[u8])) -> amqp::Result<String> {
    let mut report = String::new();
    for q in ["native", "nbig", "nget", "tohost", "big2", "crashq"] {
        c.queue(1, q, false)?;
    }
    for i in 0..100 {
        c.publish(1, "", "native", format!("msg {i}").as_bytes())?;
    }
    c.publish(1, "", "nbig", &amqp_pattern(65536))?;
    c.publish(1, "", "nget", b"one")?;
    for i in 0..10 {
        c.publish(1, "", "crashq", format!("crash {i}").as_bytes())?;
    }
    // The shell runs them one after the other.
    type_(b"run amqpcat sub native 100\r");
    type_(b"run amqpcat sub nbig 1\r");
    type_(b"run amqpcat get nget\r");
    type_(b"run amqpcat pub tohost 5 hello stage\r");
    type_(b"run amqpcat pub big2 1 #65536\r");
    type_(b"run amqpcat sub crashq 10 crash\r");
    let mut h = amqp::Client::connect(port, Duration::from_secs(10))?;
    h.open(1)?;
    h.consume(1, "tohost", false)?;
    let mut texts = Vec::new();
    let t0 = Instant::now();
    while texts.len() < 5 && t0.elapsed() < Duration::from_secs(60) {
        match h.delivery() {
            Ok((ch, m)) => {
                h.ack(ch, m.tag)?;
                texts.push(String::from_utf8_lossy(&m.body).into_owned());
            }
            Err(e) if e.contains("reading") => continue,
            Err(e) => return Err(e),
        }
    }
    report.push_str(&format!("host: amqp from a program: {} message(s), all \"hello stage\": {}\n", texts.len(), texts.iter().all(|t| t == "hello stage")));
    h.consume(1, "big2", false)?;
    let (ch, m) = h.delivery()?;
    h.ack(ch, m.tag)?;
    report.push_str(&format!("host: amqp 64 KiB from a program: {} bytes, intact: {}\n", m.body.len(), m.body == amqp_pattern(65536)));
    // Wait for amqpcat to take the ten and crash: then nobody consumes
    // the queue and the ten are back. (It may come and go between two
    // looks: after 5 s, ten back and no consumer will do.)
    let t0 = Instant::now();
    let mut seen = false;
    loop {
        let (messages, consumers) = c.counts(1, "crashq")?;
        seen |= consumers > 0 || messages < 10 || t0.elapsed() > Duration::from_secs(5);
        if seen && consumers == 0 && messages == 10 {
            break;
        }
        if t0.elapsed() > Duration::from_secs(60) {
            return Err(format!("crashq: {messages} messages, {consumers} consumers"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    h.consume(1, "crashq", false)?;
    let mut redelivered = 0;
    for _ in 0..10 {
        let (ch, m) = h.delivery()?;
        h.ack(ch, m.tag)?;
        redelivered += m.redelivered as usize;
    }
    report.push_str(&format!("host: amqp a program crashed with 10 unacknowledged: {redelivered} redelivered to the host\n"));
    h.close()?;
    Ok(report)
}

/// Work queue: two consumers with prefetch 1 share 1,000 messages; none
/// may be lost or delivered twice.
fn amqp_work_queue(port: u16, c: &mut amqp::Client) -> amqp::Result<String> {
    const N: usize = 1000;
    let q = c.queue(1, "work", false)?;
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let q = q.clone();
            std::thread::spawn(move || -> amqp::Result<Vec<usize>> {
                let mut w = amqp::Client::connect(port, Duration::from_secs(10))?;
                w.open(1)?;
                w.qos(1, 1)?;
                w.consume(1, &q, false)?;
                let mut got = Vec::new();
                loop {
                    let (ch, m) = w.delivery()?;
                    let body = String::from_utf8_lossy(&m.body).into_owned();
                    w.ack(ch, m.tag)?;
                    if body == "stop" {
                        break;
                    }
                    got.push(body.trim_start_matches("task ").parse::<usize>().map_err(|e| format!("{body:?}: {e}"))?);
                }
                w.close()?;
                Ok(got)
            })
        })
        .collect();
    // Let both consumers start before the messages come.
    std::thread::sleep(Duration::from_millis(1500));
    let t0 = Instant::now();
    for i in 0..N {
        c.publish(1, "", &q, format!("task {i}").as_bytes())?;
    }
    for _ in 0..2 {
        c.publish(1, "", &q, b"stop")?;
    }
    let mut counts = Vec::new();
    let mut all = Vec::new();
    for w in workers {
        let got = w.join().map_err(|_| "a consumer panicked")??;
        counts.push(got.len());
        all.extend(got);
    }
    let ms = t0.elapsed().as_millis();
    all.sort();
    let doubled = all.windows(2).filter(|w| w[0] == w[1]).count();
    all.dedup();
    let lost = N - all.len();
    Ok(format!("host: amqp work queue: {N} messages, consumers got {} and {}, {lost} lost, {doubled} doubled ({ms} ms)\n", counts[0], counts[1]))
}

/// Fanout: every bound queue gets every message.
fn amqp_fanout(c: &mut amqp::Client) -> amqp::Result<String> {
    c.exchange(1, "logs", "fanout")?;
    let qs = [c.queue(1, "", true)?, c.queue(1, "", true)?];
    for q in &qs {
        c.bind(1, q, "logs", "")?;
        c.consume(1, q, true)?;
    }
    for i in 0..10 {
        c.publish(1, "logs", "", format!("log {i}").as_bytes())?;
    }
    let mut n = 0;
    for _ in 0..20 {
        c.delivery()?;
        n += 1;
    }
    Ok(format!("host: amqp fanout: 10 messages to 2 queues, {n} delivered\n"))
}

/// Topic exchange, with the RabbitMQ tutorial's bindings.
fn amqp_topic(c: &mut amqp::Client) -> amqp::Result<String> {
    c.open(2)?;
    c.exchange(2, "topics", "topic")?;
    let a = c.queue(2, "", true)?;
    let b = c.queue(2, "", true)?;
    c.bind(2, &a, "topics", "*.orange.*")?;
    c.bind(2, &b, "topics", "*.*.rabbit")?;
    c.bind(2, &b, "topics", "lazy.#")?;
    let keys = ["quick.orange.rabbit", "lazy.orange.elephant", "quick.orange.fox", "lazy.brown.fox", "lazy.pink.rabbit", "quick.brown.fox"];
    for k in keys {
        c.publish(2, "topics", k, k.as_bytes())?;
    }
    // Consume after publishing (the queues hold them), each queue on a
    // channel of its own so the channel says which queue it came from.
    c.open(3)?;
    c.consume(2, &a, true)?;
    c.consume(3, &b, true)?;
    let (mut got_a, mut got_b) = (Vec::new(), Vec::new());
    // 3 for a, 4 for b.
    for _ in 0..7 {
        let (ch, m) = c.delivery()?;
        let k = String::from_utf8_lossy(&m.key).into_owned();
        if ch == 2 {
            got_a.push(k);
        } else {
            got_b.push(k);
        }
    }
    got_a.sort();
    got_b.sort();
    Ok(format!("host: amqp topic: *.orange.* got {}; *.*.rabbit and lazy.# got {}\n", got_a.join(" "), got_b.join(" ")))
}

/// `basic.get`, reject, nack, recover, mandatory returns and confirms.
fn amqp_basic(c: &mut amqp::Client) -> amqp::Result<String> {
    let mut out = String::new();
    c.open(4)?;
    let q = c.queue(4, "getq", false)?;
    for i in 0..3 {
        c.publish(4, "", &q, format!("get {i}").as_bytes())?;
    }
    let mut got = Vec::new();
    while let Some(m) = c.get(4, &q, false)? {
        c.ack(4, m.tag)?;
        got.push(String::from_utf8_lossy(&m.body).into_owned());
    }
    out.push_str(&format!("host: amqp get: {}, then get-empty\n", got.join(", ")));
    // Reject with requeue comes back redelivered; nack without requeue
    // drops it; recover gives back what is unacknowledged.
    c.qos(4, 1)?;
    let tag = c.consume(4, &q, false)?;
    c.publish(4, "", &q, b"again")?;
    let (_, m) = c.delivery()?;
    c.reject(4, m.tag, true)?;
    let (_, m2) = c.delivery()?;
    c.recover(4)?;
    let (_, m3) = c.delivery()?;
    c.nack(4, m3.tag, false, false)?;
    c.cancel(4, &tag)?;
    let left = c.get(4, &q, true)?.is_some();
    out.push_str(&format!("host: amqp reject: redelivered {} then {}; after recover {}; after nack the queue is empty: {}\n", m.redelivered, m2.redelivered, m3.redelivered, !left));
    // Mandatory to nowhere comes back; confirms number every publish.
    c.confirm(4)?;
    c.publish_with(4, "amq.direct", "nowhere", b"lost?", true)?;
    let (code, r) = c.returned()?;
    let p = c.expect(4, |m| matches!(m, amqp::Method::BasicAck { .. }))?;
    let Ok(amqp::Method::BasicAck { delivery_tag: first, .. }) = amqp::Method::decode(&p) else { unreachable!() };
    for i in 0..99 {
        c.publish(4, "", &q, format!("confirmed {i}").as_bytes())?;
    }
    let mut last = 0;
    for _ in 0..99 {
        let p = c.expect(4, |m| matches!(m, amqp::Method::BasicAck { .. }))?;
        if let Ok(amqp::Method::BasicAck { delivery_tag, .. }) = amqp::Method::decode(&p) {
            last = delivery_tag;
        }
    }
    out.push_str(&format!("host: amqp mandatory to nowhere: returned {code} {:?}, confirmed {first}; 99 more confirmed up to {last}\n", String::from_utf8_lossy(&r.body)));
    // Unknown exchange: the channel closes with 404.
    c.publish(4, "no-such-exchange", "", b"x")?;
    out.push_str(&format!("host: amqp publish to a missing exchange: channel closed with {}\n", c.channel_closed(4)?));
    Ok(out)
}

/// Login, exclusive and auto-delete queues, requeue when a consumer's
/// connection goes, heartbeats.
fn amqp_connections(port: u16, c: &mut amqp::Client) -> amqp::Result<String> {
    let mut out = String::new();
    let wrong = amqp::Client::connect_as(port, Duration::ZERO, "guest", "wrong", 0).err().unwrap_or_default();
    out.push_str(&format!("host: amqp wrong password: {wrong}\n"));
    c.open(5)?;
    let mine = c.queue_with(5, "mine", true, false)?;
    let mut other = amqp::Client::connect(port, Duration::from_secs(10))?;
    other.open(1)?;
    other.send(1, &amqp::Method::QueueDeclare { queue: mine.as_bytes(), passive: false, durable: false, exclusive: false, auto_delete: false, no_wait: false, arguments: amqp::Table::EMPTY })?;
    out.push_str(&format!("host: amqp another connection's exclusive queue: {}\n", other.channel_closed(1)?));
    // A consumer holds 10 messages unacknowledged and its connection
    // drops: they go to the next consumer, redelivered.
    other.open(1)?;
    let q = other.queue(1, "fragile", false)?;
    other.qos(1, 10)?;
    other.consume(1, &q, false)?;
    for i in 0..10 {
        c.publish(5, "", &q, format!("fragile {i}").as_bytes())?;
    }
    for _ in 0..10 {
        other.delivery()?;
    }
    drop(other);
    let tag = c.consume(5, &q, false)?;
    let mut redelivered = 0;
    for _ in 0..10 {
        let (ch, m) = c.delivery()?;
        redelivered += m.redelivered as u32;
        c.ack(ch, m.tag)?;
    }
    c.cancel(5, &tag)?;
    out.push_str(&format!("host: amqp a consumer's connection dropped with 10 unacknowledged: {redelivered} redelivered to the next\n"));
    // Auto-delete goes with its last consumer.
    let auto = c.queue_with(5, "auto", false, true)?;
    let tag = c.consume(5, &auto, true)?;
    c.cancel(5, &tag)?;
    let gone = c.passive(5, &auto)?;
    out.push_str(&format!("host: amqp auto-delete queue after its consumer: {gone:?}\n"));
    // Heartbeats every second: the broker sends them, and closes a
    // client that sends nothing for two intervals.
    let mut quiet = amqp::Client::connect_as(port, Duration::from_secs(10), "guest", "guest", 1)?;
    let closed = quiet.until_closed(Duration::from_secs(8));
    out.push_str(&format!("host: amqp heartbeats: {} received; a silent client closed: {closed}\n", if quiet.heartbeats > 0 { "some" } else { "none" }));
    Ok(out)
}

/// 64 KiB bodies cross, 65 KiB ones are refused, and a full store holds
/// the publisher back until a consumer makes room.
fn amqp_bodies(port: u16, c: &mut amqp::Client) -> amqp::Result<String> {
    let mut out = String::new();
    c.open(6)?;
    let q = c.queue(6, "big", false)?;
    let body: Vec<u8> = (0..65536u32).map(|i| (i * 7 % 251) as u8).collect();
    c.publish(6, "", &q, &body)?;
    let m = c.get(6, &q, true)?.ok_or("the 64 KiB message is missing")?;
    out.push_str(&format!("host: amqp 64 KiB body came back intact: {}\n", m.body == body));
    let mut more = body.clone();
    more.extend_from_slice(&[0; 1024]);
    c.publish(6, "", &q, &more)?;
    out.push_str(&format!("host: amqp 65 KiB body: channel closed with {}\n", c.channel_closed(6)?));
    // 100 messages of 60,000 bytes are 6 MB, more than the 4 MiB store.
    const N: usize = 100;
    let publisher = std::thread::spawn(move || -> amqp::Result<Duration> {
        let mut p = amqp::Client::connect(port, Duration::from_secs(10))?;
        p.open(1)?;
        p.confirm(1)?;
        let t0 = Instant::now();
        for i in 0..N {
            let mut b = vec![(i % 256) as u8; 60_000];
            b[..8].copy_from_slice(&(i as u64).to_le_bytes());
            p.publish(1, "", "big", &b)?;
        }
        for _ in 0..N {
            p.expect(1, |m| matches!(m, amqp::Method::BasicAck { .. }))?;
        }
        let t = t0.elapsed();
        p.close()?;
        Ok(t)
    });
    std::thread::sleep(Duration::from_secs(4));
    let stalled = !publisher.is_finished();
    c.open(6)?;
    c.qos(6, 4)?;
    c.consume(6, &q, false)?;
    let mut in_order = true;
    for i in 0..N {
        let (ch, m) = c.delivery()?;
        in_order &= m.body.len() == 60_000 && m.body[..8] == (i as u64).to_le_bytes();
        c.ack(ch, m.tag)?;
    }
    let t = publisher.join().map_err(|_| "the publisher panicked")??;
    out.push_str(&format!("host: amqp store full: the publisher waited for the consumer: {stalled}; {N} messages of 60,000 bytes arrived in order: {in_order} ({} ms)\n", t.as_millis()));
    Ok(out)
}

/// Numbers, not checks: publish-to-deliver latency of 64-byte messages
/// and messages a second with 1 and 4 publishers.
fn amqp_numbers(port: u16) -> amqp::Result<String> {
    let mut c = amqp::Client::connect(port, Duration::from_secs(10))?;
    c.open(1)?;
    let q = c.queue(1, "", true)?;
    c.consume(1, &q, true)?;
    let mut rtt = Vec::new();
    for _ in 0..200 {
        let t0 = Instant::now();
        c.publish(1, "", &q, &[b'x'; 64])?;
        c.delivery()?;
        rtt.push(t0.elapsed().as_micros() as u64);
    }
    rtt.sort();
    let mut out = format!("host: amqp numbers: 64-byte publish to delivery median {} us, 90th percentile {} us\n", rtt[100], rtt[180]);
    for publishers in [1usize, 4] {
        const EACH: usize = 2000;
        let total = publishers * EACH;
        let t0 = Instant::now();
        let threads: Vec<_> = (0..publishers)
            .map(|_| {
                let q = q.clone();
                std::thread::spawn(move || -> amqp::Result<()> {
                    let mut p = amqp::Client::connect(port, Duration::from_secs(10))?;
                    p.open(1)?;
                    for _ in 0..EACH {
                        p.publish(1, "", &q, &[b'y'; 64])?;
                    }
                    p.close()
                })
            })
            .collect();
        for _ in 0..total {
            c.delivery()?;
        }
        let secs = t0.elapsed().as_secs_f64();
        for t in threads {
            t.join().map_err(|_| "a publisher panicked")??;
        }
        out.push_str(&format!("host: amqp numbers: {publishers} publisher(s), {total} messages of 64 bytes: {:.0} messages/s\n", total as f64 / secs));
    }
    c.close()?;
    Ok(out)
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
    Test { args: "demo=banker", secs: 120, input: no_input, expect: "all five parts pass: true", ready: "", check: None, net: None },
    Test { args: "demo=schedule", secs: 30, input: no_input, expect: "RESULT schedule: context, latency class, suspend and resume ok: true", ready: "", check: None, net: None },
    Test { args: "demo=checkpoint", secs: 60, input: no_input, expect: "RESULT checkpoint: restored domain memory and continued state: true", ready: "", check: None, net: None },
    Test {
        args: "demo=shell trace=on",
        secs: 60,
        input: shell_input,
        expect: "still responsive|crash: the shell is still here|first primes: 2 3 5 7 11 13 17 19 23 29|exited with code 0|run: no such file|usage: run primes N|73 79 83 89 97\r|48611\r",
        ready: "stage> ",
        check: Some(check_shell),
        net: None,
    },
    Test {
        args: "demo=shell pprimes",
        secs: 240,
        input: pprimes_input,
        expect: "usage: run pprimes N|exited with code 0",
        ready: "stage> ",
        check: Some(check_pprimes),
        net: None,
    },
    Test {
        args: "demo=shell checksum",
        secs: 60,
        input: checksum_input,
        expect: "checksum: SHA256 = 2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824|checksum: SHA512 = 9b71d224bd62f3785d96d46ad3ea3d73319bfbc2890caadae2dff72519673ca72323c3d99ba5c11d7c7acc6e14b8c5da0c4663475c2e5c3adef46f73bcdec043|checksum: SHA256 = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855|checksum: SHA256 = b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9|checksum: unknown algorithm MD5|usage: run checksum ALGORITHM [MESSAGE]|exited with code 0",
        ready: "stage> ",
        check: None,
        net: None,
    },
    Test {
        args: "demo=shell notes",
        secs: 60,
        input: notes_input,
        expect: "root: run notes: grants console data dir www|root: run hello: grants console\r|no notes yet|noted (11 bytes in data/notes/notes.txt)|noted (23 bytes in data/notes/notes.txt)|- first note\r\n- second note|www (read-only): |writing to www: not permitted|notes/",
        ready: "stage> ",
        check: None,
        net: None,
    },
    Test {
        args: "demo=shell disk=keep",
        secs: 90,
        input: no_input,
        expect: "write: notes.txt now has|rm: removed scratch|cp: 1048576 byte(s) to big|rm: removed big|host: storage: after the kill, the torn copy is not on the disk|mkdir: made docs/old|write: docs/plan now has|written inside a directory|mkdir docs: it exists|rm docs: the directory is not empty|cat docs: is a directory|cat readme/x: not a directory|cd /readme: not a directory|cd /nowhere: no such file|index.html |mv: docs/plan is now docs/old/plan|mv: docs/old is now archive|mv archive archive/inner: a directory cannot move into itself|mv: keep/n is now renamed",
        ready: "stage> ",
        check: None,
        net: None,
    },
    Test {
        args: "demo=net care",
        secs: 60,
        input: newline_exit,
        expect: "console is back (restart 1)|shell is back (restart 1)|tcpip is back (restart 1)|host: supervise: console, shell and tcpip restarted; HTTP answered after the shard restart\n|supervision done",
        ready: "stage> ",
        check: None,
        net: Some(("", "stage> ", talk_supervise)),
    },
    Test {
        args: "demo=net",
        secs: 60,
        input: net_input,
        expect: "host: tcp echo ok|host: udp echo ok|host: program udp ok|host: program dns ok|udp answer from the host|nc: stage.test is 203.0.113.7|ping: reply from 10.0.2.2|1 tcp connection(s) accepted, 1 closed|bytes, routed to its own capability|1 connection(s) routed to a holder of their own, 0 route(s) in use|refused #lossy: true, answers #stats: true",
        ready: "stage> ",
        check: None,
        net: Some(("netloss 10\r", "netloss: dropping", net_check)),
    },
    Test {
        args: "demo=net load=echo",
        secs: 240,
        input: exit_input,
        expect: "host: load 1000 connection(s): 1000 answered, 1000 completed, peak 1000 open at once|host: load 8 connection(s): 8 answered, 8 completed|netstat: 0 open, at most 1000 at once|0 send chunk(s) in use|0 route(s) in use",
        ready: "stage> ",
        check: None,
        net: Some(("netstat\r", "netstat:", load_echo)),
    },
    Test {
        args: "demo=net load=http",
        secs: 300,
        input: http_input,
        expect: "host: load 2000 connection(s): 2000 answered, 2000 completed, peak 2000 open at once|host: load 8 connection(s): 8 answered, 8 completed|host: stats: requests: |netstat: 0 open|0 receive chunk(s) in use|0 send chunk(s) in use",
        ready: "stage> ",
        check: Some(check_mem),
        net: Some(("mem\r", "mem:", load_http)),
    },
    Test {
        args: "demo=net load=raw",
        secs: 300,
        input: http_input,
        expect: "host: load 2000 connection(s): 2000 answered, 2000 completed, peak 2000 open at once|netstat: 0 open|0 receive chunk(s) in use|0 send chunk(s) in use",
        ready: "stage> ",
        check: Some(check_mem),
        net: Some(("mem\r", "mem:", load_raw)),
    },
    Test {
        args: "demo=net load=raw-crash",
        secs: 600,
        input: http_input,
        expect: "host: load 500 connection(s): 500 answered, 500 completed|host: load 2000 connection(s): 2000 answered, 2000 completed|netstat: 0 open|0 receive chunk(s) in use|0 send chunk(s) in use",
        ready: "stage> ",
        check: Some(check_crash),
        net: Some(("mem\r", "mem:", load_crash)),
    },
    Test {
        args: "demo=net load=raw-large",
        secs: 600,
        input: http_input,
        expect: "host: load 500 connection(s): 500 answered, 500 completed|host: load 100 connection(s): 100 answered, 100 completed|netstat: 0 open|0 receive chunk(s) in use|0 send chunk(s) in use",
        ready: "stage> ",
        check: Some(check_large),
        net: Some(("mem\r", "mem:", load_large)),
    },
    Test {
        args: "demo=net load=raw-events",
        secs: 600,
        input: http_input,
        expect: "host: load 10000 connection(s): 10000 answered, 10000 completed, peak 10000 open at once|host: events: 10000 subscribed, held 60 s, the push reached 10000|push: sent to 10000 subscriber(s)|netstat: 0 open|0 receive chunk(s) in use|0 send chunk(s) in use",
        ready: "stage> ",
        check: Some(check_mem),
        net: Some(("mem\r", "mem:", load_events)),
    },
    // Capability manifests, `service("net")`: `nc` connects out to the
    // host through the stack capability root granted it, which refuses
    // anything but #connect and #ping.
    Test {
        args: "demo=net nc",
        secs: 150,
        input: nc_input,
        expect: "nc: the stack refused #listen: true, #lossy: true|nc: ping 10.0.2.2: |nc: connected to 10.0.2.2:|hello from the host|nc: 24 byte(s) received, the peer closed|run: nc exited with code 0|host: nc sent \"hello from stage\"|host: nc closed its side|nc: crashing with the connection open|host: nc's connection ended after it crashed|nc: the stack refused #listen on port 7001: true|root: run nc: grants console service net listen 7000|nc: listening on tcp port 7000|nc: accepted 10.0.2.2:|host: nc -l said \"hello from the listener\"|hello, listener|nc: 16 byte(s) received, the peer closed|host: nc -l closed its side|3 connection(s) routed to a holder of their own, 0 route(s) in use, 1 reset because their holder died",
        ready: "stage> ",
        check: None,
        net: Some(("", "stage> ", nc_check)),
    },
    // Traditional internet small services on shard 0 (`user/inetd`) and
    // the `ping` disk program.
    Test {
        args: "demo=net services",
        secs: 120,
        input: services_input,
        expect: "root: run ping: grants console service net|ping: PING 10.0.2.2 (10.0.2.2)|ping: 2 packets transmitted, 2 received, 0% packet loss|run: ping exited with code 0|host: services: tcp echo: echoed 11 bytes|host: services: udp echo: echoed 14 bytes|host: services: tcp discard: drained|host: services: tcp daytime: \"|host: services: tcp qotd: \"Fortune favors the bold.\"|host: services: tcp chargen: 1024 bytes of printable rows|host: services: tcp time: |host: services: tcp finger root: root's profile|host: services: tcp finger list: root, user and admin|host: services: tcp finger unknown: no such user|host: services: udp discard: no reply|host: services: udp daytime: \"|host: services: udp qotd: \"Fortune favors the bold.\"|host: services: udp chargen: |host: services: udp time: |host: services: after crash inetd: the service is back|host: services: all checks passed",
        ready: "stage> ",
        check: None,
        net: Some(("", "stage> ", services::services_check)),
    },
    // AMQP: `amqpd` (manifest `listen(5672)`) speaks AMQP 0-9-1 with
    // clients on the host.
    Test {
        args: "demo=net amqp",
        secs: 150,
        input: amqp_input,
        expect: "root: run amqpcat: service amqp not running|root: run amqpd: grants console workers timer data listen 5672 provide amqp|amqpd: listening on tcp port 5672|host: amqp connection open|host: amqp passive declare of a missing queue: Some(404)|host: amqp work queue: 1000 messages, consumers got|, 0 lost, 0 doubled|host: amqp fanout: 10 messages to 2 queues, 20 delivered|host: amqp topic: *.orange.* got lazy.orange.elephant quick.orange.fox quick.orange.rabbit; *.*.rabbit and lazy.# got lazy.brown.fox lazy.orange.elephant lazy.pink.rabbit quick.orange.rabbit|host: amqp get: get 0, get 1, get 2, then get-empty|host: amqp reject: redelivered false then true; after recover true; after nack the queue is empty: true|host: amqp mandatory to nowhere: returned 312 \"lost?\", confirmed 1; 99 more confirmed up to 100|host: amqp publish to a missing exchange: channel closed with 404|host: amqp wrong password: could not open an AMQP connection: refused with 403|host: amqp another connection's exclusive queue: 405|host: amqp a consumer's connection dropped with 10 unacknowledged: 10 redelivered to the next|host: amqp auto-delete queue after its consumer: Some(404)|host: amqp heartbeats: some received; a silent client closed: true|host: amqp 64 KiB body came back intact: true|host: amqp 65 KiB body: channel closed with 311|host: amqp store full: the publisher waited for the consumer: true; 100 messages of 60,000 bytes arrived in order: true|amqpcat: 100 message(s), 590 bytes, sum 45920, 0 redelivered|amqpcat: 1 message(s), 65536 bytes, sum 8189175, 0 redelivered|amqpcat: 3 bytes, 0 left: one|amqpcat: published 5 message(s) of 11 bytes to tohost|host: amqp from a program: 5 message(s), all \"hello stage\": true|host: amqp 64 KiB from a program: 65536 bytes, intact: true|amqpcat: 10 message(s) unacknowledged, crashing|host: amqp a program crashed with 10 unacknowledged: 10 redelivered to the host|host: amqp numbers: 4 publisher(s)|host: amqp connection closed",
        ready: "stage> ",
        check: None,
        net: Some(("", "stage> ", amqp_check)),
    },
    // AMQP durability across a broker restart (two boots on one disk).
    Test {
        args: "demo=shell amqpdurable",
        secs: 90,
        input: no_input,
        expect: "host: amqp durable: setup ok|amqpd: recovered 1 durable queue(s), 2 message(s)|host: amqp durable: durable queue held 2 messages|host: amqp durable: non-durable queue gone|host: amqp durable: two redelivered and three kept|host: amqp durable: acknowledged message gone|host: amqp durable: binding survived with four|host: amqp durable: recovered 1 durable queue(s), 2 message(s)",
        ready: "stage> ",
        check: None,
        net: None,
    },
    // SSH design, step 1: two session shells with the user profile beside
    // the console shell, ended by exit and by killing their domains.
    Test { args: "demo=sessions", secs: 90, input: no_input, expect: "sessions: all|console shell still answers", ready: "", check: None, net: None },
    // SSH design, step 4: the entropy actor on virtio-rng; two boots must
    // not start with the same bytes.
    Test {
        args: "demo=telnet",
        secs: 90,
        input: exit_input,
        expect: "host: telnet a: greeted|host: telnet a: ls listed the disk|host: telnet a: run hello ran|host: telnet a: revoke not permitted|host: telnet a: exit closed the connection|host: telnet b: dropped during run hello|telnetd: session 0 ended|telnetd: session 1 ended|6 caretaker(s) revoked, 2 domain(s) killed",
        ready: "stage> ",
        check: Some(check_telnet),
        net: Some(("mem\r", "mem: kernel heap", talk_telnet)),
    },
    Test {
        args: "demo=ssh",
        secs: 240,
        input: exit_input,
        expect: "host: ssh mlkem768x25519-sha256: key exchange|host: ssh mlkem768x25519-sha256: host key known|host: ssh mlkem768x25519-sha256: server-sig-algs|host: ssh mlkem768x25519-sha256: user authentication reached|host: ssh curve25519-sha256: key exchange|host: ssh curve25519-sha256: user authentication reached|host: ssh stranger: key refused|host: ssh a (user): logged in, prompt|host: ssh b (admin): logged in, prompt|host: ssh a (user): ls listed the disk|host: ssh a (user): run hello ran|host: ssh a (user): revoke not permitted|host: ssh a (user): names not permitted|host: ssh b (admin): names answered|host: ssh a (user): write not permitted|host: ssh b (admin): write permitted|host: ssh b (admin): revoke permitted|host: ssh a (user): ended when its connection actor was killed|host: ssh b (admin): still works after a was killed|host: ssh b (admin): exit ended the session with status 0|host: ssh idle: closed after the 30 s login grace time|did not log in within 30 s|sshd: keys exchanged (strict kex)|sshd: refused a public key that is not in authorized_keys|with the user profile|with the admin profile|actor domain killed on request|(its connection actor went down)|(the shell exited)",
        ready: "stage> ",
        check: Some(check_telnet),
        net: Some(("mem\r", "mem: kernel heap", talk_ssh)),
    },
    // SSH design, step 8: limits, trace, numbers, 100 logins.
    Test {
        args: "demo=ssh logins",
        secs: 900,
        input: exit_input,
        expect: "host: ssh logins: four half-open connections from one address are served|host: ssh logins: a fifth is closed at once|host: ssh logins: a login with the trace on|host: ssh logins: 100 logins in a row: 100 logged in and exited|host: ssh logins: run hello ten times: 10 ran|host: ssh logins: 1 MiB of output|host: ssh logins: the throughput session exited|refused: 4 not logged in from there",
        ready: "stage> ",
        check: Some(check_logins),
        net: Some(("mem\r", "mem: kernel heap", talk_logins)),
    },
    // Users across a link: local and remote namespaces, delegation and
    // revocation (see users_test).
    Test {
        args: "demo=users",
        secs: 240,
        input: no_input,
        expect: "host: users: local alice gets a per-user namespace and writes its home and data|host: users: remote alice@alpha logs in over the link with a transient local home|host: users: alpha delegates alice's home to beta|host: users: the delegated session on beta reads and writes alpha's home|host: users: undelegate revokes the mounted home and a new login gets a transient one|PASS",
        ready: "",
        check: None,
        net: None,
    },
    // Networked messages: two instances, a bridge each, root's checks
    // through the link (see link_test).
    Test {
        args: "demo=link",
        secs: 240,
        input: no_input,
        expect: "link: found the peer's lecho and fs through its registry|100 of 100 asks to the peer's lecho answered in order|hello among them: true|answered 42|the peer counted 5000|not found: true|the peer holds 0 export(s)|ended with #broken|fail with Dead: true|link: all checks passed|bridge: link lost (nothing from the peer for 5 s)|link up with beta|link up with alpha|host: link: gamma linked to beta from its shell, keys checked and sealed\n|host: link: beta's links lists gamma up\n|host: link: beta's shell listed gamma's disk with ls gamma:\n|host: link: an impostor with gamma's name and another key is refused\n|host: link: a tampered frame fails its check and ends the link\n|host: link: the tampered link reconnected as session 2 and beta's links lists it up\n|host: link: beta's shell listed alpha's disk with ls alpha:\n|host: link: beta's shell read alpha's readme with cat alpha:readme\n|host: link: cp alpha:readme copied reads back the same\n|host: link: write alpha:fromb is refused: the published fs is read-only\n",
        ready: "",
        check: None,
        net: None,
    },
    Test { args: "demo=keys", secs: 120, input: no_input, expect: "keys: all", ready: "", check: Some(check_keys), net: None },
    Test { args: "demo=entropy", secs: 120, input: no_input, expect: "entropy: all", ready: "", check: Some(check_entropy), net: None },
    // GUI design: the host checks the screen through QMP, then exits.
    Test { args: "demo=gpu", secs: 120, input: just_exit, expect: "gpu: test pattern on screen", ready: "stage> ", check: None, net: Some(("", "gpu: test pattern on screen", gui::gpu_check)) },
    Test { args: "demo=windows", secs: 120, input: just_exit, expect: "windows: all", ready: "stage> ", check: None, net: Some(("", "windows: on screen", gui::windows_check)) },
    Test { args: "demo=input", secs: 120, input: just_exit, expect: "winapp: typed hi|winapp: click at 100,100", ready: "stage> ", check: None, net: Some(("", "input: ready", gui::input_check)) },
    Test { args: "demo=winrevoke", secs: 120, input: enter, expect: "winrevoke: all|winapp: no window any more", ready: "stage> ", check: None, net: None },
    Test { args: "demo=winrestart", secs: 120, input: enter, expect: "winrestart: all|compositor is back|winapp: window reopened", ready: "stage> ", check: None, net: None },
    // Remote windows: beta's clock in alpha's window (see rwindow_test).
    Test { args: "demo=rwindow", secs: 240, input: no_input, expect: "rwindow: all|clock: a list window|clock: a tick sends|root: run clock for alpha|term: a list window|root: run term for alpha|root: run monitor for alpha|(a list window)", ready: "", check: None, net: None },
    Test { args: "demo=drawlist", secs: 120, input: enter, expect: "drawlist: all|drawlist: the list window shows the surface's pixels", ready: "stage> ", check: None, net: None },
    Test { args: "demo=embed", secs: 120, input: enter, expect: "embed: all|plugin: drawn|winapp: plugin down", ready: "stage> ", check: None, net: None },
    Test { args: "demo=term", secs: 120, input: enter, expect: "term: all|console shell still answers", ready: "stage> ", check: None, net: Some(("", "term: ready", gui::term_check)) },
    Test { args: "demo=term keymap=no", secs: 120, input: enter, expect: "term: all|console shell still answers|the Norwegian text typed came back", ready: "stage> ", check: None, net: Some(("", "term: ready", gui::term_no_check)) },
    Test { args: "demo=clock", secs: 120, input: enter, expect: "clock: all|clock: window at|clock: closed|clock: no display here|clock: a list window", ready: "stage> ", check: None, net: Some(("", "clock: ready", gui::clock_check)) },
    // The system monitor (see gui::monitor_check).
    Test { args: "demo=monitor", secs: 150, input: enter, expect: "monitor: all|monitor: window at|monitor: the trace service refused #stop|monitor: busiest domain|monitor: granted to monitor: console window observe|monitor: closed|monitor: no display here|(a list window)", ready: "stage> ", check: None, net: Some(("", "monitor: ready", gui::monitor_check)) },
    // The GUI toolkit's widget gallery (see gui::ui_check).
    Test { args: "demo=ui", secs: 150, input: enter, expect: "ui: all|gallery: window at|gallery: window reopened at|gallery: hello, again|gallery: hello, stage|gallery: shout on|gallery: level 100|gallery: picked Cherry|gallery: dot at|gallery: picked Date|gallery: quit|gallery: hello, lists|(a list window)|gallery: closed|gallery: no display here", ready: "stage> ", check: None, net: Some(("", "ui: ready", gui::ui_check)) },
    Test { args: "demo=echo", secs: 60, input: echo_input, expect: "hello stage", ready: "end with q", check: None, net: None },
];

fn main() {
    let mut argv = env::args().skip(1);
    let cmd = argv.next().unwrap_or_else(|| "help".into());
    load::raise_fd_limit();
    match cmd.as_str() {
        "font" => exit(font::main(argv)),
        "load" => exit(load::main(argv)),
        "rawload" => exit(raw::main(argv)),
        "run" => {
            let o = parse(argv);
            if let Some(n) = o.args.split(' ').find_map(|a| a.strip_prefix("name=")) {
                let _ = LINK_NAME.set(n.to_string());
            }
            let k = build_kernel(o.release);
            let raw = o.raw.then(raw_socket);
            match &raw {
                Some(p) => println!("network: frames on {} (cargo xtask rawload)", p.display()),
                None => println!(
                    "network: host port {} reaches the echo service (TCP and UDP port 7), port {} the web server, port {} SSH, port {} telnet; ports {}-{} discard, daytime, qotd, chargen, time and finger",
                    net_port(),
                    http_port(net_port()),
                    ssh_port(net_port()),
                    telnet_port(net_port()),
                    discard_port(net_port()),
                    finger_port(net_port())
                ),
            }
            // A linked or named instance (`link=`, `name=`) gets the
            // build's disk image without keeping writes, so several can
            // run at once; a listening one also gets
            // host port base+4 forwarded to its bridge's port 4433.
            let linked = o.args.split(' ').any(|a| a.starts_with("link=") || a.starts_with("name="));
            let mut extra = String::new();
            if o.args.split(' ').any(|a| a == "link=listen") {
                extra = format!(",hostfwd=tcp:127.0.0.1:{}-:4433", net_port() + 4);
                println!("link: host port {} reaches this instance's links (link connect {} in another instance's shell)", net_port() + 4, net_port() + 4);
            }
            let disk = (!linked).then(working_disk);
            let st = qemu_with(&k, o.smp, &o.args, net_port(), raw.as_ref(), disk.as_deref(), &extra).status().expect("run qemu");
            exit(st.code().unwrap_or(1));
        }
        "gdb" => {
            let o = parse(argv);
            let k = build_kernel(o.release);
            let disk = working_disk();
            let mut q = qemu(&k, o.smp, &o.args, net_port(), None, Some(&disk));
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
                    let net = t.net.map(|(pre, marker, f)| (port, pre, marker, f));
                    // A test whose arguments say `load=raw` gets the card on
                    // a socket of its own (named after the port).
                    let raw = args.contains("load=raw").then(|| raw_test_socket(port));
                    let (ok, out) = if args.contains("amqpdurable") {
                        amqp_durable_test(&k, smp, &boot, t)
                    } else if args.contains("disk=keep") {
                        storage_test(&k, smp, &boot, t)
                    } else if args.starts_with("demo=rwindow") {
                        rwindow_test(&k, smp, &boot)
                    } else if args.starts_with("demo=users") {
                        users_test(&k, smp, &boot)
                    } else if args.starts_with("demo=link") {
                        link_test(&k, smp, &boot, t)
                    } else {
                        run_with_timeout(qemu(&k, smp, &boot, port, raw.as_ref(), None), Duration::from_secs(t.secs), &(t.input)(), t.ready, net)
                    };
                    if let Some(p) = raw {
                        // That QEMU is gone: a later test may get the same
                        // port, and must not reuse its connection.
                        raw::forget(&p);
                        let _ = std::fs::remove_file(p);
                    }
                    let mut pass = ok && out.contains("PASS") && t.expect.split('|').all(|e| out.contains(e)) && !out.lines().any(|l| l.starts_with("host:") && l.ends_with(" FAILED"));
                    let checked = t.check.map(|c| c(&out));
                    pass &= !matches!(checked, Some(Err(_)));
                    println!("{} {args:<16} -smp {smp}  ({:.1}s)", if pass { "ok  " } else { "FAIL" }, t0.elapsed().as_secs_f64());
                    for line in out.lines().filter(|l| l.contains("RESULT") || l.starts_with("cp: ") || l.contains("panic") || l.starts_with("host:") || l.contains("echod:") || l.starts_with("netstat:") || (l.contains("] link: ") && !l.contains("link: up"))) {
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
            let (_, out) = run_with_timeout(qemu(&k, o.smp, "demo=shell trace=on", free_port(), None, None), Duration::from_secs(60), typed.as_bytes(), "stage> ", None);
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
            eprintln!("usage: cargo xtask run|test|gdb|trace|load [--smp N] [--release] [--args \"demo=...\"]");
            exit(2);
        }
    }
}

/// `demo=net care`: crash the console driver, the console shell and the
/// stack's first shard from the shell, then check that the web server's
/// worker reattached to the new shard and answers HTTP through the
/// preserved client capability.
fn talk_supervise(port: u16, type_: &mut dyn FnMut(&[u8])) -> String {
    use std::io::{Read, Write};
    let mut out = String::from("\n");
    let step = |name: &str, ok: bool, out: &mut String| out.push_str(&format!("host: supervise: {name}{}\n", if ok { "" } else { " FAILED" }));
    type_(b"crash console\n");
    std::thread::sleep(Duration::from_secs(3));
    type_(b"crash shell\n");
    std::thread::sleep(Duration::from_secs(5));
    type_(b"crash tcpip\n");
    let http = http_port(port);
    let mut answered = false;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        if let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", http)) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = s.write_all(b"GET / HTTP/1.0\r\nHost: stage\r\n\r\n");
            let mut buf = Vec::new();
            if s.read_to_end(&mut buf).is_ok() {
                let text = String::from_utf8_lossy(&buf);
                if text.contains("200 OK") && text.contains("Stage") {
                    answered = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    step("console, shell and tcpip restarted; HTTP answered after the shard restart", answered, &mut out);
    if answered {
        type_(b"echo supervision done\n");
    }
    out
}

/// Talk to the guest's echo service through the forwarded port: a line
/// over TCP (then close and wait for the guest to close too) and a
/// datagram over UDP. Returns what to add to the output.
fn net_check(port: u16, type_: &mut dyn FnMut(&[u8])) -> String {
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
    // A program's UDP socket: `run nc -u` sends to a host socket, which
    // answers, and `nc` prints the answer.
    let program_udp = (|| -> std::io::Result<Vec<u8>> {
        let s = UdpSocket::bind("127.0.0.1:0")?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        let host_port = s.local_addr()?.port();
        type_(format!("run nc -u 10.0.2.2 {host_port} hello from the program\r").as_bytes());
        let mut buf = [0u8; 256];
        let (n, from) = s.recv_from(&mut buf)?;
        s.send_to(b"udp answer from the host", from)?;
        Ok(buf[..n].to_vec())
    })();
    match program_udp {
        Ok(got) if got == b"hello from the program" => report.push_str("host: program udp ok\n"),
        Ok(got) => report.push_str(&format!("host: program udp returned {:?}\n", String::from_utf8_lossy(&got))),
        Err(e) => report.push_str(&format!("host: program udp failed: {e}\n")),
    }
    // A program's DNS resolver: answer its A query from a host socket.
    let program_dns = (|| -> std::io::Result<()> {
        let s = UdpSocket::bind("127.0.0.1:0")?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        let host_port = s.local_addr()?.port();
        type_(format!("run nc resolve 10.0.2.2 {host_port} stage.test\r").as_bytes());
        let mut q = [0u8; 512];
        let (n, from) = s.recv_from(&mut q)?;
        let q = &q[..n];
        let mut at = 12;
        while at < q.len() && q[at] != 0 {
            at += 1 + q[at] as usize;
        }
        let question = q.get(12..at + 5).ok_or_else(|| std::io::Error::other("malformed DNS question"))?;
        let mut reply = Vec::new();
        reply.extend_from_slice(&q[..2]);
        reply.extend_from_slice(&0x8180u16.to_be_bytes()); // response, no error
        reply.extend_from_slice(&1u16.to_be_bytes()); // one question
        reply.extend_from_slice(&1u16.to_be_bytes()); // one answer
        reply.extend_from_slice(&[0; 4]); // authority, additional
        reply.extend_from_slice(question);
        reply.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 203, 0, 113, 7]);
        s.send_to(&reply, from)?;
        Ok(())
    })();
    match program_dns {
        Ok(()) => report.push_str("host: program dns ok\n"),
        Err(e) => report.push_str(&format!("host: program dns failed: {e}\n")),
    }
    report
}

/// Run QEMU, typing `input` into the console once the kernel has printed
/// `ready` (the UART drops anything typed before its driver is up, as real
/// hardware does). Returns (exited successfully, combined output).
fn run_with_timeout(cmd: Command, limit: Duration, input: &[u8], ready: &str, net: Option<(u16, &'static str, &'static str, Talk)>) -> (bool, String) {
    run_until(cmd, limit, input, ready, net, None)
}

/// `run_with_timeout`, and if `stop` appears in the output, kill QEMU at
/// once, as if the power failed (counts as success).
fn run_until(mut cmd: Command, limit: Duration, input: &[u8], ready: &str, net: Option<(u16, &'static str, &'static str, Talk)>, stop: Option<&str>) -> (bool, String) {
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
    // Set once the host check's report is in `out` (or there will be
    // none): QEMU can exit before the check ends, when the guest's own
    // checks pass without what the host was still waiting for, and the
    // result must not be judged without the report.
    let talked = Arc::new(std::sync::atomic::AtomicBool::new(net.is_none() || input.is_empty()));
    if let Some(mut stdin) = child.stdin.take() {
        let (input, ready, out, talked) = (input.to_vec(), ready.as_bytes().to_vec(), out.clone(), talked.clone());
        std::thread::spawn(move || {
            let wait_ready = || {
                let start = Instant::now();
                while !out.lock().unwrap().windows(ready.len().max(1)).any(|w| w == ready.as_slice()) {
                    if start.elapsed() > Duration::from_secs(60) {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                true
            };
            if let Some((port, pre, marker, talk)) = net {
                // A host check with no command to type waits for its own
                // marker: the console prompt can be split by a log line
                // while the root actor is still starting devices.
                if !pre.is_empty() && !wait_ready() {
                    talked.store(true, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
                let _ = stdin.write_all(pre.as_bytes());
                let _ = stdin.flush();
                let start = Instant::now();
                while !String::from_utf8_lossy(&out.lock().unwrap()).contains(marker) && start.elapsed() < Duration::from_secs(30) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let report = talk(port, &mut |b: &[u8]| {
                    let _ = stdin.write_all(b);
                    let _ = stdin.flush();
                });
                out.lock().unwrap().extend_from_slice(report.as_bytes());
            } else if !wait_ready() {
                talked.store(true, std::sync::atomic::Ordering::SeqCst);
                return;
            }
            talked.store(true, std::sync::atomic::Ordering::SeqCst);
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
        if let Some(m) = stop {
            if String::from_utf8_lossy(&out.lock().unwrap()).contains(m) {
                let _ = child.kill();
                let _ = child.wait();
                out.lock().unwrap().extend_from_slice(b"\n<killed>");
                break true;
            }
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
    let start = Instant::now();
    while !talked.load(std::sync::atomic::Ordering::SeqCst) && start.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let talked = talked.load(std::sync::atomic::Ordering::SeqCst);
    if !talked {
        out.lock().unwrap().extend_from_slice(b"\nhost: the host check did not finish FAILED\n");
    }
    let s = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
    (ok, s)
}
