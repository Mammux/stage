//! A terminal window (GUI design, step 4): the shell, in a window.
//!
//! A program on the disk, run like the clock app: `run term &` from a
//! terminal's shell (`run term COLS ROWS` for another grid than 80 × 24),
//! and by the root actor at boot when the screen is shown. A grid that
//! would not fit the screen (`#size` to the display) gets fewer cells. Before
//! `#start` it gets what a graphical program gets (`rt::program::Gui`):
//! a display, the memory actor, its own domain and actor, the timer, and
//! a capability for asking for shells with its domain to create them
//! under. It opens its window, then asks for a shell (`#shell` with a
//! capability to itself, which the root actor mints as the shell's
//! `console` and `tty`, badge `TERMINAL_TTY`, and `report`, badge
//! `TERMINAL_BYE`); the shell's domain is under the terminal's, so it
//! ends with the terminal.
//!
//! What the shell and the programs it runs `#write` goes into a grid of
//! cells, a character a cell: UTF-8 text (a malformed sequence shows as
//! U+FFFD), carriage return, newline (also returning to the first column,
//! as a serial console would), backspace and tab. Basic ANSI CSI escape
//! sequences are understood: cursor movement and position (`A` `B` `C`
//! `D` `E` `F` `G` `H` `f`), erase display and line (`J` `K`), save and
//! restore (`s` `u`); SGR (`m`) is ignored (one foreground colour). The
//! grid scrolls at the bottom, and lines scrolled off the top are kept in
//! a 200-line history: PageUp/PageDown move the view by a page, Up/Down
//! by a line, and Ctrl+Home/End to the top or bottom; typing returns to
//! the live grid. Keys are turned into characters in the compositor's
//! layout, dead keys included (`rt::keymap::Keys`), and sent to the shell
//! as UTF-8 in `#bytes`.
//! The close box types `exit` into the shell; when the shell reports
//! `#done`, the terminal shows `[shell exited]` and stops sending, and the
//! close box then closes the window and ends the program.
//!
//! The surface has two frames. Each remembers which rows changed since it
//! was last drawn, so a frame redraws only those rows before it is
//! presented. `#screen` from the root actor (badge 0) answers the grid as
//! text, one line per row, with `data[0]` set once the shell has exited:
//! `demo=term` checks what the shell wrote with it.
//!
//! The terminal watches its window and opens it again on the same
//! surface when it closes without the user asking (a compositor
//! restart), as `winapp` does.
#![no_std]
#![no_main]

use core::fmt::Write as _;

use rt::abi::{tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX};
use rt::console;
use rt::display::{events_cap, reopen, Display, Event, ListWindow, Queue, Surface, Window, BORDER, TITLE_H};
use rt::keymap::{Keys, CTRL};
use rt::exec::{call, Executor};
use rt::gfx::{rgb, Draw, Rect, CHAR_H, CHAR_W};
use rt::program::{Gui, Shells, Started, TERMINAL_BYE as BYE, TERMINAL_TTY as TTY};

/// Badge on the capability for events from the compositor.
const EVENTS: u64 = 1 << 63 | 0xe7;

/// The largest grid; a smaller screen gets fewer cells (`#start`).
const COLS: usize = 80;
const ROWS: usize = 24;
/// Lines kept above the grid after they scroll off the top.
const HISTORY: usize = 200;
/// Linux input key codes for the scrollback keys.
const KEY_PAGEUP: u64 = 104;
const KEY_PAGEDOWN: u64 = 109;
const KEY_HOME: u64 = 102;
const KEY_END: u64 = 107;
const KEY_UP: u64 = 103;
const KEY_DOWN: u64 = 108;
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
    gui: Gui,
    start: Option<Started>,
    shell: CapSlot,
    surface: Option<Surface>,
    /// A list window, where the display is on another instance.
    list: Option<ListWindow>,
    window: Option<Window>,
    /// A character a cell.
    grid: [[char; COLS]; ROWS],
    /// Lines that scrolled off the top of the grid, as a ring buffer.
    history: [[char; COLS]; HISTORY],
    hist_len: usize,
    hist_next: usize,
    /// How many lines the view is scrolled back from the live grid.
    scroll: usize,
    /// The grid in use: at most `COLS` × `ROWS`, fewer on a small screen.
    cols: usize,
    rows: usize,
    row: usize,
    col: usize,
    escape: Escape,
    /// CSI parameters being collected, and the `?`/`>`/`<`/`=` prefix.
    csi: [u16; 8],
    csi_n: usize,
    csi_cur: u16,
    csi_has: bool,
    csi_prefix: u8,
    saved: Option<(usize, usize)>,
    /// Key presses to characters, in the compositor's layout.
    keys: Keys,
    /// A UTF-8 sequence begun in one write and not yet ended.
    partial: [u8; 4],
    partial_len: usize,
    /// Rows each frame must redraw before it is presented.
    stale: [u32; 2],
    shown: u32,
    dirty: bool,
    painting: bool,
    focused: bool,
    exited: bool,
    events: u64,
    presents: u64,
    closing: bool,
}

const ALL: u32 = (1 << ROWS) - 1;

static mut T: Term = Term {
    gui: Gui::new(),
    start: None,
    shell: NO_CAP,
    surface: None,
    list: None,
    window: None,
    grid: [[' '; COLS]; ROWS],
    history: [[' '; COLS]; HISTORY],
    hist_len: 0,
    hist_next: 0,
    scroll: 0,
    cols: COLS,
    rows: ROWS,
    row: 0,
    col: 0,
    escape: Escape::None,
    csi: [0; 8],
    csi_n: 0,
    csi_cur: 0,
    csi_has: false,
    csi_prefix: 0,
    saved: None,
    keys: Keys::new(),
    partial: [0; 4],
    partial_len: 0,
    stale: [ALL, ALL],
    shown: 0,
    dirty: false,
    painting: false,
    focused: false,
    exited: false,
    events: 0,
    presents: 0,
    closing: false,
};
/// What a list window's pens record (two layers' rows: a full redraw of
/// 24 rows of 80 cells is under 3 KiB).
static QUEUE: Queue = Queue::new();
static mut EXEC: Executor<4, 256> = Executor::new();

fn t() -> &'static mut Term {
    unsafe { &mut *core::ptr::addr_of_mut!(T) }
}

fn exec() -> &'static mut Executor<4, 256> {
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

    fn history_push(&mut self, line: [char; COLS]) {
        self.history[self.hist_next] = line;
        self.hist_next = (self.hist_next + 1) % HISTORY;
        if self.hist_len < HISTORY {
            self.hist_len += 1;
        }
        if self.scroll > 0 {
            self.scroll = (self.scroll + 1).min(self.hist_len);
        }
    }

    /// The line in the scrolled-back history at index `i` (0 = oldest
    /// line still kept).
    fn history_line(&self, i: usize) -> &[char; COLS] {
        let oldest = (self.hist_next + HISTORY - self.hist_len) % HISTORY;
        &self.history[(oldest + i) % HISTORY]
    }

    /// The text of visible row `r` in the current view: the live grid at
    /// `scroll` 0, or lines reached through the history above it.
    fn view_line(&self, r: usize, out: &mut [char; COLS]) {
        let base = self.hist_len.saturating_sub(self.scroll);
        let idx = base + r;
        if idx < self.hist_len {
            *out = *self.history_line(idx);
        } else {
            let grid_row = idx - self.hist_len;
            *out = if grid_row < self.rows { self.grid[grid_row] } else { [' '; COLS] };
        }
    }

    fn scroll_by(&mut self, lines: usize, up: bool) {
        let next = if up { (self.scroll + lines).min(self.hist_len) } else { self.scroll.saturating_sub(lines) };
        if next != self.scroll {
            self.scroll = next;
            self.stale = [ALL, ALL];
            changed();
        }
    }

    fn newline(&mut self) {
        self.col = 0;
        if self.row + 1 < self.rows {
            self.touch(self.row);
            self.row += 1;
            self.touch(self.row);
            return;
        }
        let top = self.grid[0];
        self.history_push(top);
        self.grid.copy_within(1..self.rows, 0);
        self.grid[self.rows - 1] = [' '; COLS];
        self.stale = [ALL, ALL];
    }

    fn put(&mut self, ch: char) {
        if self.col >= self.cols {
            self.newline();
        }
        self.grid[self.row][self.col] = ch;
        self.col += 1;
        self.touch(self.row);
    }

    /// A byte of a UTF-8 sequence: a cell once the sequence is whole.
    fn utf8(&mut self, b: u8) {
        if self.partial_len > 0 && b & 0xc0 != 0x80 {
            self.partial_len = 0;
            self.put(char::REPLACEMENT_CHARACTER);
        }
        self.partial[self.partial_len] = b;
        self.partial_len += 1;
        let want = match self.partial[0] {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => 1,
        };
        if self.partial_len >= want {
            let (c, _) = rt::utf8::first(&self.partial[..self.partial_len]).unwrap_or((char::REPLACEMENT_CHARACTER, 1));
            self.partial_len = 0;
            self.put(c);
        }
    }

    fn csi_begin(&mut self) {
        self.csi = [0; 8];
        self.csi_n = 0;
        self.csi_cur = 0;
        self.csi_has = false;
        self.csi_prefix = 0;
    }

    fn csi_param(&mut self, b: u8) {
        self.csi_cur = self.csi_cur.saturating_mul(10).saturating_add((b - b'0') as u16).min(9999);
        self.csi_has = true;
    }

    fn csi_sep(&mut self) {
        if self.csi_n < self.csi.len() {
            self.csi[self.csi_n] = self.csi_cur;
            self.csi_n += 1;
        }
        self.csi_cur = 0;
        self.csi_has = false;
    }

    fn csi_finish(&mut self) {
        if self.csi_n < self.csi.len() && (self.csi_has || self.csi_n > 0) {
            self.csi[self.csi_n] = self.csi_cur;
            self.csi_n += 1;
        }
    }

    /// A CSI parameter with a default for 0 or absent.
    fn arg(&self, i: usize, default: usize) -> usize {
        match self.csi.get(i).copied().unwrap_or(0) {
            0 => default,
            v => v as usize,
        }
    }

    fn goto(&mut self, row: usize, col: usize) {
        let row = row.min(self.rows.saturating_sub(1));
        let col = col.min(self.cols.saturating_sub(1));
        if row != self.row || col != self.col {
            self.touch(self.row);
            self.row = row;
            self.col = col;
            self.touch(self.row);
        }
    }

    fn blank(&mut self, row: usize, from: usize, to: usize) {
        let from = from.min(COLS);
        let to = to.min(COLS).max(from);
        for c in from..to {
            self.grid[row][c] = ' ';
        }
        self.touch(row);
    }

    /// Run a finished CSI sequence (`final_byte` is its last byte).
    fn csi_command(&mut self, final_byte: u8) {
        if self.csi_prefix == b'?' {
            // Private modes such as cursor visibility: nothing to do.
            return;
        }
        match final_byte {
            b'A' => {
                let n = self.arg(0, 1);
                self.goto(self.row.saturating_sub(n), self.col);
            }
            b'B' => {
                let n = self.arg(0, 1);
                self.goto(self.row.saturating_add(n), self.col);
            }
            b'C' => {
                let n = self.arg(0, 1);
                self.goto(self.row, self.col.saturating_add(n));
            }
            b'D' => {
                let n = self.arg(0, 1);
                self.goto(self.row, self.col.saturating_sub(n));
            }
            b'E' => {
                let n = self.arg(0, 1);
                self.goto(self.row.saturating_add(n), 0);
            }
            b'F' => {
                let n = self.arg(0, 1);
                self.goto(self.row.saturating_sub(n), 0);
            }
            b'G' => {
                let c = self.arg(0, 1).saturating_sub(1);
                self.goto(self.row, c);
            }
            b'H' | b'f' => {
                let r = self.arg(0, 1).saturating_sub(1);
                let c = self.arg(1, 1).saturating_sub(1);
                self.goto(r, c);
            }
            b'J' => {
                let mode = self.csi.first().copied().unwrap_or(0);
                match mode {
                    0 => {
                        self.blank(self.row, self.col, self.cols);
                        for r in self.row + 1..self.rows {
                            self.blank(r, 0, self.cols);
                        }
                    }
                    1 => {
                        for r in 0..self.row {
                            self.blank(r, 0, self.cols);
                        }
                        self.blank(self.row, 0, self.col + 1);
                    }
                    _ => {
                        for r in 0..self.rows {
                            self.blank(r, 0, self.cols);
                        }
                        if mode == 3 {
                            self.hist_len = 0;
                            self.hist_next = 0;
                            self.scroll = 0;
                            self.stale = [ALL, ALL];
                        }
                    }
                }
            }
            b'K' => {
                let mode = self.csi.first().copied().unwrap_or(0);
                match mode {
                    0 => self.blank(self.row, self.col, self.cols),
                    1 => self.blank(self.row, 0, self.col + 1),
                    _ => self.blank(self.row, 0, self.cols),
                }
            }
            b's' => self.saved = Some((self.row, self.col)),
            b'u' => {
                if let Some((row, col)) = self.saved {
                    self.goto(row, col);
                }
            }
            // SGR (`m`) and unknown final bytes are ignored.
            _ => {}
        }
    }

    /// Text from the shell or a program it runs.
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b < 0x80 && self.partial_len > 0 {
                // A sequence cut short by an ASCII byte.
                self.partial_len = 0;
                self.put(char::REPLACEMENT_CHARACTER);
            }
            match (self.escape, b) {
                (Escape::None, 0x1b) => self.escape = Escape::Started,
                (Escape::Started, b'[') => {
                    self.escape = Escape::Sequence;
                    self.csi_begin();
                }
                (Escape::Started, _) => self.escape = Escape::None,
                (Escape::Sequence, b'0'..=b'9') => self.csi_param(b),
                (Escape::Sequence, b';') => self.csi_sep(),
                (Escape::Sequence, b'<'..=b'?') if self.csi_n == 0 && !self.csi_has => {
                    self.csi_prefix = b;
                }
                (Escape::Sequence, 0x20..=0x2f) => {}
                (Escape::Sequence, 0x40..=0x7e) => {
                    self.csi_finish();
                    self.escape = Escape::None;
                    self.csi_command(b);
                }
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
                        self.put(' ');
                    }
                }
                (Escape::None, 0x07) => {}
                (Escape::None, 0x20..=0x7e) => self.put(b as char),
                (Escape::None, 0x80..=0xff) => self.utf8(b),
                _ => {}
            }
        }
        changed();
    }
}

/// Redraw frame `k`'s stale rows (a surface frame, or a list window's
/// layer); the damage.
fn draw(k: u32) -> Rect {
    let t = t();
    match (t.list, t.surface) {
        (Some(l), _) => draw_on(&mut l.pen(k), k),
        (None, Some(s)) => draw_on(&mut s.canvas(k), k),
        (None, None) => Rect::EMPTY,
    }
}

fn draw_on<D: Draw>(c: &mut D, k: u32) -> Rect {
    let t = t();
    let stale = core::mem::take(&mut t.stale[k as usize]);
    let mut d = Rect::EMPTY;
    if stale == ALL {
        d = c.fill(c.bounds(), BACKGROUND);
    }
    for r in (0..t.rows).filter(|r| stale >> r & 1 != 0) {
        let y = PAD + r as i32 * CHAR_H;
        if stale != ALL {
            d = d.union(&c.fill(row_rect(r), BACKGROUND));
        }
        let mut row = [' '; COLS];
        t.view_line(r, &mut row);
        let len = row[..t.cols].iter().rposition(|&ch| ch != ' ').map_or(0, |i| i + 1);
        if len > 0 {
            let mut line = [0u8; COLS * 4];
            let n = encode(&row[..len], &mut line);
            c.text(PAD, y, &line[..n], FOREGROUND, None);
        }
        if r == t.row && !t.exited && t.scroll == 0 {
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

/// Show frame `k`, of which `d` changed (a list window sends what was
/// recorded first).
async fn present(w: Window, k: u32, d: Rect) -> Result<(), Error> {
    match t().list {
        Some(l) => {
            t().presents += 1;
            l.present(k, d).await
        }
        None => w.present(k, d).await,
    }
}

/// Open a window on a surface of two frames or, where the display
/// refuses buffer capabilities (one on another instance, through a
/// link), a list window of two layers; draw everything and show it.
async fn open() -> Result<Window, Error> {
    let t = t();
    let g = t.gui;
    let (s, shared) = Surface::new(g.memory, g.domain, width(), height(), 2).await?;
    let events = events_cap(g.me, EVENTS)?;
    let w = match Display(g.display).window(&s, shared, events).await {
        Ok(w) => {
            crate::t().surface = Some(s);
            w
        }
        Err(Error::BadCap) => {
            let _ = rt::drop_cap(s.buf);
            open_list().await?
        }
        Err(e) => return Err(e),
    };
    first(w).await
}

/// A list window of two layers, as the surface's frames.
async fn open_list() -> Result<Window, Error> {
    let g = t().gui;
    let events = events_cap(g.me, EVENTS)?;
    let l = Display(g.display).list_window(width(), height(), 2, events, &QUEUE).await?;
    let t = t();
    t.list = Some(l);
    rt::println!("term: a list window (the display is on another instance)");
    Ok(l.window)
}

/// Title a new window and show it with every row drawn.
async fn first(w: Window) -> Result<Window, Error> {
    let t = t();
    // Text that arrives meanwhile waits for the first frame: a window
    // has one present outstanding at a time.
    t.painting = true;
    t.window = Some(w);
    t.stale = [ALL, ALL];
    t.shown = 0;
    let d = draw(0);
    let r = async {
        w.title("shell").await?;
        present(w, 0, d).await
    }
    .await;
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
        if present(w, k, d).await.is_err() {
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
/// again (on the same surface, or as a new list window) and redraw
/// every row.
async fn watch() {
    loop {
        let Some(w) = t().window else { return };
        let Ok(asked) = w.watch() else { return };
        asked.await;
        let t = t();
        if let Some(w) = t.window.take() {
            w.close();
        }
        if t.closing {
            return;
        }
        let g = t.gui;
        let pause = t.start.map_or(0, |s| s.timebase) / 20;
        let reopened = if t.list.take().is_some() {
            let mut r = Err(Error::Dead);
            for _ in 0..100 {
                r = open_list().await;
                if r.is_ok() {
                    break;
                }
                sleep(g.timer, pause).await;
            }
            match r {
                Ok(w) => first(w).await,
                Err(e) => Err(e),
            }
        } else {
            let Some(mut s) = t.surface else { return };
            let r = reopen(Display(g.display), &mut s, g.memory, g.me, EVENTS, g.timer, pause, 100).await;
            crate::t().surface = Some(s);
            match r {
                Ok(w) => {
                    let t = crate::t();
                    t.window = Some(w);
                    t.stale = [ALL, ALL];
                    changed();
                    let _ = w.title("shell").await;
                    Ok(w)
                }
                Err(e) => Err(e),
            }
        };
        match reopened {
            Ok(w) => rt::println!("term: window reopened at {},{}", w.x, w.y),
            Err(e) => {
                rt::println!("term: no window any more ({:?})", e);
                return;
            }
        }
    }
}

/// Wait `ticks` timer ticks.
async fn sleep(timer: CapSlot, ticks: u64) {
    if let Ok(a) = rt::exec::ask(timer, &Message::with(tag!("after"), [ticks.max(1), tag!("woke"), 0, 0])) {
        a.await;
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
            let page = t.rows.max(1);
            let scrolled = match code {
                KEY_PAGEUP => {
                    t.scroll_by(page, true);
                    true
                }
                KEY_PAGEDOWN => {
                    t.scroll_by(page, false);
                    true
                }
                KEY_UP => {
                    t.scroll_by(1, true);
                    true
                }
                KEY_DOWN => {
                    t.scroll_by(1, false);
                    true
                }
                KEY_HOME if modifiers & CTRL != 0 => {
                    t.scroll_by(t.hist_len, true);
                    true
                }
                KEY_END if modifiers & CTRL != 0 => {
                    t.scroll_by(t.hist_len, false);
                    true
                }
                _ => false,
            };
            if !scrolled {
                if t.scroll != 0 {
                    t.scroll = 0;
                    t.stale = [ALL, ALL];
                    changed();
                }
                let mut buf = [0u8; 8];
                let n = t.keys.press(code, modifiers).encode(&mut buf);
                if n > 0 {
                    typed(&buf[..n]);
                }
            }
        }
        Event::Focus { on } => {
            t.focused = on != 0;
            t.touch(t.row);
            changed();
        }
        Event::Close => {
            if t.exited {
                finish(0);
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

/// `chars` in UTF-8 in `out`; the length.
fn encode(chars: &[char], out: &mut [u8]) -> usize {
    let mut n = 0;
    for ch in chars {
        n += ch.encode_utf8(&mut out[n..]).len();
    }
    n
}

/// `#screen`: the visible grid as UTF-8 text, one line per row, trailing
/// spaces cut; at most a payload's worth, whole rows.
fn screen(d: &Delivery) {
    let t = t();
    static mut OUT: [u8; PAYLOAD_MAX] = [0; PAYLOAD_MAX];
    let out = unsafe { &mut *core::ptr::addr_of_mut!(OUT) };
    let mut n = 0;
    for r in 0..t.rows {
        let mut row = [' '; COLS];
        t.view_line(r, &mut row);
        let row = &row[..t.cols];
        let len = row.iter().rposition(|&ch| ch != ' ').map_or(0, |i| i + 1);
        let mut line = [0u8; COLS * 4 + 1];
        let m = encode(&row[..len], &mut line);
        line[m] = b'\n';
        if n + m + 1 > out.len() {
            break;
        }
        out[n..n + m + 1].copy_from_slice(&line[..m + 1]);
        n += m + 1;
    }
    let _ = rt::send_buf(d.reply, NO_CAP, &Message::with(tag!("screen"), [t.exited as u64]), &out[..n]);
}

/// Close the window, drop what we hold, answer `#exited(code)` and end.
fn finish(code: u64) -> ! {
    let t = t();
    t.closing = true;
    if t.list.is_some() {
        rt::println!("term: a list window: {} bytes of draw lists in {} presents", QUEUE.sent(), t.presents);
    }
    if let Some(w) = t.window.take() {
        w.close();
    }
    if let Some(s) = t.surface.take() {
        let _ = rt::drop_cap(s.buf);
    }
    let g = t.gui;
    for c in [g.display, g.memory, g.timer, g.domain, g.shells, g.spawn_domain, t.shell, g.me] {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
    if let Some(s) = t.start.take() {
        if s.reply != NO_CAP {
            let _ = s.exit(code);
        }
        let _ = rt::drop_cap(s.console.0);
    }
    rt::exit()
}

/// Fewer cells if the grid would not fit the screen: QEMU's window can
/// make it as small as 640 × 480, and a window larger than the screen is
/// refused. A display that does not answer `#size` keeps the grid.
async fn fit_screen() {
    let Ok((w, h)) = Display(t().gui.display).size().await else { return };
    // The border, the title bar, and some desktop around the window.
    const MARGIN: i32 = 16;
    let fit = |px: u32, chrome: i32, cell: i32| ((px as i32 - chrome - 2 * PAD - MARGIN) / cell).max(8) as usize;
    let t = t();
    t.cols = t.cols.min(fit(w, 2 * BORDER, CHAR_W));
    t.rows = t.rows.min(fit(h, TITLE_H + 2 * BORDER, CHAR_H));
}

/// Fit the grid to the screen, open the window, then ask for a shell.
async fn run() {
    fit_screen().await;
    let w = match open().await {
        Ok(w) => w,
        Err(e) => {
            rt::println!("term: could not open a window ({:?})", e);
            finish(1);
        }
    };
    // Text that arrived while the window was opening.
    if t().dirty {
        changed();
    }
    rt::println!("term: window at {},{}", w.x, w.y);
    if t().gui.timer != NO_CAP {
        let _ = exec().spawn(watch());
    }
    let g = t().gui;
    // Our own capability and domain are copied when sent (GRANT).
    let m = Shells::Shell { terminal: g.me, domain: g.spawn_domain }.encode().message;
    match call(g.shells, &m).await {
        Ok(r) if r.tag == tag!("shell") => t().shell = rt::keep(r.caps[0]).unwrap_or(NO_CAP),
        _ => {
            let t = t();
            t.exited = true;
            t.write(b"[no shell]\r\n");
        }
    }
}

fn term(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    let t = t();
    match (d.badge, d.tag) {
        // SAFETY: the payload belongs to this delivery.
        (TTY, _) => match console::Request::decode(d, unsafe { d.payload() }) {
            Ok(Some(console::Request::Write { data })) => t.write(data),
            Ok(Some(console::Request::Flush)) => {
                let _ = rt::respond(d.reply, console::Response::Ok);
            }
            _ => {}
        },
        (BYE, x) if x == tag!("done") => {
            t.exited = true;
            t.write(b"\r\n[shell exited]\r\n");
        }
        (EVENTS, _) => {
            if let Ok(Some(e)) = Event::decode(d, &[]) {
                event(e);
            }
        }
        (0, x) if x == tag!("screen") && d.is_request() => screen(d),
        _ => {
            if t.gui.take(d) {
                return;
            }
            let Some(start) = Started::from(d) else { return };
            // Root's terminal at boot has no continuation.
            let Ok(start) = start.keep() else { return };
            t.start = Some(start);
            // `COLS ROWS`: the grid (the most that fits for 0).
            let mut words = start.args.words().map(|w| w.parse::<usize>().unwrap_or(0));
            let fit = |n: Option<usize>, max: usize| match n {
                None | Some(0) => max,
                Some(n) => n.clamp(8, max),
            };
            (t.cols, t.rows) = (fit(words.next(), COLS), fit(words.next(), ROWS));
            if !t.gui.ready() || t.gui.shells == NO_CAP {
                let mut console = start.console;
                let _ = write!(console, "term: no display here: run it from the terminal window\r\n");
                finish(1);
            }
            if exec().spawn(run()).is_err() {
                finish(1);
            }
        }
    }
}

// What it needs from the root actor (see `rt::manifest!`).
rt::manifest!(window, shells);
rt::entry!(_start, term);
