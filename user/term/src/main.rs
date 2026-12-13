//! A terminal window (GUI design, step 4): the shell, in a window.
//!
//! Set-up by its starter (the root actor), as for `winapp`: `#start(cols,
//! rows)` with caps [display, memory actor], `#grant` with caps [own
//! domain (MAP), own actor (SEND, for events)], then `#open` with a
//! continuation, which opens a window of `cols` × `rows` cells (at most
//! 80 × 24, the most for 0) and answers `#opened(id, x, y)`. The starter
//! then loads a shell in a domain under the terminal's, gives it
//! capabilities to this actor as its `console` and `tty` (badge `TTY`)
//! and `report` (badge `BYE`), and sends the terminal `#shell` with a
//! capability to the shell.
//!
//! What the shell and the programs it runs `#write` goes into a grid of
//! cells: printable ASCII, carriage return, newline (also returning to
//! the first column, as a serial console would), backspace and tab;
//! escape sequences are skipped. The grid scrolls at the bottom. Keys are
//! turned into characters (`rt::display::ascii`) and sent to the shell as
//! `#bytes`. The close box types `exit` into the shell; when the shell
//! reports `#done`, the terminal shows `[shell exited]` and stops sending.
//!
//! The surface has two frames. Each remembers which rows changed since it
//! was last drawn, so a frame redraws only those rows before it is
//! presented. `#screen` from the starter (badge 0) answers the grid as
//! text, one line per row, with `data[0]` set once the shell has exited:
//! `demo=term` checks what the shell wrote with it.
//!
//! Step 5: with `#timer(timebase)` and caps [timer], the terminal watches
//! its window and opens it again on the same surface when it closes
//! without the user asking (a compositor restart), as `winapp` does.
#![no_std]
#![no_main]

use rt::abi::{tag, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::display::{ascii, events_cap, reopen, Display, Event, Surface, Window, SHIFT};
use rt::exec::Executor;
use rt::gfx::{rgb, Rect, CHAR_H, CHAR_W};

/// Badges on the capabilities to this actor: events from the compositor,
/// the shell's console and tty, and its report.
const EVENTS: u64 = 1 << 63 | 0xe7;
const TTY: u64 = 1 << 63 | 1;
const BYE: u64 = 1 << 63 | 2;

/// The largest grid; a smaller screen gets fewer cells (`#start`).
const COLS: usize = 80;
const ROWS: usize = 24;
/// Space around the grid, in pixels.
const PAD: i32 = 4;
/// Colours (`cargo xtask test` reads the screen with the same ones).
const BACKGROUND: u32 = rgb(16, 18, 22);
const FOREGROUND: u32 = rgb(220, 220, 220);

/// Where the cursor is drawn and what the escape-sequence parser is in.
#[derive(Clone, Copy, PartialEq)]
enum Escape {
    None,
    Started,
    Sequence,
}

struct Term {
    display: CapSlot,
    memory: CapSlot,
    domain: CapSlot,
    me: CapSlot,
    shell: CapSlot,
    surface: Option<Surface>,
    window: Option<Window>,
    grid: [[u8; COLS]; ROWS],
    /// The grid in use: at most `COLS` × `ROWS`, fewer on a small screen.
    cols: usize,
    rows: usize,
    row: usize,
    col: usize,
    escape: Escape,
    /// Rows each frame must redraw before it is presented.
    stale: [u32; 2],
    shown: u32,
    dirty: bool,
    painting: bool,
    focused: bool,
    exited: bool,
    events: u64,
    timer: CapSlot,
    timebase: u64,
    closing: bool,
}

const ALL: u32 = (1 << ROWS) - 1;

static mut T: Term = Term {
    display: NO_CAP,
    memory: NO_CAP,
    domain: NO_CAP,
    me: NO_CAP,
    shell: NO_CAP,
    surface: None,
    window: None,
    grid: [[b' '; COLS]; ROWS],
    cols: COLS,
    rows: ROWS,
    row: 0,
    col: 0,
    escape: Escape::None,
    stale: [ALL, ALL],
    shown: 0,
    dirty: false,
    painting: false,
    focused: false,
    exited: false,
    events: 0,
    timer: NO_CAP,
    timebase: 0,
    closing: false,
};
static mut EXEC: Executor<4, 48> = Executor::new();

fn t() -> &'static mut Term {
    unsafe { &mut *core::ptr::addr_of_mut!(T) }
}

fn exec() -> &'static mut Executor<4, 48> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

/// The surface's size for the grid in use.
fn width() -> u32 {
    (t().cols as i32 * CHAR_W + 2 * PAD) as u32
}

fn height() -> u32 {
    (t().rows as i32 * CHAR_H + 2 * PAD) as u32
}

fn row_rect(r: usize) -> Rect {
    Rect::new(0, PAD + r as i32 * CHAR_H, width() as i32, CHAR_H)
}

impl Term {
    fn touch(&mut self, r: usize) {
        self.stale[0] |= 1 << r;
        self.stale[1] |= 1 << r;
    }

    fn newline(&mut self) {
        self.col = 0;
        if self.row + 1 < self.rows {
            self.touch(self.row);
            self.row += 1;
            self.touch(self.row);
            return;
        }
        self.grid.copy_within(1..self.rows, 0);
        self.grid[self.rows - 1] = [b' '; COLS];
        self.stale = [ALL, ALL];
    }

    fn put(&mut self, ch: u8) {
        if self.col >= self.cols {
            self.newline();
        }
        self.grid[self.row][self.col] = ch;
        self.col += 1;
        self.touch(self.row);
    }

    /// Text from the shell or a program it runs.
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            match (self.escape, b) {
                (Escape::None, 0x1b) => self.escape = Escape::Started,
                (Escape::Started, b'[') => self.escape = Escape::Sequence,
                (Escape::Started, _) => self.escape = Escape::None,
                // Parameters and intermediates until the final byte.
                (Escape::Sequence, 0x20..=0x3f) => {}
                (Escape::Sequence, _) => self.escape = Escape::None,
                (Escape::None, b'\r') => {
                    self.col = 0;
                    self.touch(self.row);
                }
                (Escape::None, b'\n') => self.newline(),
                (Escape::None, 0x08) => {
                    self.col = self.col.saturating_sub(1);
                    self.touch(self.row);
                }
                (Escape::None, b'\t') => {
                    let to = ((self.col / 8 + 1) * 8).min(self.cols);
                    while self.col < to {
                        self.put(b' ');
                    }
                }
                (Escape::None, 0x20..=0x7e) => self.put(b),
                _ => {}
            }
        }
        changed();
    }
}

/// Redraw frame `k`'s stale rows; the damage.
fn draw(k: u32) -> Rect {
    let t = t();
    let Some(s) = t.surface else { return Rect::EMPTY };
    let mut c = s.canvas(k);
    let stale = core::mem::take(&mut t.stale[k as usize]);
    let mut d = Rect::EMPTY;
    if stale == ALL {
        d = c.fill(c.bounds(), BACKGROUND);
    }
    for r in (0..t.rows).filter(|r| stale >> r & 1 != 0) {
        let y = PAD + r as i32 * CHAR_H;
        d = d.union(&c.fill(row_rect(r), BACKGROUND));
        c.text(PAD, y, &t.grid[r][..t.cols], FOREGROUND, None);
        if r == t.row && !t.exited {
            // The cursor: a block, outlined when the window has no focus.
            let cell = Rect::new(PAD + t.col.min(t.cols - 1) as i32 * CHAR_W, y, CHAR_W, CHAR_H);
            if t.focused {
                c.fill(cell, FOREGROUND);
            } else {
                c.frame(cell, 1, FOREGROUND);
            }
        }
    }
    d
}

async fn open() -> Result<Window, Error> {
    let t = t();
    let (s, shared) = Surface::new(t.memory, t.domain, width(), height(), 2).await?;
    t.surface = Some(s);
    let events = events_cap(t.me, EVENTS)?;
    let w = Display(t.display).window(&s, shared, events).await?;
    // Text that arrives meanwhile waits for the first frame: a window
    // has one present outstanding at a time.
    t.painting = true;
    t.window = Some(w);
    let d = draw(0);
    let first = async {
        w.title("shell").await?;
        w.present(0, d).await
    };
    let r = first.await;
    crate::t().painting = false;
    r.map(|_| w)
}

/// Draw and present until nothing changed meanwhile.
async fn paint() {
    loop {
        let t = t();
        let Some(w) = t.window else { break };
        t.dirty = false;
        let k = 1 - t.shown;
        let d = draw(k);
        if w.present(k, d).await.is_err() {
            break;
        }
        let t = crate::t();
        t.shown = k;
        if !t.dirty {
            break;
        }
    }
    t().painting = false;
}

/// Wait for the window to close; unless the user closed it, open it
/// again and redraw every row.
async fn watch() {
    loop {
        let Some(w) = t().window else { return };
        let Ok(asked) = w.watch() else { return };
        asked.await;
        let t = t();
        if let Some(w) = t.window.take() {
            w.close();
        }
        let Some(mut s) = t.surface else { return };
        if t.closing {
            return;
        }
        let pause = t.timebase / 20;
        match reopen(Display(t.display), &mut s, t.memory, t.me, EVENTS, t.timer, pause, 100).await {
            Ok(w) => {
                let t = crate::t();
                t.surface = Some(s);
                t.window = Some(w);
                t.stale = [ALL, ALL];
                rt::println!("term: window reopened at {},{}", w.x, w.y);
                changed();
                let _ = w.title("shell").await;
            }
            Err(e) => {
                rt::println!("term: no window any more ({:?})", e);
                return;
            }
        }
    }
}

fn changed() {
    let t = t();
    t.dirty = true;
    if !t.painting && t.window.is_some() {
        t.painting = true;
        if exec().spawn(paint()).is_err() {
            t.painting = false;
        }
    }
}

/// Text typed into the terminal, for the shell.
fn typed(bytes: &[u8]) {
    let t = t();
    if t.shell != NO_CAP && !t.exited {
        let _ = rt::send_buf(t.shell, NO_CAP, &Message::new(tag!("bytes")), bytes);
    }
}

fn event(e: Event) {
    let t = t();
    match e {
        Event::Key { code, down, modifiers } if down != 0 => {
            if let Some(ch) = ascii(code, modifiers & SHIFT != 0) {
                typed(&[ch]);
            }
        }
        Event::Focus { on } => {
            t.focused = on != 0;
            t.touch(t.row);
            changed();
        }
        Event::Close => {
            if t.exited {
                t.closing = true;
                if let Some(w) = t.window.take() {
                    w.close();
                }
            } else {
                typed(b"exit\r");
            }
        }
        _ => {}
    }
    t.events += 1;
    if t.events % 8 == 0 {
        if let Some(w) = t.window {
            let _ = w.ack(8);
        }
    }
}

/// `#screen`: the grid as text, one line per row, trailing spaces cut.
fn screen(d: &Delivery) {
    let t = t();
    let mut out = [0u8; ROWS * (COLS + 1)];
    let mut n = 0;
    for row in &t.grid[..t.rows] {
        let row = &row[..t.cols];
        let len = row.iter().rposition(|&b| b != b' ').map_or(0, |i| i + 1);
        out[n..n + len].copy_from_slice(&row[..len]);
        n += len;
        out[n] = b'\n';
        n += 1;
    }
    let _ = rt::send_buf(d.reply, NO_CAP, &Message::with(tag!("screen"), [t.exited as u64]), &out[..n]);
}

fn term(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    let t = t();
    match (d.badge, d.tag) {
        (TTY, x) if x == tag!("write") => {
            // SAFETY: the payload belongs to this delivery.
            t.write(unsafe { d.payload() });
        }
        (TTY, x) if x == tag!("flush") && d.is_request() => {
            let _ = rt::send(d.reply, NO_CAP, &Message::new(tag!("ok")));
        }
        (BYE, x) if x == tag!("done") => {
            t.exited = true;
            t.write(b"\r\n[shell exited]\r\n");
        }
        (EVENTS, _) => {
            if let Ok(Some(e)) = Event::decode(d, &[]) {
                event(e);
            }
        }
        (0, x) if x == tag!("start") => {
            t.display = rt::keep(d.caps[0]).expect("display cap");
            t.memory = rt::keep(d.caps[1]).expect("memory cap");
            // `#start(cols, rows)`: the grid that fits the screen (0 for
            // the most).
            let fit = |n: u64, max: usize| if n == 0 { max } else { (n as usize).clamp(8, max) };
            (t.cols, t.rows) = (fit(d.data[0], COLS), fit(d.data[1], ROWS));
        }
        (0, x) if x == tag!("grant") => {
            t.domain = rt::keep(d.caps[0]).expect("domain cap");
            t.me = rt::keep(d.caps[1]).expect("own cap");
        }
        (0, x) if x == tag!("timer") => {
            t.timer = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
            t.timebase = d.data[0];
        }
        (0, x) if x == tag!("shell") => {
            t.shell = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
        }
        (0, x) if x == tag!("screen") && d.is_request() => screen(d),
        (0, x) if x == tag!("open") && d.is_request() => {
            let Ok(k) = rt::keep(d.reply) else { return };
            let task = async move {
                let m = match open().await {
                    Ok(w) => Message::with(tag!("opened"), [w.id, w.x as u64, w.y as u64]),
                    Err(e) => Message::with(tag!("error"), [e.code() as u64]),
                };
                let _ = rt::send(k, NO_CAP, &m);
                // Text that arrived while the window was opening.
                if crate::t().dirty {
                    changed();
                }
                if crate::t().window.is_some() && crate::t().timer != NO_CAP {
                    let _ = exec().spawn(watch());
                }
            };
            if exec().spawn(task).is_err() {
                let _ = rt::send(k, NO_CAP, &Message::with(tag!("error"), [Error::Full.code() as u64]));
            }
        }
        _ => {}
    }
}

rt::entry!(_start, term);
