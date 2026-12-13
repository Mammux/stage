//! The GUI design's side of `cargo xtask`: QEMU's GPU and input devices,
//! a small QMP client for screendumps and injected input, and the host
//! checks of the GUI demos.
//!
//! A boot whose arguments name a GUI demo (`demo=gpu`, ...) gets a
//! virtio-gpu (1024×768), a virtio keyboard and a virtio tablet, no
//! window, and a QMP socket at `target/qmp-<port>.sock`, through which
//! its check takes screendumps and types and clicks. `gui=on` in the boot
//! arguments (`cargo xtask run --gui`) adds the same devices and shows
//! the screen in a window instead: QEMU's default display, or
//! `STAGE_DISPLAY` (for example `vnc=:0` or `sdl`).

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

/// The mode QEMU's GPU offers the guest.
pub const WIDTH: usize = 1024;
pub const HEIGHT: usize = 768;

/// Boot arguments of the demos that need the GUI devices.
const DEMOS: [&str; 7] = ["demo=gpu", "demo=windows", "demo=input", "demo=term", "demo=winrevoke", "demo=winrestart", "demo=embed"];

/// Whether a boot with these arguments needs the GUI devices, and whether
/// it shows them in a window.
pub fn wanted(args: &str) -> Option<bool> {
    let words: Vec<&str> = args.split_whitespace().collect();
    if words.contains(&"gui=on") {
        Some(true)
    } else if words.iter().any(|w| DEMOS.contains(w)) {
        Some(false)
    } else {
        None
    }
}

/// The QMP socket of the QEMU whose network uses `port`.
pub fn qmp_socket(port: u16) -> PathBuf {
    super::root().join(format!("target/qmp-{port}.sock"))
}

/// The display and devices for a boot with `args`: `-nographic` unless
/// the GUI shows in a window.
pub fn add_devices(c: &mut Command, args: &str, port: u16) {
    match wanted(args) {
        None => {
            c.arg("-nographic");
            return;
        }
        Some(true) => {
            let display = std::env::var("STAGE_DISPLAY").unwrap_or_else(|_| "default".into());
            c.args(["-display", &display, "-serial", "mon:stdio"]);
        }
        Some(false) => {
            let sock = qmp_socket(port);
            let _ = std::fs::remove_file(&sock);
            c.arg("-nographic").arg("-qmp").arg(format!("unix:{},server=on,wait=off", sock.display()));
        }
    }
    c.args(["-device", &format!("virtio-gpu-device,xres={WIDTH},yres={HEIGHT}")])
        .args(["-device", "virtio-keyboard-device", "-device", "virtio-tablet-device"]);
}

#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;
/// Never connected: QMP here goes over a Unix socket.
#[cfg(not(unix))]
type Stream = std::net::TcpStream;

#[cfg(unix)]
fn connect(path: &std::path::Path) -> std::io::Result<Stream> {
    Stream::connect(path)
}

#[cfg(not(unix))]
fn connect(_: &std::path::Path) -> std::io::Result<Stream> {
    Err(std::io::Error::other("QMP over a Unix socket needs a Unix host"))
}

/// A QMP connection.
pub struct Qmp {
    w: Stream,
    r: BufReader<Stream>,
    port: u16,
}

impl Qmp {
    /// Connect (QEMU may still be starting) and leave negotiation mode.
    pub fn connect(port: u16) -> Result<Qmp, String> {
        let path = qmp_socket(port);
        let start = Instant::now();
        let s = loop {
            match connect(&path) {
                Ok(s) => break s,
                Err(e) if start.elapsed() > Duration::from_secs(10) => return Err(format!("QMP socket {}: {e}", path.display())),
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        s.set_read_timeout(Some(Duration::from_secs(20))).map_err(|e| e.to_string())?;
        let mut q = Qmp { w: s.try_clone().map_err(|e| e.to_string())?, r: BufReader::new(s), port };
        let mut greeting = String::new();
        q.r.read_line(&mut greeting).map_err(|e| format!("QMP greeting: {e}"))?;
        q.execute(r#"{"execute":"qmp_capabilities"}"#)?;
        Ok(q)
    }

    /// Send one command and wait for its answer (skipping events).
    pub fn execute(&mut self, cmd: &str) -> Result<String, String> {
        self.w.write_all(cmd.as_bytes()).and_then(|_| self.w.write_all(b"\n")).map_err(|e| format!("QMP write: {e}"))?;
        loop {
            let mut line = String::new();
            if self.r.read_line(&mut line).map_err(|e| format!("QMP read: {e}"))? == 0 {
                return Err("QMP closed".into());
            }
            if line.contains("\"error\"") {
                return Err(format!("QMP: {}", line.trim()));
            }
            if line.contains("\"return\"") {
                return Ok(line);
            }
        }
    }

    /// The screen as QEMU shows it (without the cursor plane).
    pub fn screendump(&mut self) -> Result<Image, String> {
        let file = std::env::temp_dir().join(format!("stage-screen-{}.ppm", self.port));
        self.execute(&format!(r#"{{"execute":"screendump","arguments":{{"filename":"{}"}}}}"#, file.display()))?;
        let bytes = std::fs::read(&file).map_err(|e| format!("reading the screendump: {e}"))?;
        let _ = std::fs::remove_file(&file);
        Image::from_ppm(&bytes)
    }

    /// Move the tablet to screen pixel `x, y` (QEMU's absolute axes run
    /// from 0 to 0x7fff over the screen).
    pub fn pointer(&mut self, x: usize, y: usize) -> Result<(), String> {
        let (vx, vy) = (x * 32768 / WIDTH, (y * 32768 + HEIGHT - 1) / HEIGHT);
        self.execute(&format!(r#"{{"execute":"input-send-event","arguments":{{"events":[{{"type":"abs","data":{{"axis":"x","value":{vx}}}}},{{"type":"abs","data":{{"axis":"y","value":{vy}}}}}]}}}}"#)).map(drop)
    }

    pub fn button(&mut self, down: bool) -> Result<(), String> {
        self.execute(&format!(r#"{{"execute":"input-send-event","arguments":{{"events":[{{"type":"btn","data":{{"down":{down},"button":"left"}}}}]}}}}"#)).map(drop)
    }

    /// Press and release a key, by QEMU's name for it (`a`, `ret`, ...).
    pub fn key(&mut self, qcode: &str) -> Result<(), String> {
        for down in [true, false] {
            self.execute(&format!(r#"{{"execute":"input-send-event","arguments":{{"events":[{{"type":"key","data":{{"down":{down},"key":{{"type":"qcode","data":"{qcode}"}}}}}}]}}}}"#))?;
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// Type text: lower-case letters, digits and spaces.
    pub fn type_text(&mut self, s: &str) -> Result<(), String> {
        for ch in s.chars() {
            match ch {
                ' ' => self.key("spc")?,
                '\n' => self.key("ret")?,
                c => self.key(&c.to_string())?,
            }
        }
        Ok(())
    }

    /// Drag with the left button from one pixel to another in `steps`.
    pub fn drag(&mut self, from: (usize, usize), to: (usize, usize), steps: usize) -> Result<(), String> {
        self.pointer(from.0, from.1)?;
        self.button(true)?;
        for k in 1..=steps {
            let x = from.0 as isize + (to.0 as isize - from.0 as isize) * k as isize / steps as isize;
            let y = from.1 as isize + (to.1 as isize - from.1 as isize) * k as isize / steps as isize;
            self.pointer(x as usize, y as usize)?;
            std::thread::sleep(Duration::from_millis(20));
        }
        self.button(false)
    }

    /// Wait until `f` holds for a screendump; the last screendump.
    pub fn wait_screen(&mut self, secs: u64, f: impl Fn(&Image) -> bool) -> Result<Image, String> {
        let start = Instant::now();
        loop {
            let img = self.screendump()?;
            if f(&img) || start.elapsed() > Duration::from_secs(secs) {
                return Ok(img);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// A screendump: RGB pixels.
pub struct Image {
    pub width: usize,
    pub height: usize,
    rgb: Vec<u8>,
}

impl Image {
    /// A binary PPM (P6, maxval 255), as QEMU's screendump writes.
    pub fn from_ppm(b: &[u8]) -> Result<Image, String> {
        let mut fields = Vec::new();
        let mut i = 0;
        while fields.len() < 4 {
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            let s = i;
            while i < b.len() && !b[i].is_ascii_whitespace() {
                i += 1;
            }
            if s == i {
                return Err("short PPM header".into());
            }
            fields.push(String::from_utf8_lossy(&b[s..i]).into_owned());
        }
        if fields[0] != "P6" || fields[3] != "255" {
            return Err(format!("not a P6 PPM with maxval 255: {fields:?}"));
        }
        let (width, height): (usize, usize) = (fields[1].parse().map_err(|_| "PPM width")?, fields[2].parse().map_err(|_| "PPM height")?);
        let rgb = b.get(i + 1..i + 1 + width * height * 3).ok_or("short PPM data")?.to_vec();
        Ok(Image { width, height, rgb })
    }

    /// The pixel at `x, y` as `0xRRGGBB` (0 outside the image).
    pub fn at(&self, x: usize, y: usize) -> u32 {
        if x >= self.width || y >= self.height {
            return 0;
        }
        let o = (y * self.width + x) * 3;
        (self.rgb[o] as u32) << 16 | (self.rgb[o + 1] as u32) << 8 | self.rgb[o + 2] as u32
    }
}

/// Collects `host: <what>` lines, with ` FAILED` after the ones that fail.
pub struct Report {
    name: &'static str,
    text: String,
}

impl Report {
    pub fn new(name: &'static str) -> Report {
        Report { name, text: String::new() }
    }

    pub fn check(&mut self, what: &str, ok: bool) {
        self.text.push_str(&format!("host: {}: {what}{}\n", self.name, if ok { "" } else { " FAILED" }));
    }

    pub fn finish(self) -> String {
        self.text
    }
}

/// `demo=gpu` (step 1): the root actor's test pattern, four quadrants of
/// red, green, blue and white around a black square.
pub fn gpu_check(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    let mut r = Report::new("gpu");
    let img = Qmp::connect(port).and_then(|mut q| q.wait_screen(10, |i| i.at(WIDTH / 4, HEIGHT / 4) == 0xff0000));
    match img {
        Ok(img) => {
            r.check(&format!("the screen is {}x{}", img.width, img.height), img.width == WIDTH && img.height == HEIGHT);
            let (qx, qy) = (WIDTH / 4, HEIGHT / 4);
            let want = [(qx, qy, 0xff0000, "red"), (3 * qx, qy, 0x00ff00, "green"), (qx, 3 * qy, 0x0000ff, "blue"), (3 * qx, 3 * qy, 0xffffff, "white"), (2 * qx, 2 * qy, 0, "black")];
            for (x, y, c, name) in want {
                r.check(&format!("pixel {x},{y} is {name} (got {:06x})", img.at(x, y)), img.at(x, y) == c);
            }
        }
        Err(e) => r.check(&format!("screendump: {e}"), false),
    }
    r.finish()
}

/// `demo=windows` (step 2): after app B's domain is killed, app A's
/// window alone, focused, on the desktop. Where the compositor opens
/// windows is fixed: A's surface at 64,64 and B's at 112,104, both
/// 320 × 200.
pub fn windows_check(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    const A: u32 = 0x2878dc;
    const DESKTOP: u32 = 0x242830;
    const FOCUSED: u32 = 0x406eaa;
    let mut r = Report::new("windows");
    match Qmp::connect(port).and_then(|mut q| q.wait_screen(10, |i| i.at(122, 154) == A)) {
        Ok(img) => {
            r.check(&format!("app A's window shows at 74,114 (got {:06x})", img.at(74, 114)), img.at(74, 114) == A);
            r.check(&format!("where app B's window was, app A shows (got {:06x})", img.at(122, 154)), img.at(122, 154) == A);
            r.check(&format!("app A's title bar is focused (got {:06x})", img.at(94, 45)), img.at(94, 45) == FOCUSED);
            r.check(&format!("the desktop shows outside (got {:06x})", img.at(1000, 700)), img.at(1000, 700) == DESKTOP);
        }
        Err(e) => r.check(&format!("screendump: {e}"), false),
    }
    r.finish()
}

/// Pixels of colour `c` in a rectangle.
fn count(img: &Image, x: usize, y: usize, w: usize, h: usize, c: u32) -> usize {
    (y..y + h).flat_map(|yy| (x..x + w).map(move |xx| (xx, yy))).filter(|&(xx, yy)| img.at(xx, yy) == c).count()
}

/// `demo=input` (step 3): click in app A's window (surface at 64,64,
/// 320 × 200), type `hi` and Enter, drag the window by its title bar
/// 200 pixels right and down, and check the screen.
pub fn input_check(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    const A: u32 = 0x2878dc;
    const DESKTOP: u32 = 0x242830;
    const FOCUSED: u32 = 0x406eaa;
    let mut r = Report::new("input");
    let run = || -> Result<Image, String> {
        let mut q = Qmp::connect(port)?;
        q.pointer(164, 164)?;
        std::thread::sleep(Duration::from_millis(100));
        q.button(true)?;
        std::thread::sleep(Duration::from_millis(50));
        q.button(false)?;
        q.type_text("hi\n")?;
        // Give the app's frame time to reach the screen before the drag.
        std::thread::sleep(Duration::from_millis(300));
        q.drag((214, 54), (414, 254), 10)?;
        q.wait_screen(10, |i| i.at(264 + 300, 264 + 150) == A && i.at(70, 70) == DESKTOP)
    };
    match run() {
        Ok(img) => {
            r.check(&format!("the window moved to 264,264 (got {:06x})", img.at(264 + 300, 264 + 150)), img.at(264 + 300, 264 + 150) == A);
            r.check(&format!("where it was, the desktop shows (got {:06x})", img.at(70, 70)), img.at(70, 70) == DESKTOP);
            r.check(&format!("its title bar is focused (got {:06x})", img.at(264 + 30, 264 - 19)), img.at(264 + 30, 264 - 19) == FOCUSED);
            r.check(&format!("the click left a mark at 100,100 in the window (got {:06x})", img.at(364, 364)), img.at(364, 364) == 0);
            let ink = count(&img, 264 + 8, 264 + 40, 16, 16, 0);
            r.check(&format!("the typed text shows ({ink} dark pixels)"), ink > 20);
        }
        Err(e) => r.check(&format!("QMP: {e}"), false),
    }
    r.finish()
}

/// The guest's font (`user/rt/src/font.rs`), to read text off the screen.
#[path = "../../user/rt/src/font.rs"]
#[allow(dead_code)]
mod font;

/// Text drawn in `fg` in a grid of 8 × 16 cells from `x, y`, one line per
/// row with trailing spaces cut; `?` for a cell that is no glyph (such as
/// the cursor).
pub fn read_text(img: &Image, x: usize, y: usize, cols: usize, rows: usize, fg: u32) -> String {
    let mut s = String::new();
    for r in 0..rows {
        let mut line = String::new();
        for c in 0..cols {
            let (cx, cy) = (x + 8 * c, y + 16 * r);
            let lit = |col: usize, row: usize| cx + col < img.width && cy + row < img.height && img.at(cx + col, cy + row) == fg;
            let ch = font::GLYPHS.iter().position(|g| (0..16).all(|row| (0..8).all(|col| lit(col, row) == (g[row / 2] >> col & 1 != 0))));
            line.push(ch.map_or('?', |i| (0x20 + i as u8) as char));
        }
        s.push_str(line.trim_end());
        s.push('\n');
    }
    s
}

/// `demo=term` (step 4): type `ls`, `run hello` and `exit` into the
/// terminal window (the first window, surface at 64,64; text from 68,68,
/// 80 × 24 cells) and read each answer back off the screen.
pub fn term_check(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    let mut r = Report::new("term");
    if let Err(e) = term_steps(port, &mut r) {
        r.check(&format!("QMP: {e}"), false);
    }
    r.finish()
}

fn term_steps(port: u16, r: &mut Report) -> Result<(), String> {
    const FG: u32 = 0xdcdcdc;
    let text = |i: &Image| read_text(i, 68, 68, 80, 24, FG);
    let mut q = Qmp::connect(port)?;
    let img = q.wait_screen(20, |i| text(i).contains("stage>"))?;
    r.check("the shell's prompt shows in the window", text(&img).contains("stage>"));
    for (typed, want) in [("ls\n", "file(s)"), ("run hello\n", "exited with code 0"), ("exit\n", "[shell exited]")] {
        q.type_text(typed)?;
        let img = q.wait_screen(20, |i| text(i).contains(want))?;
        r.check(&format!("typing {:?} shows {want:?} in the window", typed.trim_end()), text(&img).contains(want));
    }
    Ok(())
}
