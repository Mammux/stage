//! The GUI design's side of `cargo xtask`: QEMU's GPU and input devices,
//! a small QMP client for screendumps and injected input, and the host
//! checks of the GUI demos.
//!
//! A boot whose arguments name a GUI demo (`demo=gpu`, ...) gets a
//! virtio-gpu (1280×1024; 480×360 for `demo=term`, too small for an
//! 80 × 24 terminal), a virtio keyboard and a virtio tablet, no
//! window, and a QMP socket at `target/qmp-<port>.sock`, through which
//! its check takes screendumps and types and clicks. `gui=on` in the boot
//! arguments (`cargo xtask run --gui`) adds the same devices and shows
//! the screen in a window instead: GTK without zoom-to-fit where QEMU has
//! it, else QEMU's default display, or `STAGE_DISPLAY` (for example
//! `vnc=:0` or `sdl`). `--gui` also boots with `screen=1280x1024`: QEMU's
//! window reports a size of its own (640×480 before the guest sets a
//! mode), and the GPU driver takes the size the boot asks for over it.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

/// The mode QEMU's GPU offers the guest.
pub const WIDTH: usize = 1280;
pub const HEIGHT: usize = 1024;

/// The mode for a boot with `args`: the size `screen=WxH` names, else
/// `demo=term` gets a screen too small for an 80 × 24 terminal
/// (`TERM_SCREEN`).
pub fn mode(args: &str) -> (usize, usize) {
    let asked = args.split_whitespace().find_map(|w| w.strip_prefix("screen=")?.split_once('x'));
    if let Some((w, h)) = asked.and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))) {
        (w, h)
    } else if args.split_whitespace().any(|w| w == "demo=term") {
        TERM_SCREEN
    } else {
        (WIDTH, HEIGHT)
    }
}

/// Boot arguments of the demos that need the GUI devices.
const DEMOS: [&str; 12] = ["demo=rwindow", "demo=gpu", "demo=windows", "demo=input", "demo=term", "demo=winrevoke", "demo=winrestart", "demo=embed", "demo=clock", "demo=drawlist", "demo=monitor", "demo=ui"];

/// Where `demo=clock`'s real-time clock starts (it runs on from there in
/// real time), so the host knows what the hands should show.
pub const CLOCK_BASE: &str = "2026-12-15T10:08:00";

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
            let display = std::env::var("STAGE_DISPLAY").unwrap_or_else(|_| default_display());
            c.args(["-display", &display, "-serial", "mon:stdio"]);
            // The clock app shows the host's local time.
            c.args(["-rtc", "base=localtime"]);
        }
        Some(false) => {
            let sock = qmp_socket(port);
            let _ = std::fs::remove_file(&sock);
            c.arg("-nographic").arg("-qmp").arg(format!("unix:{},server=on,wait=off", sock.display()));
            if args.split_whitespace().any(|w| w == "demo=clock") {
                c.args(["-rtc", &format!("base={CLOCK_BASE}")]);
            }
        }
    }
    let (w, h) = mode(args);
    c.args(["-device", &format!("virtio-gpu-device,xres={w},yres={h}")])
        .args(["-device", "virtio-keyboard-device", "-device", "virtio-tablet-device"]);
}

/// QEMU's display for `gui=on` when `STAGE_DISPLAY` names none: GTK
/// without zoom-to-fit where QEMU has GTK. GTK otherwise keeps its window
/// at 640x480 and shrinks the guest's screen into it.
fn default_display() -> String {
    let help = Command::new("qemu-system-riscv64").args(["-display", "help"]).output();
    let gtk = help.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.trim() == "gtk"));
    if gtk && !cfg!(target_os = "macos") { "gtk,zoom-to-fit=off".into() } else { "default".into() }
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
    /// The guest's keyboard layout, for [`Qmp::type_text`].
    pub layout: keymap::Layout,
    /// The screen's size, from the last screendump (for the tablet).
    size: (usize, usize),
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
        let mut q = Qmp { w: s.try_clone().map_err(|e| e.to_string())?, r: BufReader::new(s), port, layout: keymap::Layout::Us, size: (WIDTH, HEIGHT) };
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
        let img = Image::from_ppm(&bytes)?;
        self.size = (img.width, img.height);
        Ok(img)
    }

    /// Move the tablet to screen pixel `x, y` (QEMU's absolute axes run
    /// from 0 to 0x7fff over the screen, as big as the last screendump).
    pub fn pointer(&mut self, x: usize, y: usize) -> Result<(), String> {
        let (w, h) = self.size;
        // Rounded up, so that the guest's rounding down lands on the pixel.
        let (vx, vy) = ((x * 32768 + w - 1) / w, (y * 32768 + h - 1) / h);
        self.execute(&format!(r#"{{"execute":"input-send-event","arguments":{{"events":[{{"type":"abs","data":{{"axis":"x","value":{vx}}}}},{{"type":"abs","data":{{"axis":"y","value":{vy}}}}}]}}}}"#)).map(drop)
    }

    /// Move the pointer to `x, y` and click the left button there.
    pub fn click(&mut self, x: usize, y: usize) -> Result<(), String> {
        self.pointer(x, y)?;
        std::thread::sleep(Duration::from_millis(100));
        self.button(true)?;
        std::thread::sleep(Duration::from_millis(50));
        self.button(false)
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

    /// A key pressed with shift held.
    pub fn shifted(&mut self, qcode: &str) -> Result<(), String> {
        let ev = |key: &str, down: bool| format!(r#"{{"type":"key","data":{{"down":{down},"key":{{"type":"qcode","data":"{key}"}}}}}}"#);
        for events in [[ev("shift", true), ev(qcode, true)], [ev(qcode, false), ev("shift", false)]] {
            self.execute(&format!(r#"{{"execute":"input-send-event","arguments":{{"events":[{}]}}}}"#, events.join(",")))?;
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// A key pressed with Control held.
    pub fn control(&mut self, qcode: &str) -> Result<(), String> {
        let ev = |key: &str, down: bool| format!(r#"{{"type":"key","data":{{"down":{down},"key":{{"type":"qcode","data":"{key}"}}}}}}"#);
        for events in [[ev("ctrl", true), ev(qcode, true)], [ev(qcode, false), ev("ctrl", false)]] {
            self.execute(&format!(r#"{{"execute":"input-send-event","arguments":{{"events":[{}]}}}}"#, events.join(",")))?;
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// A key pressed at `level` of the layout: with nothing, shift or
    /// AltGr (QEMU's `alt_r`) held.
    pub fn chord(&mut self, qcode: &str, level: usize) -> Result<(), String> {
        match level {
            0 => self.key(qcode),
            1 => self.shifted(qcode),
            _ => {
                let ev = |key: &str, down: bool| format!(r#"{{"type":"key","data":{{"down":{down},"key":{{"type":"qcode","data":"{key}"}}}}}}"#);
                for events in [[ev("alt_r", true), ev(qcode, true)], [ev(qcode, false), ev("alt_r", false)]] {
                    self.execute(&format!(r#"{{"execute":"input-send-event","arguments":{{"events":[{}]}}}}"#, events.join(",")))?;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(())
            }
        }
    }

    /// Type text: on a US layout lower-case letters, digits, spaces, `&`
    /// and `:`; on another, any character its keys make, through dead
    /// keys where needed ([`presses`]).
    pub fn type_text(&mut self, s: &str) -> Result<(), String> {
        if self.layout != keymap::Layout::Us {
            for ch in s.chars() {
                let keys = presses(self.layout, ch).ok_or(format!("{ch:?}: no keys type it on {:?}", self.layout))?;
                for (code, level) in keys {
                    self.chord(qcode(code).ok_or(format!("key {code}: no QEMU name"))?, level)?;
                }
            }
            return Ok(());
        }
        for ch in s.chars() {
            match ch {
                ' ' => self.key("spc")?,
                '&' => self.shifted("7")?,
                ':' => self.shifted("semicolon")?,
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

    /// The image as a binary PPM.
    pub fn to_ppm(&self) -> Vec<u8> {
        let mut v = format!("P6\n{} {}\n255\n", self.width, self.height).into_bytes();
        v.extend_from_slice(&self.rgb);
        v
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

/// The guest's keyboard layouts (`user/rt/src/keymap.rs`), to type as a
/// Norwegian keyboard would.
#[path = "../../user/rt/src/keymap.rs"]
#[allow(dead_code)]
pub mod keymap;

/// The guest's UTF-8 helpers, here for their tests.
#[cfg(test)]
#[path = "../../user/rt/src/utf8.rs"]
#[allow(dead_code)]
mod utf8;

/// QEMU's name for the key with Linux key code `code`.
fn qcode(code: u64) -> Option<&'static str> {
    const ROW: [&str; 59] = [
        "", "esc", "1", "2", "3", "4", "5", "6", "7", "8", "9", "0", "minus", "equal", "backspace", "tab", "q", "w", "e", "r", "t", "y", "u", "i", "o", "p", "bracket_left", "bracket_right", "ret", "ctrl", "a", "s", "d", "f", "g", "h", "j", "k", "l", "semicolon", "apostrophe", "grave_accent", "shift", "backslash", "z", "x", "c", "v", "b", "n", "m", "comma", "dot", "slash", "shift_r", "kp_multiply", "alt", "spc", "",
    ];
    match code {
        86 => Some("less"),
        c => ROW.get(c as usize).copied().filter(|n| !n.is_empty()),
    }
}

/// The key presses (Linux key code and level: plain, shifted, AltGr) that
/// type `ch` on `layout`: one key, or a dead key and then a letter (or
/// Space, for the accent alone).
pub fn presses(layout: keymap::Layout, ch: char) -> Option<Vec<(u64, usize)>> {
    use keymap::Sym;
    let mods = [0, keymap::SHIFT, keymap::ALTGR];
    let all = || (1..=86u64).flat_map(|c| (0..3).map(move |l| (c, l)));
    let sym = |(c, l): (u64, usize)| keymap::sym(layout, c, mods[l]);
    if ch == '\n' {
        return Some(vec![(28, 0)]);
    }
    if let Some(k) = all().find(|&k| sym(k) == Sym::Char(ch)) {
        return Some(vec![k]);
    }
    for dead in all() {
        let Sym::Dead(accent) = sym(dead) else { continue };
        if accent == ch {
            return Some(vec![dead, (57, 0)]);
        }
        if let Some(base) = all().find(|&k| matches!(sym(k), Sym::Char(b) if keymap::compose(accent, b) == Some(ch))) {
            return Some(vec![dead, base]);
        }
    }
    None
}

/// The guest's font (`user/rt/src/font.rs`), to read text off the screen.
#[path = "../../user/rt/src/font.rs"]
#[allow(dead_code)]
mod font;

/// The guest's text cell, in pixels.
pub const CW: usize = font::W;
pub const CH: usize = font::H;

/// A title bar's text, above a window's surface: the compositor draws it
/// centred in the 20-pixel bar (`TITLE_H`, under a 2-pixel border).
const LABEL_DY: usize = 20 - (20 - CH) / 2;
/// The first terminal (surface at 64,64, 80 × 24 cells from 68,68): a
/// spot inside it, below and right of where the other windows open, to
/// click it back into focus.
const TERM_SPOT: (usize, usize) = (64 + 80 * CW - 40, 64 + 24 * CH - 24);

/// Text drawn in `fg` in a grid of `CW` × `CH` cells from `x, y`, one
/// line per row with trailing spaces cut; `?` for a cell that is no glyph
/// (such as the cursor). Glyphs that look alike (a no-break space and a
/// space) read as the first in the font.
pub fn read_text(img: &Image, x: usize, y: usize, cols: usize, rows: usize, fg: u32) -> String {
    let mut s = String::new();
    for r in 0..rows {
        let mut line = String::new();
        for c in 0..cols {
            let (cx, cy) = (x + CW * c, y + CH * r);
            let lit = |col: usize, row: usize| cx + col < img.width && cy + row < img.height && img.at(cx + col, cy + row) == fg;
            let fits = |g: &[u8; CH]| (0..CH).all(|row| (0..CW).all(|col| lit(col, row) == (g[row] >> col & 1 != 0)));
            let ch = match font::GLYPHS.iter().position(fits) {
                Some(i) => (0x20 + i as u8) as char,
                None => font::MORE.iter().position(fits).and_then(|i| char::from_u32(font::CODES[i] as u32)).unwrap_or('?'),
            };
            line.push(ch);
        }
        s.push_str(line.trim_end());
        s.push('\n');
    }
    s
}

/// `demo=term` (step 4), on a 480 × 360 screen (too small for 80 × 24
/// cells): type `ls`, `run hello` and `exit` into the terminal window
/// (the first window, as many cells as the root actor fits: 75 × 24,
/// kept on screen by the compositor at 20,38) and read each answer back
/// off the screen. Before `exit`, `run term 40 12 &` opens a second
/// terminal from the disk (the second window, at 112,104, focused): type
/// `exit` into it, close it with its close box, and click back into the
/// first. Then a bare `run term &`, whose 80 × 24 would not fit the
/// screen, must shrink to 75 × 24 (it opens over the first, at 20,38),
/// and is closed the same way.
pub fn term_check(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    let mut r = Report::new("term");
    if let Err(e) = term_steps(port, &mut r, keymap::Layout::Us) {
        r.check(&format!("QMP: {e}"), false);
    }
    r.finish()
}

/// `demo=term keymap=no`: the same on a Norwegian layout, every command
/// typed with its keys, and after `run hello` an `echo` of
/// `abi::boot::NORWEGIAN_TEXT` (æøå, AltGr symbols and dead keys), read
/// back off the screen in the command line and in the shell's answer.
pub fn term_no_check(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    let mut r = Report::new("term");
    if let Err(e) = term_steps(port, &mut r, keymap::Layout::No) {
        r.check(&format!("QMP: {e}"), false);
    }
    r.finish()
}

/// The screen `demo=term` gets (`mode`).
const TERM_SCREEN: (usize, usize) = (480, 360);

/// Where the compositor puts a `cols` × `rows` terminal opened as its
/// `k`th window (`compositor::place`): its surface's top left and size.
fn term_window(k: usize, cols: usize, rows: usize) -> (usize, usize, usize, usize) {
    let (sw, sh) = TERM_SCREEN;
    let (w, h) = (cols * CW + 8, rows * CH + 8);
    let x = (64 + 48 * k).min((sw - w - 2).max(2));
    let y = (64 + 40 * k).min((sh - h - 2).max(22));
    (x, y, w, h)
}

fn type_lisp(q: &mut Qmp, expression: &str) -> Result<(), String> {
    for c in expression.chars() {
        match c {
            '(' => q.shifted("9")?,
            ')' => q.shifted("0")?,
            '+' => q.shifted("equal")?,
            '-' => q.key("minus")?,
            '*' => q.shifted("8")?,
            '/' => q.key("slash")?,
            c => q.type_text(&c.to_string())?,
        }
    }
    Ok(())
}

fn term_steps(port: u16, r: &mut Report, layout: keymap::Layout) -> Result<(), String> {
    const FG: u32 = 0xdcdcdc;
    let (sw, sh) = TERM_SCREEN;
    // The root actor's grid: as many cells as fit, up to 80 x 24.
    let (cols, rows) = (((sw - 4 - 24) / CW).min(80), ((sh - 24 - 24) / CH).min(24));
    let (x1, y1, w1, h1) = term_window(0, cols, rows);
    let text = |i: &Image| read_text(i, x1 + 4, y1 + 4, cols, rows, FG);
    let back = (x1 + w1 - 40, y1 + h1 - 24);
    let mut q = Qmp::connect(port)?;
    q.layout = layout;
    let img = q.wait_screen(20, |i| text(i).contains("stage>"))?;
    r.check("the shell's prompt shows in the window", text(&img).contains("stage>"));
    for (typed, want) in [("ls\n", "file(s)"), ("run hello\n", "exited with code 0")] {
        q.type_text(typed)?;
        let img = q.wait_screen(20, |i| text(i).contains(want))?;
        r.check(&format!("typing {:?} shows {want:?} in the window", typed.trim_end()), text(&img).contains(want));
    }
    // ANSI escapes and scrollback: `spew ansi` clears and positions the
    // cursor, erases a line, writes 30 lines, then leaves a marker on row
    // 2. PageUp reaches the lines scrolled off the top; PageDown returns.
    q.type_text("run spew ansi\n")?;
    let marker = |i: &Image| text(i).contains("ansi: escapes ok") && text(i).contains("ansi line 28");
    let img = q.wait_screen(20, marker)?;
    r.check("ANSI escapes write the marker and 30 lines scroll the terminal", marker(&img));
    r.check("the alternate screen left no text on the main screen", !text(&img).contains("alternate"));
    let (cx, cy, cw, ch) = (x1 + 4, y1 + 4, cols * CW, rows * CH);
    let max_run = |want: u32| {
        let mut best = 0;
        for yy in cy..cy + ch {
            let mut run = 0;
            for xx in cx..cx + cw {
                if img.at(xx, yy) == want {
                    run += 1;
                    best = best.max(run);
                } else {
                    run = 0;
                }
            }
        }
        best
    };
    r.check("SGR colours fill a red background block", count(&img, cx, cy, cw, ch, 0xcd0000) > 200);
    r.check("SGR bold brightens green text", count(&img, cx, cy, cw, ch, 0x00ff00) > 10);
    r.check("SGR underline draws a blue line under the text", max_run(0x0000ee) >= 40);
    r.check("SGR reverse swaps the default colours", max_run(FG) >= 40);
    q.key("pgup")?;
    let history_view = |i: &Image| text(i).contains("ansi line 0") && !text(i).contains("ansi line 28");
    let img = q.wait_screen(10, history_view)?;
    r.check("PageUp scrolls into the terminal's history", history_view(&img));
    q.key("pgdn")?;
    let img = q.wait_screen(10, marker)?;
    r.check("PageDown returns to the live grid", marker(&img));
    if layout == keymap::Layout::No {
        let want = abi::boot::NORWEGIAN_TEXT;
        q.type_text(&format!("echo {want}\n"))?;
        let twice = |i: &Image| text(i).matches(want).count() >= 2;
        let img = q.wait_screen(20, twice)?;
        let _ = std::fs::write(super::root().join("target/term-no.ppm"), img.to_ppm());
        r.check(&format!("typing \"echo {want}\" on a Norwegian layout shows it, and the shell echoes it"), twice(&img));
    }
    // A second terminal, from the disk.
    let (x2, y2, w2, _) = term_window(1, 40, 12);
    let second = |i: &Image| read_text(i, x2 + 4, y2 + 4, 40, 12, FG);
    q.type_text("run term 40 12 &\n")?;
    let img = q.wait_screen(20, |i| second(i).contains("stage>"))?;
    r.check("run term 40 12 & opens a second terminal with its own shell", second(&img).contains("stage>"));
    let _ = std::fs::write(super::root().join("target/term2.ppm"), img.to_ppm());
    q.click(x2 + 100, y2 + 100)?;
    if layout == keymap::Layout::Us {
        q.type_text("lisp\n")?;
        q.wait_screen(20, |i| second(i).contains("lisp>"))?;
        type_lisp(&mut q, "(define answer 40)")?;
        q.key("ret")?;
        type_lisp(&mut q, "(+ answer 2)")?;
        q.key("ret")?;
        let answered = |i: &Image| {
            let screen = second(i);
            screen.lines().any(|line| line.trim() == "42") && screen.lines().filter(|line| !line.is_empty()).last().is_some_and(|line| line.starts_with("lisp>"))
        };
        let img = q.wait_screen(20, answered)?;
        r.check("the Lisp REPL keeps definitions between expressions", answered(&img));
        q.key("comma")?;
        q.type_text("quit\n")?;
        let returned = |i: &Image| second(i).lines().filter(|line| !line.is_empty()).last().is_some_and(|line| line.starts_with("stage>"));
        let img = q.wait_screen(20, returned)?;
        r.check("the Lisp REPL returns to the shell", returned(&img));
    }
    q.type_text("exit\n")?;
    let img = q.wait_screen(20, |i| second(i).contains("[shell exited]"))?;
    r.check("typing exit into it ends its shell", second(&img).contains("[shell exited]"));
    q.click(x2 + w2 - 10, y2 - 10)?;
    let img = q.wait_screen(20, |i| text(i).contains("run: term exited with code 0"))?;
    r.check("its close box ends it, and the first terminal's shell says so", text(&img).contains("run: term exited with code 0"));
    // A terminal of the default size, which must shrink to fit.
    q.click(back.0, back.1)?;
    let (x3, y3, w3, _) = term_window(2, cols, rows);
    let third = |i: &Image| read_text(i, x3 + 4, y3 + 4, cols, rows, FG);
    q.type_text("run term &\n")?;
    let img = q.wait_screen(20, |i| third(i).contains("Type help."))?;
    r.check(&format!("run term & opens a terminal that fits the {sw}x{sh} screen, with its own shell"), third(&img).contains("Type help.") && !third(&img).contains("ls"));
    q.type_text("exit\n")?;
    let img = q.wait_screen(20, |i| third(i).contains("[shell exited]"))?;
    r.check("typing exit into it ends its shell", third(&img).contains("[shell exited]"));
    q.click(x3 + w3 - 10, y3 - 10)?;
    let exited = |i: &Image| text(i).matches("run: term exited with code 0").count() >= 2;
    let img = q.wait_screen(20, exited)?;
    r.check("its close box ends it too", exited(&img));
    editor_steps(&mut q, r, back, cols, layout)?;
    q.click(back.0, back.1)?;
    q.type_text("exit\n")?;
    let img = q.wait_screen(20, |i| text(i).contains("[shell exited]"))?;
    r.check("typing \"exit\" shows \"[shell exited]\" in the window", text(&img).contains("[shell exited]"));
    Ok(())
}

fn editor_steps(q: &mut Qmp, r: &mut Report, back: (usize, usize), cols: usize, layout: keymap::Layout) -> Result<(), String> {
    const FG: u32 = 0xe1e1e1;
    const DIM: u32 = 0x96aabe;
    let rows = 20;
    let (x, y, _, _) = term_window(3, cols, rows + 2);
    let text = |i: &Image| read_text(i, x + 4, y + 4, cols, rows, FG);
    let status = |i: &Image| read_text(i, x + 4, y + 4 + rows * CH, cols, 1, DIM);
    q.click(back.0, back.1)?;
    q.type_text("run editor note &\n")?;
    q.wait_screen(30, |i| status(i).contains("C-x C-s save"))?;
    let first = if layout == keymap::Layout::No { "blåbær" } else { "hello" };
    q.type_text(&format!("{first}\nworld"))?;
    q.control("a")?;
    q.control("k")?;
    q.control("y")?;
    q.control("e")?;
    let img = q.wait_screen(20, |i| text(i).contains(first) && text(i).contains("world"))?;
    r.check("editor inserts text and kills and yanks a line", text(&img).contains(first) && text(&img).contains("world"));
    q.control("x")?;
    q.control("c")?;
    let img = q.wait_screen(20, |i| status(i).contains("Unsaved changes"))?;
    r.check("editor refuses to discard changes without confirmation", status(&img).contains("Unsaved changes"));
    q.control("g")?;
    q.control("x")?;
    q.control("s")?;
    let img = q.wait_screen(30, |i| status(i).contains("Saved"))?;
    r.check("editor saves its file", status(&img).contains("Saved"));
    q.control("x")?;
    q.control("c")?;
    q.click(back.0, back.1)?;
    q.type_text("run editor note &\n")?;
    let (x, y, _, _) = term_window(4, cols, rows + 2);
    let reopened = |i: &Image| read_text(i, x + 4, y + 4, cols, rows, FG);
    let reopened_status = |i: &Image| read_text(i, x + 4, y + 4 + rows * CH, cols, 1, DIM);
    q.wait_screen(20, |i| reopened_status(i).contains("C-x C-s save"))?;
    q.control("e")?;
    let img = q.wait_screen(30, |i| reopened(i).contains(first) && reopened(i).contains("world"))?;
    r.check("editor reopens the saved text", reopened(&img).contains(first) && reopened(&img).contains("world"));
    q.control("x")?;
    q.control("c")?;
    Ok(())
}

/// `demo=clock` (the clock app): type `run clock &` into the terminal;
/// the clock opens as the second window (surface at 112,104, 220 × 248,
/// the dial's centre at 110,110 in it and its readout at 78,226). Read
/// the time off the readout, check that it is the real-time clock's
/// (`CLOCK_BASE` plus the seconds since boot), that the hands point where
/// that time says, and that a second later the readout and the second
/// hand have moved. Then click the close box and read the shell's
/// `run: clock exited with code 0` in the terminal. The last screendump
/// with the clock is kept as `target/clock.ppm`.
pub fn clock_check(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    let mut r = Report::new("clock");
    if let Err(e) = clock_steps(port, &mut r) {
        r.check(&format!("QMP: {e}"), false);
    }
    r.finish()
}

/// The clock's colours (`user/clock`).
const CLOCK_HAND: u32 = 0x1c1e24;
const CLOCK_SECOND: u32 = 0xd03028;
const CLOCK_RIM: u32 = 0x181a20;
const CLOCK_TEXT: u32 = 0xdcdcdc;
/// The clock's surface on screen, and its dial's centre.
const CLOCK_X: usize = 112;
const CLOCK_Y: usize = 104;
const DIAL_C: f64 = 110.0;

/// The time on the clock's readout, as seconds since midnight.
fn clock_readout(img: &Image) -> Option<u32> {
    clock_readout_at(img, CLOCK_X, CLOCK_Y)
}

/// The same for a clock window whose surface is at `x, y`.
fn clock_readout_at(img: &Image, x: usize, y: usize) -> Option<u32> {
    let t = read_text(img, x + (220 - 8 * CW) / 2, y + 226, 8, 1, CLOCK_TEXT);
    let t = t.trim();
    let mut p = t.split(':').map(|v| v.parse::<u32>().ok());
    let (h, m, s) = (p.next()??, p.next()??, p.next()??);
    (t.len() == 8 && h < 24 && m < 60 && s < 60).then_some(h * 3600 + m * 60 + s)
}

/// The pixel `radius` from the dial's centre at `degrees` clockwise from
/// 12 o'clock.
fn on_dial(img: &Image, degrees: f64, radius: f64) -> u32 {
    let a = degrees.to_radians();
    let x = CLOCK_X as f64 + DIAL_C + radius * a.sin();
    let y = CLOCK_Y as f64 + DIAL_C - radius * a.cos();
    img.at(x.floor() as usize, y.floor() as usize)
}

/// The clock's face.
const CLOCK_FACE: u32 = 0xf8f6ee;

/// Whether a hand covers the dial `radius` from the centre at `degrees`.
/// The second hand, at `second` degrees, is drawn last and antialiased:
/// where it crosses another hand its edge blends into that hand, so near
/// it any colour but the face's counts.
fn hand_at(img: &Image, degrees: f64, radius: f64, second: f64) -> bool {
    let c = on_dial(img, degrees, radius);
    let apart = (degrees - second).rem_euclid(360.0);
    c == CLOCK_HAND || c == CLOCK_SECOND || (apart.min(360.0 - apart) < 8.0 && c != CLOCK_FACE)
}

/// Whether a pixel of colour `c` is there or next to it (a thin hand's
/// fully covered pixels need not be the one nearest the exact point).
fn near_dial(img: &Image, degrees: f64, radius: f64, c: impl Fn(u32) -> bool) -> bool {
    let a = degrees.to_radians();
    let x = (CLOCK_X as f64 + DIAL_C + radius * a.sin()).floor() as usize;
    let y = (CLOCK_Y as f64 + DIAL_C - radius * a.cos()).floor() as usize;
    (y - 1..=y + 1).any(|yy| (x - 1..=x + 1).any(|xx| c(img.at(xx, yy))))
}

fn clock_steps(port: u16, r: &mut Report) -> Result<(), String> {
    const FG: u32 = 0xdcdcdc;
    let term = |i: &Image| read_text(i, 68, 68, 80, 24, FG);
    let mut q = Qmp::connect(port)?;
    q.wait_screen(20, |i| term(i).contains("stage>"))?;
    q.type_text("run clock &\n")?;
    let img = q.wait_screen(30, |i| clock_readout(i).is_some())?;
    let Some(t) = clock_readout(&img) else {
        r.check("the clock's window shows a time", false);
        return Ok(());
    };
    let (h, m, s) = (t / 3600, t / 60 % 60, t % 60);
    r.check(&format!("the clock's window shows {h:02}:{m:02}:{s:02}"), true);
    let base = 10 * 3600 + 8 * 60;
    r.check(&format!("that is the real-time clock's time ({CLOCK_BASE} plus at most 5 minutes)"), (base..base + 300).contains(&t));
    // Hands: the hour hand turns 0.5 degrees a minute, the minute hand
    // 6 degrees a minute and 0.1 a second (in steps of 5 seconds), the
    // second hand 6 degrees a second. The second hand is drawn last, so
    // it may cover the others where they cross.
    let hour = (h % 12) as f64 * 30.0 + m as f64 * 0.5;
    let minute = m as f64 * 6.0 + (s / 5) as f64 * 0.5;
    let second = s as f64 * 6.0;
    let red = |c: u32| c == CLOCK_SECOND;
    r.check(&format!("the hour hand points at {hour} degrees"), hand_at(&img, hour, 30.0, second) && hand_at(&img, hour, 45.0, second));
    r.check(&format!("the minute hand points at {minute} degrees"), hand_at(&img, minute, 50.0, second) && hand_at(&img, minute, 70.0, second));
    r.check(&format!("the second hand points at {second} degrees"), near_dial(&img, second, 60.0, red) && near_dial(&img, second, 80.0, red));
    r.check("the dial has its rim", on_dial(&img, 45.0, 97.5) == CLOCK_RIM && on_dial(&img, 225.0, 97.5) == CLOCK_RIM);
    // Antialiased edges: the hands' sides blend into the face.
    let mut blended = 0;
    for k in 0..40 {
        let px = on_dial(&img, minute + 1.0 + k as f64 * 0.1, 60.0);
        if px != CLOCK_HAND && px != CLOCK_FACE && px != CLOCK_SECOND {
            blended += 1;
        }
    }
    r.check(&format!("the minute hand's edge is antialiased ({blended} blended pixels beside it)"), blended > 0);
    let later = q.wait_screen(5, |i| clock_readout(i).is_some_and(|u| u != t))?;
    let _ = std::fs::write(super::root().join("target/clock.ppm"), later.to_ppm());
    let moved = clock_readout(&later).unwrap_or(t);
    let second = (moved % 60) as f64 * 6.0;
    r.check(&format!("a moment later it shows {:02}:{:02}:{:02}", moved / 3600, moved / 60 % 60, moved % 60), moved != t);
    r.check("and the second hand moved with it", near_dial(&later, second, 80.0, red));
    // The close box: 17 pixels in from the outer right edge, in the
    // title bar (the surface is 220 wide).
    let (cx, cy) = (CLOCK_X + 220 + 2 - 2 - 17 + 7, CLOCK_Y - 20 - 2 + 2 + 3 + 7);
    q.pointer(cx, cy)?;
    std::thread::sleep(Duration::from_millis(100));
    q.button(true)?;
    std::thread::sleep(Duration::from_millis(50));
    q.button(false)?;
    let img = q.wait_screen(20, |i| term(i).contains("run: clock exited with code 0"))?;
    r.check("its close box ends it, and the shell says so", term(&img).contains("run: clock exited with code 0"));
    // Run it again, drawing through a list window (remote windows): a
    // second copy gets the same label and a window, which the compositor
    // opens down and to the right of the last one (48, 40 further on).
    q.type_text("run clock lists &\n")?;
    let (nx, ny) = (CLOCK_X + 48, CLOCK_Y + 40);
    let img = q.wait_screen(30, |i| clock_readout_at(i, nx, ny).is_some())?;
    r.check("run clock lists & opens the clock again, in a list window", clock_readout_at(&img, nx, ny).is_some());
    let rim = |dx: f64, dy: f64| img.at((nx as f64 + DIAL_C + dx).floor() as usize, (ny as f64 + DIAL_C + dy).floor() as usize) == CLOCK_RIM;
    let d = 97.5 * std::f64::consts::FRAC_1_SQRT_2;
    r.check("the compositor drew its dial from the draw list, rim and all", rim(d, -d) && rim(-d, d));
    let (cx, cy) = (cx + 48, cy + 40);
    q.pointer(cx, cy)?;
    std::thread::sleep(Duration::from_millis(100));
    q.button(true)?;
    std::thread::sleep(Duration::from_millis(50));
    q.button(false)?;
    let img = q.wait_screen(20, |i| clock_readout_at(i, nx, ny).is_none())?;
    r.check("and its close box ends it again", clock_readout_at(&img, nx, ny).is_none());
    Ok(())
}

/// `demo=rwindow` (remote windows, step 5), on alpha: type `beta:run
/// clock &` into the terminal. The clock runs on beta and its window
/// opens here where a local clock's would (the second window), labelled
/// `beta:clock`: read its readout, check its rim and that a moment later
/// it moved, then click its close box and read `run: clock exited with
/// code 0`. Run it again, then `lose_link` (the host kills beta's QEMU):
/// the window must close. Keeps `target/rwindow.ppm`.
/// The monitor's colours and layout (`user/monitor`).
const MON_TEXT: u32 = 0xdcdcdc;
const MON_HEAD: u32 = 0x96c8ff;
const MON_CPU: u32 = 0x60c878;
const MON_W: usize = 800;
/// Its first row of domains, and how many rows there are.
const MON_ROWS_Y: usize = 84 + MON_LH + 2;
const MON_ROWS: usize = 14;
/// Its rows are 16 pixels apart, and its columns laid out in 8-pixel
/// steps, whatever the font's cell.
const MON_LH: usize = 16;

/// The monitor's header line, for a window whose surface is at `x, y`.
fn monitor_header(img: &Image, x: usize, y: usize) -> String {
    read_text(img, x + 8, y + 4, 60, 1, MON_HEAD)
}

/// The names in the monitor's domain table.
fn monitor_names(img: &Image, x: usize, y: usize) -> Vec<String> {
    (0..MON_ROWS).map(|r| read_text(img, x + 8, y + MON_ROWS_Y + MON_LH * r, 12, 1, MON_TEXT).trim().to_string()).collect()
}

/// The `granted` column of the row named `name`, if it is in the table.
fn monitor_granted(img: &Image, x: usize, y: usize, name: &str) -> Option<String> {
    let r = monitor_names(img, x, y).iter().position(|n| n == name)?;
    Some(read_text(img, x + 8 + 67 * 8, y + MON_ROWS_Y + MON_LH * r, 31, 1, MON_TEXT).trim().to_string())
}

/// A row's CPU share as shown (`nnn%` after the bar), if it reads.
fn monitor_share(img: &Image, x: usize, y: usize, row: usize) -> Option<u32> {
    let t = read_text(img, x + 8 + 39 * 8, y + MON_ROWS_Y + MON_LH * row, 4, 1, MON_TEXT);
    t.trim().trim_end_matches('%').trim().parse().ok()
}

/// `demo=monitor` (the system monitor): type `run monitor check &` into
/// the terminal; once its window is open, the root actor runs `burn 8
/// quiet` from the console shell. The monitor opens as the second
/// window (surface at 112,104, 800 × 424): read its header (harts,
/// domains, actors, the trace on), its domain table (the kernel, root,
/// the compositor, the terminal and itself are there, and `burn` is the
/// busiest, using most of a hart; the monitor's own row says it was
/// granted `console window observe`, root's `-`) and its hart graphs (green bars). Close
/// it with its close box; `run monitor lists &` opens it again as a list
/// window, read the same way, then closed. A screendump a few seconds
/// after burn shows is kept as `target/monitor.ppm`.
pub fn monitor_check(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    let mut r = Report::new("monitor");
    if let Err(e) = monitor_steps(port, &mut r) {
        r.check(&format!("QMP: {e}"), false);
    }
    r.finish()
}

fn monitor_steps(port: u16, r: &mut Report) -> Result<(), String> {
    let term = |i: &Image| read_text(i, 68, 68, 80, 24, MON_TEXT);
    let (mx, my) = (112, 104);
    let mut q = Qmp::connect(port)?;
    q.wait_screen(20, |i| term(i).contains("stage>"))?;
    q.type_text("run monitor check &\n")?;
    let img = q.wait_screen(30, |i| monitor_header(i, mx, my).contains("domains"))?;
    let head = monitor_header(&img, mx, my);
    r.check(&format!("the monitor's window opens and reads \"{}\"", head.trim()), head.contains("harts") && head.contains("actors"));
    r.check("the snapshot turned the trace on", head.contains("trace on"));
    // A few seconds in, burn is the busiest domain.
    let img = q.wait_screen(20, |i| monitor_names(i, mx, my).first().is_some_and(|n| n == "burn") && monitor_share(i, mx, my, 0).is_some_and(|s| s >= 40))?;
    let names = monitor_names(&img, mx, my);
    let share = monitor_share(&img, mx, my, 0).unwrap_or(0);
    r.check(&format!("burn is the busiest domain, at {share}% of a hart"), names.first().is_some_and(|n| n == "burn") && share >= 40);
    let want = ["burn", "root", "kernel"];
    let missing: Vec<&str> = want.iter().copied().filter(|w| !names.iter().any(|n| n == w)).collect();
    r.check(&format!("the table names the domains, busiest first ({})", names.iter().filter(|n| !n.is_empty()).cloned().collect::<Vec<_>>().join(", ")), missing.is_empty());
    // What root granted: the monitor its manifest's window and observe,
    // burn (no manifest) its console; root's own services show `-` (in
    // a dimmer colour, so they do not read here).
    let mine = monitor_granted(&img, mx, my, "monitor");
    r.check(&format!("the monitor's row says what it was granted ({mine:?})"), mine.as_deref() == Some("console window observe"));
    let burn = monitor_granted(&img, mx, my, "burn");
    r.check(&format!("burn's row says it has its console only ({burn:?})"), burn.as_deref() == Some("console"));
    // The hart graphs: a column of green bars somewhere under the labels.
    let green = (0..MON_W).filter(|&dx| (0..30).any(|dy| img.at(mx + dx, my + 42 + dy) == MON_CPU)).count();
    r.check(&format!("the hart graphs show load ({green} columns of green)"), green > 0);
    // Let the graphs fill a little for the picture kept, then let burn end
    // before typing and clicking again.
    std::thread::sleep(Duration::from_secs(3));
    let _ = std::fs::write(super::root().join("target/monitor.ppm"), q.screendump()?.to_ppm());
    let img = q.wait_screen(20, |i| !monitor_names(i, mx, my).first().is_some_and(|n| n == "burn"))?;
    r.check("when burn ends, it leaves the top of the table", !monitor_names(&img, mx, my).first().is_some_and(|n| n == "burn"));
    // The close box: 17 pixels in from the outer right edge, in the title
    // bar.
    let close = |q: &mut Qmp, x: usize, y: usize| -> Result<(), String> {
        q.pointer(x + MON_W - 10, y - 10)?;
        std::thread::sleep(Duration::from_millis(100));
        q.button(true)?;
        std::thread::sleep(Duration::from_millis(50));
        q.button(false)
    };
    close(&mut q, mx, my)?;
    let img = q.wait_screen(20, |i| term(i).contains("run: monitor exited with code 0"))?;
    r.check("its close box ends it, and the shell says so", term(&img).contains("run: monitor exited with code 0"));
    // Again, drawing through a list window, 48, 40 further on.
    q.type_text("run monitor lists &\n")?;
    let (nx, ny) = (mx + 48, my + 40);
    let img = q.wait_screen(30, |i| monitor_header(i, nx, ny).contains("domains") && monitor_names(i, nx, ny).iter().any(|n| n == "monitor"))?;
    r.check("run monitor lists & opens it again, in a list window, with its table", monitor_header(&img, nx, ny).contains("domains") && monitor_names(&img, nx, ny).iter().any(|n| n == "monitor"));
    let _ = std::fs::write(super::root().join("target/monitor-lists.ppm"), img.to_ppm());
    close(&mut q, nx, ny)?;
    let img = q.wait_screen(20, |i| monitor_header(i, nx, ny).is_empty() || !monitor_header(i, nx, ny).contains("domains"))?;
    r.check("and its close box ends it again", !monitor_header(&img, nx, ny).contains("domains"));
    // The root actor reports as soon as it sees the window go, then waits
    // 2 s: hand this report over in that quiet second, so that it does not
    // land in the middle of the root actor's line.
    std::thread::sleep(Duration::from_secs(1));
    Ok(())
}

pub fn rwindow_check(port: u16, lose_link: &mut dyn FnMut()) -> String {
    let mut r = Report::new("rwindow");
    if let Err(e) = rwindow_steps(port, &mut r, lose_link) {
        r.check(&format!("QMP: {e}"), false);
    }
    r.finish()
}

fn rwindow_steps(port: u16, r: &mut Report, lose_link: &mut dyn FnMut()) -> Result<(), String> {
    const FG: u32 = 0xdcdcdc;
    const LABEL: u32 = 0xffdc78;
    let term = |i: &Image| read_text(i, 68, 68, 80, 24, FG);
    let mut q = Qmp::connect(port)?;
    q.wait_screen(30, |i| term(i).contains("stage>"))?;
    q.type_text("beta:run clock &\n")?;
    let img = q.wait_screen(60, |i| clock_readout(i).is_some())?;
    let Some(t) = clock_readout(&img) else {
        r.check("the remote clock's window shows a time", false);
        return Ok(());
    };
    r.check(&format!("beta's clock opens its window here, showing {:02}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60), true);
    let label = read_text(&img, CLOCK_X + 4, CLOCK_Y - LABEL_DY, 10, 1, LABEL);
    r.check(&format!("its title bar is labelled {:?}, set by this instance", label.trim()), label.trim() == "beta:clock");
    r.check("the compositor drew its dial from beta's draw lists, rim and all", on_dial(&img, 45.0, 97.5) == CLOCK_RIM && on_dial(&img, 225.0, 97.5) == CLOCK_RIM);
    let (h, m, s) = (t / 3600, t / 60 % 60, t % 60);
    let minute = m as f64 * 6.0 + (s / 5) as f64 * 0.5;
    let hour = (h % 12) as f64 * 30.0 + m as f64 * 0.5;
    let second = s as f64 * 6.0;
    r.check("and its hands", hand_at(&img, minute, 50.0, second) && hand_at(&img, hour, 30.0, second));
    let later = q.wait_screen(10, |i| clock_readout(i).is_some_and(|u| u != t))?;
    let _ = std::fs::write(super::root().join("target/rwindow.ppm"), later.to_ppm());
    r.check("a moment later it shows a later time (beta keeps drawing over the link)", clock_readout(&later).is_some_and(|u| u != t));
    // Five ticks, for beta's count of bytes a tick.
    std::thread::sleep(Duration::from_secs(5));
    let (cx, cy) = (CLOCK_X + 220 + 2 - 2 - 17 + 7, CLOCK_Y - 20 - 2 + 2 + 3 + 7);
    q.pointer(cx, cy)?;
    std::thread::sleep(Duration::from_millis(100));
    q.button(true)?;
    std::thread::sleep(Duration::from_millis(50));
    q.button(false)?;
    let img = q.wait_screen(30, |i| term(i).contains("run: clock exited with code 0"))?;
    r.check("its close box reaches the clock on beta, which exits; the shell here says so", term(&img).contains("run: clock exited with code 0"));
    // Beta's terminal, with a shell on beta, in the third window.
    let (tx, ty, tw) = (CLOCK_X + 48, CLOCK_Y + 40, 40 * CW + 8);
    let remote = |i: &Image| read_text(i, tx + 4, ty + 4, 40, 12, FG);
    q.type_text("beta:run term 40 12 &\n")?;
    let img = q.wait_screen(60, |i| remote(i).contains("stage>"))?;
    r.check("beta:run term 40 12 & opens beta's terminal here, and beta's shell greets it", remote(&img).contains("stage>"));
    let label = read_text(&img, tx + 4, ty - LABEL_DY, 9, 1, LABEL);
    r.check(&format!("its title bar is labelled {:?}", label.trim()), label.trim() == "beta:term");
    q.click(tx + 100, ty + 100)?;
    q.type_text("ls\n")?;
    let img = q.wait_screen(30, |i| remote(i).contains("file(s)"))?;
    r.check("typing ls into it lists beta's disk, drawn from beta's draw lists", remote(&img).contains("file(s)"));
    let _ = std::fs::write(super::root().join("target/rwindow-term.ppm"), img.to_ppm());
    q.type_text("exit\n")?;
    let img = q.wait_screen(30, |i| remote(i).contains("[shell exited]"))?;
    r.check("exit ends beta's shell", remote(&img).contains("[shell exited]"));
    q.click(tx + tw - 10, ty - 10)?;
    let img = q.wait_screen(30, |i| term(i).contains("run: term exited with code 0"))?;
    r.check("its close box ends the terminal on beta; the shell here says so", term(&img).contains("run: term exited with code 0"));
    // Beta's system monitor, in the fourth window: beta's harts and
    // domains, from beta's trace service, drawn here.
    q.click(TERM_SPOT.0, TERM_SPOT.1)?;
    q.type_text("beta:run monitor &\n")?;
    let (mx, my) = (CLOCK_X + 96, CLOCK_Y + 80);
    let img = q.wait_screen(60, |i| monitor_header(i, mx, my).contains("domains") && monitor_names(i, mx, my).iter().any(|n| n == "kernel"))?;
    let head = monitor_header(&img, mx, my);
    r.check(&format!("beta:run monitor & opens beta's monitor here, reading \"{}\"", head.trim()), head.contains("domains"));
    let label = read_text(&img, mx + 4, my - LABEL_DY, 12, 1, LABEL);
    r.check(&format!("its title bar is labelled {:?}", label.trim()), label.trim() == "beta:monitor");
    let names = monitor_names(&img, mx, my);
    r.check(&format!("its table lists beta's domains ({})", names.iter().filter(|n| !n.is_empty()).cloned().collect::<Vec<_>>().join(", ")), names.iter().any(|n| n == "kernel") && names.iter().any(|n| n == "root"));
    let _ = std::fs::write(super::root().join("target/rwindow-monitor.ppm"), img.to_ppm());
    q.click(mx + MON_W - 10, my - 10)?;
    let img = q.wait_screen(30, |i| term(i).contains("run: monitor exited with code 0"))?;
    r.check("its close box ends the monitor on beta; the shell here says so", term(&img).contains("run: monitor exited with code 0"));
    q.click(TERM_SPOT.0, TERM_SPOT.1)?;
    q.type_text("beta:run clock &\n")?;
    let (nx, ny) = (CLOCK_X + 144, CLOCK_Y + 120);
    let img = q.wait_screen(60, |i| clock_readout_at(i, nx, ny).is_some())?;
    r.check("beta:run clock & opens it again", clock_readout_at(&img, nx, ny).is_some());
    // Alpha's root polls the compositor's window count every 100 ms (on a
    // slow host, less often): give it time to see this window open.
    std::thread::sleep(Duration::from_secs(2));
    lose_link();
    let img = q.wait_screen(30, |i| clock_readout_at(i, nx, ny).is_none())?;
    r.check("killing beta (the link is lost) closes the window", clock_readout_at(&img, nx, ny).is_none());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character of the Norwegian test text has keys that type it,
    /// and pressing them types it.
    #[test]
    fn norwegian_text_types_back() {
        let mut k = keymap::Keys::new();
        let mods = [0, keymap::SHIFT, keymap::ALTGR];
        let mut out = String::new();
        for ch in abi::boot::NORWEGIAN_TEXT.chars() {
            for (code, level) in presses(keymap::Layout::No, ch).unwrap_or_else(|| panic!("{ch:?}")) {
                assert!(qcode(code).is_some(), "key {code}");
                out.extend(k.press(code, mods[level] | (keymap::Layout::No as u64) << keymap::LAYOUT_SHIFT).chars());
            }
        }
        assert_eq!(out, abi::boot::NORWEGIAN_TEXT);
    }

    /// The font has a glyph for every character of it.
    #[test]
    fn font_covers_norwegian_text() {
        for ch in abi::boot::NORWEGIAN_TEXT.chars() {
            assert!(font::glyph(ch).is_some(), "{ch:?}");
        }
    }
}

/// Where `text` is drawn in `fg` inside `area` (x, y, w, h) of the
/// screen, at any pixel: the top left of its first cell. Every pixel of
/// each glyph's cell must be lit exactly where the glyph is.
pub fn find_text(img: &Image, text: &str, fg: u32, area: (usize, usize, usize, usize)) -> Option<(usize, usize)> {
    let glyphs: Vec<&[u8; CH]> = text.chars().map(|c| font::glyph(c).unwrap_or(&font::GLYPHS[0])).collect();
    let (ax, ay, aw, ah) = area;
    let fits = |g: &[u8; CH], x: usize, y: usize| (0..CH).all(|row| (0..CW).all(|col| (img.at(x + col, y + row) == fg) == (g[row] >> col & 1 != 0)));
    for y in ay..(ay + ah).min(img.height.saturating_sub(CH)) {
        for x in ax..(ax + aw).min(img.width.saturating_sub(CW * glyphs.len())) {
            if glyphs.iter().enumerate().all(|(i, g)| fits(g, x + i * CW, y)) {
                return Some((x, y));
            }
        }
    }
    None
}

/// The toolkit's colours (`user/ui`, `theme`), and the compositor's
/// close box.
const UI_TEXT: u32 = 0xdcdcdc;
const UI_ACCENT: u32 = 0x406eaa;
const UI_PROGRESS: u32 = 0x54a868;
const UI_WELL: u32 = 0x1a1c22;
const CLOSE_BOX: u32 = 0xc8463c;
/// The gallery's surface: the second window, at 112,104.
const GAL_X: usize = 112;
const GAL_Y: usize = 104;

/// `demo=ui` (the GUI toolkit): type `run gallery &` into the terminal.
/// The gallery's window (surface at 112,104) opens with the keyboard in
/// its name field: type `stage` and Enter, and read `Hello, stage!` off
/// the screen. Click Shout (the greeting turns to capitals, the box
/// fills); click three quarters along the slider (its value and the
/// progress bar follow), then press End (100, a full bar); click
/// Cherry in the list (the area turns its colour and names it); click in
/// the area (a white dot there); Tab from the list to the area and
/// back with Shift+Tab, then Down (Date). Quit ends it, and the shell
/// says so. Then `run gallery lists &` opens it again as a list window:
/// type a name there too, read the greeting, and close it with its
/// close box. The screendump after the list is kept as
/// `target/gallery.ppm`.
pub fn ui_check(port: u16, _type: &mut dyn FnMut(&[u8])) -> String {
    let mut r = Report::new("ui");
    if let Err(e) = ui_steps(port, &mut r) {
        r.check(&format!("QMP: {e}"), false);
    }
    r.finish()
}

fn ui_steps(port: u16, r: &mut Report) -> Result<(), String> {
    let term = |i: &Image| read_text(i, 68, 68, 80, 24, UI_TEXT);
    let mut q = Qmp::connect(port)?;
    q.wait_screen(20, |i| term(i).contains("stage>"))?;
    q.type_text("run gallery &\n")?;
    let win = (GAL_X, GAL_Y, 700, 600);
    let img = q.wait_screen(30, |i| find_text(i, "Greet", UI_TEXT, win).is_some())?;
    let Some(greet) = find_text(&img, "Greet", UI_TEXT, win) else {
        r.check("the gallery's window opens with a Greet button", false);
        return Ok(());
    };
    r.check(&format!("the gallery's window opens, its Greet button at {},{}", greet.0, greet.1), true);
    let top = find_text(&img, "Every widget", UI_TEXT, (GAL_X, GAL_Y, 40, 40));
    r.check(&format!("its first label is at the root column's padding ({top:?})"), top == Some((GAL_X + 8, GAL_Y + 10)));
    // The name field has the keyboard.
    q.type_text("stage\n")?;
    let img = q.wait_screen(10, |i| find_text(i, "Hello, stage!", UI_TEXT, win).is_some())?;
    let hello = find_text(&img, "Hello, stage!", UI_TEXT, win);
    r.check("typing stage and Enter in the name field greets: Hello, stage!", hello.is_some());
    let Some(shout) = find_text(&img, "Shout", UI_TEXT, win) else {
        r.check("there is a Shout check box", false);
        return Ok(());
    };
    q.click(shout.0 + 6, shout.1 + 6)?;
    let img = q.wait_screen(10, |i| find_text(i, "Hello, STAGE!", UI_TEXT, win).is_some())?;
    r.check("clicking Shout shouts it: Hello, STAGE!", find_text(&img, "Hello, STAGE!", UI_TEXT, win).is_some());
    // The box is left of its text: 13 pixels and a 6-pixel gap.
    let boxc = img.at(shout.0 - 6 - 3, shout.1 + 6);
    r.check(&format!("and fills its box (got {boxc:06x})"), boxc == UI_ACCENT || boxc == 0xffffff);
    // The slider lies between the Level label and its value.
    let (Some(level), Some(value)) = (find_text(&img, "Level", UI_TEXT, win), find_text(&img, "40", UI_TEXT, win)) else {
        r.check("there is a Level slider showing 40", false);
        return Ok(());
    };
    let (x0, x1) = (level.0 + 5 * CW + 6, value.0 - 6);
    q.click(x0 + (x1 - x0) * 3 / 4, level.1 + 6)?;
    let read_value = |i: &Image| read_text(i, value.0, value.1, 3, 1, UI_TEXT).trim().parse::<i32>().ok();
    let img = q.wait_screen(10, |i| read_value(i).is_some_and(|v| v != 40))?;
    let v = read_value(&img).unwrap_or(-1);
    r.check(&format!("clicking three quarters along the slider sets it to {v}"), (65..=85).contains(&v));
    q.key("end")?;
    let img = q.wait_screen(10, |i| read_value(i) == Some(100))?;
    r.check("End takes it to 100", read_value(&img) == Some(100));
    // The progress bar, under the slider's row, follows: green to its
    // right end.
    let bar_y = level.1 + CH + 12;
    let green = (GAL_X..GAL_X + 700).filter(|&x| (bar_y..bar_y + 20).any(|y| img.at(x, y) == UI_PROGRESS)).count();
    let full = (GAL_X..GAL_X + 700).filter(|&x| (bar_y..bar_y + 20).any(|y| img.at(x, y) == UI_WELL || img.at(x, y) == UI_PROGRESS)).count();
    r.check(&format!("the progress bar follows it ({green} of {full} columns green)"), green > 100 && green + 8 >= full);
    // The list and the area.
    let Some(cherry) = find_text(&img, "Cherry", UI_TEXT, win) else {
        r.check("the list shows Cherry", false);
        return Ok(());
    };
    q.click(cherry.0 + 6, cherry.1 + 6)?;
    // The area is right of the list.
    let right = (cherry.0 + 60, GAL_Y, 600, 500);
    let img = q.wait_screen(10, |i| find_text(i, "Cherry", 0xffffff, right).is_some())?;
    let named = find_text(&img, "Cherry", 0xffffff, right);
    r.check(&format!("clicking Cherry selects it, and the area names it ({named:?})"), named.is_some());
    let Some((ax, ay)) = named.map(|(x, y)| (x - 8, y - 8)) else { return Ok(()) };
    let colour = img.at(ax + 100, ay + 60);
    r.check(&format!("and fills with Cherry's colour (got {colour:06x})"), colour == 0x961432);
    let sel = img.at(cherry.0 - 3, cherry.1 + 6);
    r.check(&format!("the list marks the selected line (got {sel:06x})"), sel == UI_ACCENT);
    q.click(ax + 120, ay + 70)?;
    let img = q.wait_screen(10, |i| i.at(ax + 120, ay + 70) == 0xffffff)?;
    r.check("clicking in the area draws a dot there", img.at(ax + 120, ay + 70) == 0xffffff);
    // The keyboard: the area has it now; Shift+Tab goes back to the list,
    // and Down picks the next line.
    q.shifted("tab")?;
    q.key("down")?;
    let img = q.wait_screen(10, |i| find_text(i, "Date", 0xffffff, right).is_some())?;
    r.check("Shift+Tab back to the list and Down pick Date", find_text(&img, "Date", 0xffffff, right).is_some());
    // Ticks: the status line counts the seconds the window is open.
    let secs = |i: &Image| {
        let (x, y) = find_text(i, "Open for ", UI_TEXT, win)?;
        read_text(i, x + 9 * CW, y, 4, 1, UI_TEXT).trim().split(' ').next()?.parse::<u32>().ok()
    };
    let first = secs(&img);
    let img = q.wait_screen(10, |i| secs(i).is_some_and(|s| Some(s) >= first.map(|f| f + 2)))?;
    r.check(&format!("the status line counts the seconds open ({first:?}, then {:?})", secs(&img)), first.is_some() && secs(&img) >= first.map(|f| f + 2));
    let _ = std::fs::write(super::root().join("target/gallery.ppm"), img.to_ppm());
    let Some(quit) = find_text(&img, "Quit", UI_TEXT, win) else {
        r.check("there is a Quit button", false);
        return Ok(());
    };
    q.click(quit.0 + 6, quit.1 + 6)?;
    let img = q.wait_screen(20, |i| term(i).contains("run: gallery exited with code 0"))?;
    r.check("Quit ends it, and the shell says so", term(&img).contains("run: gallery exited with code 0"));
    // Again, through a list window, 48, 40 further on.
    q.type_text("run gallery lists &\n")?;
    let (nx, ny) = (GAL_X + 48, GAL_Y + 40);
    let win = (nx, ny, 700, 600);
    let img = q.wait_screen(30, |i| find_text(i, "Greet", UI_TEXT, win).is_some())?;
    r.check("run gallery lists & opens it again, in a list window", find_text(&img, "Greet", UI_TEXT, win).is_some());
    q.type_text("lists\n")?;
    let img = q.wait_screen(10, |i| find_text(i, "Hello, lists!", UI_TEXT, win).is_some())?;
    r.check("the list window greets too: Hello, lists!", find_text(&img, "Hello, lists!", UI_TEXT, win).is_some());
    let _ = std::fs::write(super::root().join("target/gallery-lists.ppm"), img.to_ppm());
    // Its close box, the compositor's, in the title bar 10 pixels above
    // the surface.
    let Some(cx) = (nx..nx + 900).find(|&x| img.at(x, ny - 10) == CLOSE_BOX) else {
        r.check("the list window has a close box", false);
        return Ok(());
    };
    q.click(cx + 7, ny - 10)?;
    let img = q.wait_screen(20, |i| term(i).contains("run: gallery exited with code 0") && find_text(i, "Greet", UI_TEXT, win).is_none())?;
    r.check("and its close box ends it again", find_text(&img, "Greet", UI_TEXT, win).is_none());
    // A third time, for the root actor to restart the compositor under
    // it (it checks the rest): type a name first.
    q.type_text("run gallery lists &\n")?;
    let screen = (0, 0, WIDTH, HEIGHT);
    let img = q.wait_screen(30, |i| find_text(i, "Greet", UI_TEXT, screen).is_some())?;
    r.check("run gallery lists & opens it a third time", find_text(&img, "Greet", UI_TEXT, screen).is_some());
    q.type_text("again\n")?;
    let img = q.wait_screen(10, |i| find_text(i, "Hello, again!", UI_TEXT, screen).is_some())?;
    r.check("and it greets: Hello, again!", find_text(&img, "Hello, again!", UI_TEXT, screen).is_some());
    std::thread::sleep(Duration::from_secs(1));
    Ok(())
}
