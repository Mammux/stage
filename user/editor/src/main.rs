//! A small GUI text editor. Files are confined to data/editor.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::abi::{disk::valid_path, Delivery, Error, NO_CAP};
use rt::display::{ascii, events_cap, reopen, Display, Event, ListWindow, Queue, Surface, Window, ALT, BORDER, CTRL, TITLE_H};
use rt::exec::{sleep, Executor};
use rt::fs::FsError;
use rt::gfx::{rgb, Draw, Rect, CHAR_H, CHAR_W};
use rt::keymap::Keys;
use rt::program::{Caps, Started};
use stage_editor::{Buffer, MAX};

const EVENTS: u64 = 1 << 63 | 0xed;
const COLS: usize = 80;
const ROWS: usize = 20;
const PAD: i32 = 4;
const BG: u32 = rgb(20, 22, 27);
const FG: u32 = rgb(225, 225, 225);
const DIM: u32 = rgb(150, 170, 190);
static QUEUE: Queue = Queue::new();

struct App {
    caps: Caps,
    start: Option<Started>,
    buffer: Buffer,
    keys: Keys,
    surface: Option<Surface>,
    list: Option<ListWindow>,
    window: Option<Window>,
    cols: usize,
    rows: usize,
    top: usize,
    left: usize,
    shown: u32,
    events: u64,
    dirty: bool,
    painting: bool,
    saving: bool,
    prefix: bool,
    confirm: bool,
    focused: bool,
    status: &'static str,
}

static mut APP: App = App {
    caps: Caps::new(), start: None, buffer: Buffer::new(), keys: Keys::new(),
    surface: None, list: None, window: None, cols: COLS, rows: ROWS,
    top: 0, left: 0, shown: 0, events: 0, dirty: false, painting: false,
    saving: false, prefix: false, confirm: false, focused: false,
    status: "C-x C-s save  C-x C-c quit",
};
static mut EXEC: Executor<4, 256> = Executor::new();
static mut SAVE: [u8; MAX] = [0; MAX];

// A frame is frozen before drawing; input can change the buffer while its
// rows are sent to the compositor.
struct Snapshot {
    lines: [[u8; COLS * 4]; ROWS],
    lens: [usize; ROWS],
    cursor: (usize, usize),
    focused: bool,
    status: [u8; COLS * 4],
    status_len: usize,
}
static mut SNAP: Snapshot = Snapshot {
    lines: [[0; COLS * 4]; ROWS], lens: [0; ROWS], cursor: (0, 0),
    focused: false, status: [0; COLS * 4], status_len: 0,
};

fn app() -> &'static mut App { unsafe { &mut *core::ptr::addr_of_mut!(APP) } }
fn exec() -> &'static mut Executor<4, 256> { unsafe { &mut *core::ptr::addr_of_mut!(EXEC) } }
fn save_buf() -> &'static mut [u8; MAX] { unsafe { &mut *core::ptr::addr_of_mut!(SAVE) } }
fn snap() -> &'static mut Snapshot { unsafe { &mut *core::ptr::addr_of_mut!(SNAP) } }
fn width() -> u32 { (app().cols as i32 * CHAR_W + 2 * PAD) as u32 }
fn height() -> u32 { ((app().rows + 2) as i32 * CHAR_H + 2 * PAD) as u32 }

fn name() -> &'static str {
    app().start.as_ref().and_then(|s| s.args.words().next()).unwrap_or("")
}

fn finish(code: u64) -> ! {
    let a = app();
    if let Some(w) = a.window.take() { w.close(); }
    if let Some(s) = a.surface.take() { let _ = rt::drop_cap(s.buf); }
    let g = a.caps.gui;
    for c in [a.caps.data, g.display, g.memory, g.timer, g.domain, g.me] {
        if c != NO_CAP { let _ = rt::drop_cap(c); }
    }
    if let Some(s) = a.start.take() {
        if s.reply != NO_CAP { let _ = s.exit(code); }
        let _ = rt::drop_cap(s.console.0);
    }
    rt::exit()
}

fn report(message: &str) {
    if let Some(mut start) = app().start {
        let _ = write!(start.console, "editor: {}\r\n", message);
    }
}

async fn load() -> Result<(), &'static str> {
    let Some(fs) = app().caps.data() else { return Err("no data directory"); };
    let file = match fs.open(name().as_bytes()).await {
        Ok(f) => f,
        Err(FsError::NotFound) => return Ok(()),
        Err(_) => return Err("cannot open file"),
    };
    if file.size > MAX as u64 { return Err("file exceeds 8192 bytes"); }
    let mut n = 0;
    while n < file.size as usize {
        let got = fs.read(file, n as u64, &mut app().buffer.bytes[n..]).await.map_err(|_| "cannot read file")?;
        if got == 0 { return Err("short read"); }
        n += got;
    }
    if !app().buffer.set_loaded(n) { return Err("file is not UTF-8"); }
    Ok(())
}

async fn save() {
    let a = app();
    let len = a.buffer.len;
    let revision = a.buffer.revision;
    save_buf()[..len].copy_from_slice(&a.buffer.bytes[..len]);
    let Some(fs) = a.caps.data() else {
        a.saving = false;
        a.status = "Save failed: no data directory";
        changed();
        return;
    };
    let result: Result<(), FsError> = async {
        let mut writer = fs.create(name().as_bytes()).await?;
        for chunk in save_buf()[..len].chunks(rt::abi::PAYLOAD_MAX) {
            writer.write(chunk).await?;
        }
        writer.commit().await?;
        Ok(())
    }.await;
    let a = app();
    a.saving = false;
    match result {
        Ok(()) => {
            a.buffer.saved = revision;
            a.status = if a.buffer.dirty() { "Saved; newer changes remain" } else { "Saved" };
        }
        Err(e) => {
            if let Some(mut start) = a.start {
                let _ = write!(start.console, "editor: save failed: {:?}\r\n", e);
            }
            a.status = "Save failed; see terminal";
        }
    }
    changed();
}

fn request_save() {
    let a = app();
    if a.saving {
        a.status = "Save already in progress";
    } else {
        a.saving = true;
        a.status = "Saving...";
        if exec().spawn(save()).is_err() {
            app().saving = false;
            app().status = "Cannot start save";
        }
    }
}

fn quit() {
    let a = app();
    if a.saving {
        a.status = "Save in progress";
    } else if a.buffer.dirty() && !a.confirm {
        a.confirm = true;
        a.status = "Unsaved changes: quit again to discard, C-g to cancel";
    } else {
        finish(0);
    }
}

struct Text<'a> { out: &'a mut [u8], len: usize }
impl Write for Text<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = rt::utf8::floor(s.as_bytes(), self.out.len() - self.len).len();
        self.out[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

fn snapshot() {
    let a = app();
    let s = snap();
    let b = &a.buffer;
    let before = &b.text()[..b.pos];
    let row = before.bytes().filter(|&c| c == b'\n').count();
    let col = before.rsplit('\n').next().unwrap_or("").chars().count();
    if row < a.top { a.top = row; }
    if row >= a.top + a.rows { a.top = row + 1 - a.rows; }
    if col < a.left { a.left = col; }
    if col >= a.left + a.cols { a.left = col + 1 - a.cols; }
    s.cursor = (row - a.top, col - a.left);
    s.focused = a.focused;
    s.lens = [0; ROWS];
    for (r, line) in b.text().split('\n').skip(a.top).take(a.rows).enumerate() {
        for ch in line.chars().skip(a.left).take(a.cols) {
            let ch = if ch.is_control() { ' ' } else { ch };
            let n = s.lens[r];
            s.lens[r] += ch.encode_utf8(&mut s.lines[r][n..]).len();
        }
    }
    let mut text = Text { out: &mut s.status, len: 0 };
    let _ = write!(text, "{}{}  {}", if b.dirty() { "*" } else { "-" }, name(), a.status);
    s.status_len = text.len;
}

fn draw_rows<D: Draw>(c: &mut D, first: usize, last: usize) {
    let a = app();
    let s = snap();
    for r in first..last {
        let y = PAD + r as i32 * CHAR_H;
        c.fill(Rect::new(0, y, width() as i32, CHAR_H), BG);
        c.text(PAD, y, &s.lines[r][..s.lens[r]], FG, None);
        if r == s.cursor.0 {
            let cell = Rect::new(PAD + s.cursor.1 as i32 * CHAR_W, y, CHAR_W, CHAR_H);
            if s.focused { c.frame(cell, 1, FG); } else { c.frame(cell, 1, DIM); }
        }
    }
    if last == a.rows {
        let y = PAD + a.rows as i32 * CHAR_H;
        c.fill(Rect::new(0, y, width() as i32, 2 * CHAR_H + PAD), BG);
        c.text(PAD, y, &s.status[..s.status_len], DIM, None);
        c.text(PAD, y + CHAR_H, b"C-a/e line  C-b/f move  C-p/n up/down  C-k/y cut/paste", DIM, None);
    }
}

async fn paint() {
    let mut last_window = None;
    loop {
        let a = app();
        let Some(w) = a.window else { break; };
        last_window = Some(w);
        a.dirty = false;
        let k = 1 - a.shown;
        snapshot();
        let rows = app().rows;
        let mut row = 0;
        while row < rows {
            let end = (row + 4).min(rows);
            if let Some(s) = app().surface {
                draw_rows(&mut s.canvas(k), row, end);
                sleep(app().caps.gui.timer, 1).await;
            } else if let Some(l) = app().list {
                draw_rows(&mut l.pen(k), row, end);
                if l.flush().await.is_err() { break; }
            } else {
                break;
            }
            row = end;
        }
        if row != rows { break; }
        let damage = Rect::new(0, 0, width() as i32, height() as i32);
        let result = if let Some(l) = app().list { l.present(k, damage).await } else { w.present(k, damage).await };
        if result.is_err() { break; }
        app().shown = k;
        if !app().dirty { break; }
    }
    let a = app();
    a.painting = false;
    if a.dirty && a.window.is_some() && a.window != last_window {
        changed();
    }
}

fn changed() {
    let a = app();
    a.dirty = true;
    if !a.painting && a.window.is_some() {
        a.painting = true;
        if exec().spawn(paint()).is_err() {
            app().painting = false;
            report("cannot start drawing");
        }
    }
}

async fn open_list() -> Result<Window, Error> {
    let g = app().caps.gui;
    let events = events_cap(g.me, EVENTS)?;
    let l = Display(g.display).list_window(width(), height(), 2, events, &QUEUE).await?;
    app().list = Some(l);
    Ok(l.window)
}

async fn open() -> Result<Window, Error> {
    let g = app().caps.gui;
    let (s, shared) = Surface::new(g.memory, g.domain, width(), height(), 2).await?;
    app().surface = Some(s);
    let events = events_cap(g.me, EVENTS)?;
    match Display(g.display).window(&s, shared, events).await {
        Ok(w) => Ok(w),
        Err(Error::BadCap) => {
            let _ = rt::drop_cap(s.buf);
            app().surface = None;
            open_list().await
        }
        Err(e) => Err(e),
    }
}

async fn watch() {
    loop {
        let Some(w) = app().window else { return; };
        let Ok(asked) = w.watch() else { report("cannot watch window"); return; };
        asked.await;
        if let Some(w) = app().window.take() { w.close(); }
        let g = app().caps.gui;
        let pause = app().start.map_or(1, |s| s.timebase / 20);
        let result = if app().list.take().is_some() {
            let mut r = Err(Error::Dead);
            for _ in 0..100 {
                r = open_list().await;
                if r.is_ok() { break; }
                sleep(g.timer, pause).await;
            }
            r
        } else if let Some(mut surface) = app().surface {
            let r = reopen(Display(g.display), &mut surface, g.memory, g.me, EVENTS, g.timer, pause, 100).await;
            app().surface = Some(surface);
            r
        } else {
            Err(Error::Dead)
        };
        match result {
            Ok(w) => {
                app().window = Some(w);
                app().events = 0;
                changed();
            }
            Err(_) => {
                report("window lost; unsaved changes cannot be recovered");
                finish(1);
            }
        }
    }
}

async fn run() {
    if let Err(e) = load().await { report(e); finish(1); }
    if let Ok((w, h)) = Display(app().caps.gui.display).size().await {
        let fit = |px: u32, chrome: i32, cell: i32| ((px as i32 - chrome - 2 * PAD - 16) / cell).max(8) as usize;
        app().cols = COLS.min(fit(w, 2 * BORDER, CHAR_W));
        app().rows = ROWS.min(fit(h, TITLE_H + 2 * BORDER, CHAR_H).saturating_sub(2).max(1));
    }
    match open().await {
        Ok(w) => app().window = Some(w),
        Err(_) => { report("cannot open window"); finish(1); }
    }
    changed();
    if exec().spawn(watch()).is_err() { report("cannot watch window"); finish(1); }
}

fn key(code: u64, modifiers: u64) {
    if matches!(code, 29 | 42 | 54 | 56 | 97 | 100) {
        return;
    }
    let a = app();
    let ctrl = modifiers & CTRL != 0 && modifiers & ALT == 0;
    let letter = if ctrl { ascii(code, false) } else { None };
    if a.prefix {
        a.prefix = false;
        match letter {
            Some(b's') => { a.confirm = false; request_save(); }
            Some(b'c') => quit(),
            _ => { a.confirm = false; a.status = "Unknown C-x command"; }
        }
        changed();
        return;
    }
    if letter == Some(b'x') {
        a.prefix = true;
        a.status = "C-x";
        changed();
        return;
    }
    a.confirm = false;
    a.status = "C-x C-s save  C-x C-c quit";
    match (letter, code) {
        (Some(b'a'), _) | (None, 102) => a.buffer.home(),
        (Some(b'e'), _) | (None, 107) => a.buffer.end(),
        (Some(b'b'), _) | (None, 105) => a.buffer.left(),
        (Some(b'f'), _) | (None, 106) => a.buffer.right(),
        (Some(b'p'), _) | (None, 103) => a.buffer.vertical(false),
        (Some(b'n'), _) | (None, 108) => a.buffer.vertical(true),
        (Some(b'd'), _) | (None, 111) => a.buffer.delete(),
        (Some(b'h'), _) | (None, 14) => a.buffer.backspace(),
        (Some(b'k'), _) => a.buffer.kill_line(),
        (Some(b'y'), _) => if !a.buffer.yank() { a.status = "Buffer full"; },
        (Some(b'g'), _) => a.status = "Cancelled",
        (Some(_), _) => a.status = "Unknown control key",
        (None, _) if modifiers & (CTRL | ALT) == 0 => {
            let typed = a.keys.press(code, modifiers);
            for &ch in typed.chars() {
                let ch = if ch == '\r' { '\n' } else { ch };
                if ch == '\n' || ch == '\t' || !ch.is_control() {
                    let mut buf = [0; 4];
                    if !a.buffer.insert(ch.encode_utf8(&mut buf)) {
                        a.status = "Buffer full";
                        break;
                    }
                }
            }
        }
        _ => {}
    }
    changed();
}

fn event(e: Event) {
    match e {
        Event::Key { code, down, modifiers } if down != 0 => key(code, modifiers),
        Event::Focus { on } => { app().focused = on != 0; changed(); }
        Event::Close => { quit(); changed(); }
        _ => {}
    }
    let a = app();
    a.events += 1;
    if a.events % 8 == 0 {
        if let Some(w) = a.window { let _ = w.ack(8); }
    }
}

fn editor(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) || app().caps.take(d) { return; }
    if d.badge == EVENTS {
        if let Ok(Some(e)) = Event::decode(d, &[]) { event(e); }
        return;
    }
    let Some(Ok(start)) = Started::from(d).map(Started::keep) else { return; };
    app().start = Some(start);
    let mut words = start.args.words();
    let path = words.next();
    if path.is_none() || words.next().is_some() || !valid_path(path.unwrap_or("").as_bytes()) {
        report("usage: run editor FILE & (in data/editor)");
        finish(1);
    }
    if !app().caps.gui.ready() || app().caps.gui.timer == NO_CAP {
        report("no display here: run from a terminal window");
        finish(1);
    }
    if exec().spawn(run()).is_err() { report("cannot start"); finish(1); }
}

rt::manifest!(window, data);
rt::entry!(_start, editor);
