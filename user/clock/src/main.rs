//! An analog clock in a window (the clock app), the first graphical
//! program on the disk.
//!
//! Run it from the terminal window's shell: `run clock &`. A desktop
//! shell's `run` makes the root actor send the program `#display`, `#own`
//! and `#clock` before `#start` (`rt::program::Gui`): a display labelled
//! `clock`, the memory actor, its own domain and actor, the timer and the
//! Unix time at timer tick 0 (from the real-time clock). Run from any
//! other shell it has no display, says so and exits with code 1.
//!
//! The window is a 220 × 220 dial with a digital readout under it. The
//! surface has three frames: frame 2 holds the dial (rim, face, minute
//! and hour marks, 12, 3, 6 and 9), drawn once, a band of rows per
//! handler run. Every second the app copies the dial into the frame not
//! on screen, draws the hands (antialiased capsules from `rt::gfx`) and
//! the time as text, and presents it with the hands' old and new
//! rectangles as damage; then it sleeps until the next whole second. The
//! hour hand moves every minute, the minute hand every 5 seconds, and
//! the second hand ticks. The title is the date.
//!
//! The close box ends it: it closes the window, drops every capability
//! its domain holds, answers its `#start` with `#exited(0)` and exits. When the window closes without that
//! (a compositor restart), it opens it again (`rt::display::reopen`).
//!
//! It prints `clock: window at X,Y, showing HH:MM:SS` on the kernel
//! console once its first frame is on screen, for `demo=clock`, with the
//! time it took to draw.
//!
//! Remote windows: the clock draws through `rt::gfx::Draw`, so the same
//! code draws pixels into its surface or records draw-list commands for a
//! list window. It opens a surface window when the display takes one, and
//! a list window (three layers, the same frames) when it refuses the
//! surface, as a bridge proxy does for a display on another instance, or
//! when it is run as `clock lists`. In a list window the dial is drawn by
//! the compositor from about 3 KB of commands, and a tick is a blit of
//! the dial, the hands and the readout: the clock prints how many bytes
//! a tick took on its fifth tick.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::abi::{Delivery, Error, NO_CAP};
use rt::calendar::{civil, now_ns, Civil, MONTHS, WEEKDAYS};
use rt::display::{events_cap, reopen, Display, Event, ListWindow, Queue, Surface, Window};
use rt::exec::{sleep, Executor};
use rt::gfx::{cos_half_deg, rgb, sin_half_deg, Draw, Rect, CHAR_H, CHAR_W, SUB};
use rt::program::{Gui, Started};

/// The badge on the event capability the app gives the compositor.
const EVENTS: u64 = 1 << 63 | 0xc1;

/// The dial is `FACE` pixels square; the readout goes in the rows under
/// it.
const FACE: i32 = 220;
const W: i32 = FACE;
const H: i32 = FACE + 28;
/// The centre of the dial and its radius, in pixels.
const C: i32 = FACE / 2;
const R: i32 = 100;
/// The frame that holds the dial.
const DIAL: u32 = 2;
/// Rows of the dial drawn per handler run.
const BAND: i32 = 32;

pub const BACKGROUND: u32 = rgb(44, 48, 58);
pub const RIM: u32 = rgb(24, 26, 32);
pub const FACE_COLOUR: u32 = rgb(248, 246, 238);
pub const MARK: u32 = rgb(44, 44, 52);
pub const HAND: u32 = rgb(28, 30, 36);
pub const SECOND: u32 = rgb(208, 48, 40);
pub const TEXT: u32 = rgb(220, 220, 220);

/// What the list window's pens record into.
static QUEUE: Queue = Queue::new();

struct Clock {
    gui: Gui,
    start: Option<Started>,
    surface: Option<Surface>,
    /// A list window instead of the surface (remote windows).
    list: Option<ListWindow>,
    /// Draw-list bytes sent before the last tick, and ticks shown.
    sent: u64,
    ticks: u64,
    /// The quickest and slowest present of ticks 2 to 5, in microseconds.
    present_us: (u64, u64),
    /// `clock lists`: open a list window even where a surface would do.
    want_lists: bool,
    window: Option<Window>,
    /// The frame on screen, and the hands' rectangle in it.
    shown: u32,
    hands: Rect,
    events: u64,
    /// The day the title shows.
    day: u64,
    /// The close box was clicked.
    closing: bool,
    announced: bool,
}

static mut S: Clock = Clock {
    gui: Gui::new(),
    start: None,
    surface: None,
    list: None,
    sent: 0,
    ticks: 0,
    present_us: (u64::MAX, 0),
    want_lists: false,
    window: None,
    shown: 0,
    hands: Rect::EMPTY,
    events: 0,
    day: u64::MAX,
    closing: false,
    announced: false,
};
static mut EXEC: Executor<3, 128> = Executor::new();

fn st() -> &'static mut Clock {
    unsafe { &mut *core::ptr::addr_of_mut!(S) }
}

fn exec() -> &'static mut Executor<3, 128> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

/// A point `r` pixels from the centre at `a` half-degrees clockwise from
/// 12 o'clock, in `SUB`ths of a pixel.
fn polar(a: i32, r: i32) -> (i32, i32) {
    (C * SUB + r * sin_half_deg(a) / (16384 / SUB), C * SUB - r * cos_half_deg(a) / (16384 / SUB))
}

/// A hand from `back` pixels behind the centre to `len` in front.
fn hand<D: Draw>(c: &mut D, a: i32, back: i32, len: i32, width: i32, colour: u32) -> Rect {
    let (x0, y0) = polar(a + 360, back);
    let (x1, y1) = polar(a, len);
    c.capsule(x0, y0, x1, y1, width, colour)
}

/// Draw rows `y0..y0 + BAND` of the dial into the dial frame.
fn dial_band(y0: i32) {
    if let Some(s) = st().surface {
        dial_rows(&s.canvas(DIAL), y0);
    } else if let Some(l) = st().list {
        dial_rows(&l.pen(DIAL), y0);
    }
}

fn dial_rows<D: Draw>(dial: &D, y0: i32) {
    let rows = Rect::new(0, y0, W, BAND).intersect(&Rect::new(0, 0, W, H));
    let mut c = dial.view(rows);
    let dy = y0 * SUB;
    c.fill(c.bounds(), BACKGROUND);
    c.disc(C * SUB, C * SUB - dy, R * SUB, RIM);
    c.disc(C * SUB, C * SUB - dy, (R - 5) * SUB, FACE_COLOUR);
    for i in 0..60 {
        let hour = i % 5 == 0;
        let (x0, y0m) = polar(i * 12, if hour { R - 22 } else { R - 15 });
        let (x1, y1) = polar(i * 12, R - 11);
        c.capsule(x0, y0m - dy, x1, y1 - dy, if hour { 4 * SUB } else { 3 * SUB / 2 }, MARK);
    }
    for (a, label) in [(0, &b"12"[..]), (180, b"3"), (360, b"6"), (540, b"9")] {
        let (x, y) = polar(a, R - 36);
        let len = label.len() as i32;
        c.text(x / SUB - CHAR_W * len / 2, (y - dy) / SUB - CHAR_H / 2, label, MARK, None);
    }
}

/// Draw the time `t` into frame `k`: the dial, the hands, the readout.
/// The hands' rectangle.
fn draw(k: u32, t: &Civil) -> Rect {
    if let Some(s) = st().surface {
        draw_on(&mut s.canvas(k), &s.canvas(DIAL), t)
    } else if let Some(l) = st().list {
        draw_on(&mut l.pen(k), &l.pen(DIAL), t)
    } else {
        Rect::EMPTY
    }
}

fn draw_on<D: Draw>(c: &mut D, dial: &D, t: &Civil) -> Rect {
    let c = &mut *c;
    c.blit(dial, dial.bounds(), 0, 0);
    let (h, m, sec) = (t.hour as i32 % 12, t.minute as i32, t.second as i32);
    // Half-degrees: the hour hand turns 60 an hour and 1 a minute, the
    // minute hand 12 a minute and 1 every 5 seconds, the second hand 12 a
    // second.
    let mut d = hand(c, h * 60 + m, 12, 52, 7 * SUB, HAND);
    d = d.union(&hand(c, m * 12 + sec / 5, 14, 80, 5 * SUB, HAND));
    d = d.union(&hand(c, sec * 12, 20, 86, 2 * SUB, SECOND));
    d = d.union(&c.disc(C * SUB, C * SUB, 6 * SUB, HAND));
    c.disc(C * SUB, C * SUB, 3 * SUB, SECOND);
    let mut text = Text::new();
    let _ = write!(text, "{:02}:{:02}:{:02}", t.hour, t.minute, t.second);
    c.text((W - CHAR_W * text.len as i32) / 2, FACE + 6, text.as_bytes(), TEXT, None);
    d
}

/// The readout's rows.
const READOUT: Rect = Rect::new(0, FACE, W, H - FACE);

/// The time now.
fn now() -> (Civil, u64) {
    let g = st().gui;
    let tb = st().start.map_or(1, |s| s.timebase);
    let ns = now_ns(g.epoch_ns, tb);
    (civil(ns / 1_000_000_000), ns)
}

/// A short string on the stack.
struct Text {
    buf: [u8; 32],
    len: usize,
}

impl Text {
    fn new() -> Text {
        Text { buf: [0; 32], len: 0 }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl Write for Text {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// Answer `#start` with `#exited(code)` and end. Capabilities belong to
/// the domain, not the actor, so drop them first: the window closes, and
/// nothing is left to keep the domain's memory.
fn finish(code: u64) -> ! {
    let a = st();
    if let Some(w) = a.window.take() {
        w.close();
    }
    if let Some(s) = a.surface.take() {
        let _ = rt::drop_cap(s.buf);
    }
    a.list = None;
    let g = a.gui;
    for c in [g.display, g.memory, g.timer, g.domain] {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
    if let Some(s) = a.start.take() {
        let _ = s.exit(code);
        let _ = rt::drop_cap(s.console.0);
    }
    if g.me != NO_CAP {
        let _ = rt::drop_cap(g.me);
    }
    rt::exit()
}

/// Open a window: a surface window if the display takes the surface,
/// else a list window. Then draw the dial.
async fn open() -> Result<Window, Error> {
    let g = st().gui;
    if !st().want_lists {
        let (s, shared) = Surface::new(g.memory, g.domain, W as u32, H as u32, 3).await?;
        let events = events_cap(g.me, EVENTS)?;
        match Display(g.display).window(&s, shared, events).await {
            Ok(w) => {
                let a = st();
                (a.surface, a.window) = (Some(s), Some(w));
                dial().await?;
                return Ok(w);
            }
            // A bridge proxy refuses buffer capabilities: the display is on
            // another instance. Draw with commands instead.
            Err(Error::BadCap) => {
                let _ = rt::drop_cap(s.buf);
            }
            Err(e) => return Err(e),
        }
    }
    let w = open_list().await?;
    dial().await?;
    Ok(w)
}

/// Open a list window of three layers, as the surface's frames.
async fn open_list() -> Result<Window, Error> {
    let g = st().gui;
    let events = events_cap(g.me, EVENTS)?;
    let l = Display(g.display).list_window(W as u32, H as u32, 3, events, &QUEUE).await?;
    let a = st();
    (a.list, a.window) = (Some(l), Some(l.window));
    Ok(l.window)
}

/// The dial, a band at a time: a slow machine never runs a handler past
/// its slice. A list window's bands go out as they are recorded.
async fn dial() -> Result<(), Error> {
    let g = st().gui;
    let mut y = 0;
    while y < H {
        dial_band(y);
        y += BAND;
        match st().list {
            Some(l) => l.flush().await?,
            None => sleep(g.timer, 1).await,
        }
    }
    Ok(())
}

/// Draw the time into the frame not on screen and present it.
async fn tick() {
    let a = st();
    let Some(w) = a.window else { return };
    let (t, ns) = now();
    let k = 1 - a.shown;
    let first = !a.announced;
    let t0 = rt::time();
    let hands = draw(k, &t);
    let drew_us = (rt::time() - t0) * 1_000_000 / a.start.map_or(1, |s| s.timebase.max(1));
    let damage = if first { Rect::new(0, 0, W, H) } else { hands.union(&a.hands).union(&READOUT) };
    let day = ns / 1_000_000_000 / 86_400;
    if day != a.day {
        a.day = day;
        let mut title = Text::new();
        let _ = write!(title, "{} {} {} {}", WEEKDAYS[t.weekday as usize], t.day, MONTHS[t.month as usize - 1], t.year);
        let _ = w.title(core::str::from_utf8(title.as_bytes()).unwrap_or("")).await;
    }
    let p0 = rt::time();
    let shown = match a.list {
        Some(l) => l.present(k, damage).await,
        None => w.present(k, damage).await,
    };
    if shown.is_err() {
        return;
    }
    let a = st();
    a.shown = k;
    a.hands = hands;
    a.ticks += 1;
    if (2..=5).contains(&a.ticks) {
        let us = (rt::time() - p0) * 1_000_000 / a.start.map_or(1, |s| s.timebase.max(1));
        a.present_us = (a.present_us.0.min(us), a.present_us.1.max(us));
    }
    let tick_bytes = QUEUE.sent() - a.sent;
    a.sent = QUEUE.sent();
    if first {
        a.announced = true;
        rt::println!("clock: window at {},{}, showing {:02}:{:02}:{:02} (a frame drawn in {} us)", w.x, w.y, t.hour, t.minute, t.second, drew_us);
        if a.list.is_some() {
            rt::println!("clock: a list window: {} bytes of draw lists for the dial and the first frame", QUEUE.sent());
        }
    }
    if a.list.is_some() && a.ticks == 5 {
        rt::println!("clock: a tick sends {} bytes of draw lists; ticks 2 to 5 took {} to {} us to draw and show", tick_bytes, a.present_us.0, a.present_us.1);
    }
}

/// Open the window, then show the time every second.
async fn run() {
    match open().await {
        Ok(w) => {
            if let Ok(asked) = w.watch() {
                let _ = exec().spawn(watch(asked));
            }
        }
        Err(e) => {
            rt::println!("clock: could not open a window: {:?}", e);
            finish(1);
        }
    }
    let timer = st().gui.timer;
    loop {
        tick().await;
        // Sleep until just after the next whole second.
        let tb = st().start.map_or(1, |s| s.timebase);
        let (_, ns) = now();
        let left = 1_000_000_000 - ns % 1_000_000_000;
        sleep(timer, left * tb / 1_000_000_000 + tb / 1000).await;
    }
}

/// Wait for the window to close; unless the user closed it, open it
/// again on the same surface.
async fn watch(mut asked: rt::exec::Asked) {
    loop {
        asked.await;
        let a = st();
        if let Some(w) = a.window.take() {
            w.close();
        }
        let tb = a.start.map_or(1, |s| s.timebase);
        let reopened = if a.list.is_some() {
            // The compositor's layers went with the window: draw the dial
            // into the new one.
            reopen_list(tb / 20, 100).await
        } else {
            let (g, Some(mut s)) = (a.gui, a.surface) else { return };
            let r = reopen(Display(g.display), &mut s, g.memory, g.me, EVENTS, g.timer, tb / 20, 100).await;
            st().surface = Some(s);
            r
        };
        match reopened {
            Ok(w) => {
                let a = st();
                a.window = Some(w);
                a.day = u64::MAX;
                a.announced = false;
                rt::println!("clock: window reopened at {},{}", w.x, w.y);
                match w.watch() {
                    Ok(next) => asked = next,
                    Err(_) => return,
                }
            }
            Err(e) => {
                rt::println!("clock: no window any more ({:?})", e);
                finish(1);
            }
        }
    }
}

/// [`reopen`] for a list window: try again while the display answers
/// `Dead` (a compositor restarting), then draw the dial anew.
async fn reopen_list(pause: u64, tries: u32) -> Result<Window, Error> {
    let timer = st().gui.timer;
    let mut last = Error::Dead;
    for _ in 0..tries {
        match open_list().await {
            Ok(w) => {
                dial().await?;
                return Ok(w);
            }
            Err(e) => last = e,
        }
        sleep(timer, pause).await;
    }
    Err(last)
}

fn event(e: Event) {
    let a = st();
    if let Event::Close = e {
        a.closing = true;
        rt::println!("clock: closed");
        finish(0);
    }
    a.events += 1;
    if a.events % 8 == 0 {
        if let Some(w) = a.window {
            let _ = w.ack(8);
        }
    }
}

fn clock(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    let a = st();
    if a.gui.take(d) {
        return;
    }
    if d.badge == EVENTS {
        if let Ok(Some(e)) = Event::decode(d, &[]) {
            event(e);
        }
        return;
    }
    let Some(start) = Started::from(d) else { return };
    let Ok(start) = start.keep() else { return };
    a.start = Some(start);
    a.want_lists = start.args.words().any(|w| w == "lists");
    if !a.gui.ready() || a.gui.timer == NO_CAP {
        let mut console = start.console;
        let _ = write!(console, "clock: no display here: run it from the terminal window\r\n");
        finish(1);
    }
    if exec().spawn(run()).is_err() {
        finish(1);
    }
}

// What it needs from the root actor (see `rt::manifest!`).
rt::manifest!(window);
rt::entry!(_start, clock);
