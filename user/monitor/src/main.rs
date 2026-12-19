//! The system monitor: a window that shows, once a second, what every
//! hart and domain is doing, from the kernel's trace service.
//!
//! Run it from the terminal window's shell: `run monitor &`. The root
//! actor gives it what every graphical program gets (`rt::program::Gui`)
//! and, because it is the monitor, the trace service through a
//! capability that may only `#snapshot` (`Setup::Observe`, badge
//! `abi::snapshot::OBSERVER`): it can watch the system, but not stop,
//! dump or clear the trace. Run from any other shell it has no display,
//! says so and exits with code 1.
//!
//! Each second it asks for a snapshot (`rt::trace::Tracer::snapshot`,
//! layout `abi::snapshot`), in as many parts as the domains need, and
//! draws:
//!
//! * the harts: how busy each was in user handlers, as a number and a
//!   graph of the last `HISTORY` seconds;
//! * the domains, busiest first: their name, actors, messages waiting in
//!   their mailboxes (and in the fullest), their share of one hart over
//!   the last second, what is left of a CPU budget (`#exhausted`
//!   suspends them; they show in red), their pages, and what the root
//!   actor granted a program it ran from the disk, by its manifest
//!   (`abi::snapshot::grant`: `console` and the rest, such as `window
//!   observe` for the monitor itself; `-` for the services root started
//!   itself);
//! * the flows: messages from one domain to another per second, from the
//!   kernel's trace rings. The snapshot turns recording on if it is off
//!   (`monitor notrace` does not; then there are no flows).
//!
//! It draws through `rt::gfx::Draw`, like the clock: a surface window
//! where the display takes one, a list window (two layers) where it does
//! not, as on another instance (`beta:run monitor &` shows beta's harts
//! and domains here), or with `monitor lists`.
//!
//! `monitor check` also asks the trace service to `#stop` through its
//! capability, which must be refused, and says so (`demo=monitor`). It
//! prints `monitor: window at X,Y, ...` on the kernel console once its
//! first frame is on screen. The close box ends it, as it ends the clock.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::abi::snapshot::{self as snap, Reader};
use rt::abi::{Delivery, Error, PAYLOAD_MAX, NO_CAP};
use rt::display::{events_cap, Display, Event, ListWindow, Queue, Surface, Window};
use rt::exec::{sleep, Executor};
use rt::gfx::{rgb, Draw, Rect};
use rt::program::{Gui, Started};
use rt::trace::Tracer;

/// The badge on the event capability the app gives the compositor.
const EVENTS: u64 = 1 << 63 | 0x30;

/// The window, in pixels.
const W: i32 = 800;
const H: i32 = 424;
/// The layout's grid: columns 8 pixels apart and rows 16, which leaves
/// room around the font's smaller cells (`rt::gfx::CHAR_W`, `CHAR_H`).
const CW: i32 = 8;
const LH: i32 = 16;
/// Where the harts' graphs start, and each one's size.
const HARTS_Y: i32 = 24;
const GRAPH_Y: i32 = HARTS_Y + 18;
const GRAPH_H: i32 = 30;
/// Seconds of history in each hart's graph, and pixels per second.
const HISTORY: usize = 32;
const STEP: i32 = 4;
/// The domain table: its header row, its first row and how many rows.
const TABLE_Y: i32 = 84;
const ROWS_Y: i32 = TABLE_Y + LH + 2;
const ROWS: usize = 14;
/// The flows: header and rows.
const FLOWS_Y: i32 = ROWS_Y + ROWS as i32 * LH + 8;
const FLOW_ROWS: usize = 4;
/// Columns of the table (in pixels from the left).
const X: i32 = 8;
const COL_NAME: i32 = X;
const COL_ACT: i32 = X + 13 * CW;
const COL_MAIL: i32 = X + 18 * CW;
const COL_CPU: i32 = X + 30 * CW;
const COL_BUDGET: i32 = X + 45 * CW;
const COL_PAGES: i32 = X + 60 * CW;
const COL_GRANTS: i32 = X + 67 * CW;
/// Characters of grants shown; longer lists end in `+`.
const GRANTS_W: usize = ((W - COL_GRANTS) / CW) as usize - 1;
/// Bars in the table: mailbox and CPU, both 10 cells wide.
const BAR_W: i32 = 10 * CW;

pub const BACKGROUND: u32 = rgb(30, 33, 40);
pub const PANEL: u32 = rgb(40, 44, 54);
pub const TEXT: u32 = rgb(220, 220, 220);
pub const DIM: u32 = rgb(140, 146, 160);
pub const HEAD: u32 = rgb(150, 200, 255);
pub const CPU: u32 = rgb(96, 200, 120);
pub const MAIL: u32 = rgb(230, 176, 64);
pub const BUDGET: u32 = rgb(100, 150, 230);
pub const ALERT: u32 = rgb(230, 80, 70);
pub const TRACK: u32 = rgb(56, 62, 76);

/// The most domains and harts kept.
const MAX_DOMAINS: usize = 96;
const MAX_HARTS: usize = 8;

/// What the list window's pens record into.
static QUEUE: Queue = Queue::new();

/// One snapshot part, copied out of the receive page.
static mut PART: [u8; PAYLOAD_MAX] = [0; PAYLOAD_MAX];

/// What the last sample saw, and what it was worked out from.
struct Sample {
    /// Domains, and each one's share of a hart over the last interval in
    /// tenths of a percent, in the order they are shown.
    domains: [snap::Domain; MAX_DOMAINS],
    share: [u32; MAX_DOMAINS],
    n: usize,
    total: u16,
    actors: u16,
    recording: bool,
    harts: usize,
    /// Each hart's busy ticks at the last sample, and its busy share
    /// (percent) for each of the last `HISTORY` seconds, newest last.
    busy: [u64; MAX_HARTS],
    history: [[u8; HISTORY]; MAX_HARTS],
    /// The flows of the last interval, per second.
    flows: [snap::Flow; snap::MAX_FLOWS],
    flow_n: usize,
    /// When the last sample was taken (ticks), and the timebase.
    now: u64,
    timebase: u64,
    /// CPU ticks each domain had used at the last sample (by id).
    prev: [(u32, u64); MAX_DOMAINS],
    prev_n: usize,
    samples: u64,
}

struct Monitor {
    gui: Gui,
    start: Option<Started>,
    surface: Option<Surface>,
    list: Option<ListWindow>,
    want_lists: bool,
    record: bool,
    check: bool,
    window: Option<Window>,
    shown: u32,
    events: u64,
    s: Sample,
}

static mut S: Monitor = Monitor {
    gui: Gui::new(),
    start: None,
    surface: None,
    list: None,
    want_lists: false,
    record: true,
    check: false,
    window: None,
    shown: 0,
    events: 0,
    s: Sample {
        domains: [snap::Domain { id: 0, actors: 0, flags: 0, queued: 0, deepest: 0, cpu_used: 0, cpu_left: 0, pages: 0, pages_left: 0, grants: 0, kmem_used: 0, kmem_quota: 0, name: [0; snap::NAME] }; MAX_DOMAINS],
        share: [0; MAX_DOMAINS],
        n: 0,
        total: 0,
        actors: 0,
        recording: false,
        harts: 0,
        busy: [0; MAX_HARTS],
        history: [[0; HISTORY]; MAX_HARTS],
        flows: [snap::Flow { from: 0, to: 0, count: 0 }; snap::MAX_FLOWS],
        flow_n: 0,
        now: 0,
        timebase: 1,
        prev: [(0, 0); MAX_DOMAINS],
        prev_n: 0,
        samples: 0,
    },
};
static mut EXEC: Executor<3, 128> = Executor::new();

fn st() -> &'static mut Monitor {
    unsafe { &mut *core::ptr::addr_of_mut!(S) }
}

fn exec() -> &'static mut Executor<3, 128> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

fn part() -> &'static mut [u8; PAYLOAD_MAX] {
    unsafe { &mut *core::ptr::addr_of_mut!(PART) }
}

/// A short string on the stack.
struct Text {
    buf: [u8; 72],
    len: usize,
}

impl Text {
    fn new() -> Text {
        Text { buf: [0; 72], len: 0 }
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

macro_rules! text {
    ($($arg:tt)*) => {{
        let mut t = Text::new();
        let _ = write!(t, $($arg)*);
        t
    }};
}

/// Take a sample: every part of a snapshot, and what changed since the
/// last one.
async fn sample() -> Result<(), Error> {
    let tracer = Tracer(st().gui.tracer);
    let record = st().record;
    let len = tracer.snapshot(0, record, part()).await?;
    let Some(r) = Reader::new(&part()[..len]) else { return Err(Error::BadAddr) };
    let h = r.header;
    let s = &mut st().s;
    let dt = h.now.saturating_sub(s.now).max(1);
    let first = s.samples == 0;
    // Harts.
    s.harts = (h.harts as usize).min(MAX_HARTS);
    for i in 0..s.harts {
        let busy = r.hart(i).busy;
        let pct = if first { 0 } else { (busy.saturating_sub(s.busy[i]) * 100 / dt).min(100) as u8 };
        s.busy[i] = busy;
        s.history[i].copy_within(1.., 0);
        s.history[i][HISTORY - 1] = pct;
    }
    // Flows, per second (none the first time: they span an unknown time).
    s.flow_n = 0;
    for i in 0..(h.flows as usize).min(snap::MAX_FLOWS) {
        let mut f = r.flow(i);
        f.count = (f.count as u64 * h.timebase / dt) as u32;
        if !first && f.count > 0 {
            s.flows[s.flow_n] = f;
            s.flow_n += 1;
        }
    }
    s.total = h.domains_total;
    s.actors = h.actors;
    s.recording = h.flags & snap::RECORDING != 0;
    s.timebase = h.timebase.max(1);
    let (now, mut got) = (h.now, 0usize);
    let mut part_n = h.domains as usize;
    loop {
        let r = Reader::new(&part()[..]).ok_or(Error::BadAddr)?;
        for i in 0..part_n {
            if got < MAX_DOMAINS {
                st().s.domains[got] = r.domain(i);
                got += 1;
            }
        }
        let next = r.header.first as usize + part_n;
        if part_n == 0 || next >= r.header.domains_total as usize || got >= MAX_DOMAINS {
            break;
        }
        let len = tracer.snapshot(next as u16, false, part()).await?;
        let r = Reader::new(&part()[..len]).ok_or(Error::BadAddr)?;
        part_n = r.header.domains as usize;
    }
    let s = &mut st().s;
    s.n = got;
    // Shares of a hart, from the CPU each domain used since last time.
    for i in 0..s.n {
        let d = s.domains[i];
        let before = s.prev[..s.prev_n].iter().find(|p| p.0 == d.id).map(|p| p.1);
        s.share[i] = match before {
            Some(b) if !first => (d.cpu_used.saturating_sub(b) * 1000 / dt).min(9999) as u32,
            _ => 0,
        };
    }
    s.prev_n = s.n;
    for i in 0..s.n {
        s.prev[i] = (s.domains[i].id, s.domains[i].cpu_used);
    }
    // Busiest first, then the fullest mailboxes, then by id.
    for i in 1..s.n {
        let mut j = i;
        while j > 0 && key(s, j) < key(s, j - 1) {
            s.domains.swap(j, j - 1);
            s.share.swap(j, j - 1);
            j -= 1;
        }
    }
    s.now = now;
    s.samples += 1;
    Ok(())
}

fn key(s: &Sample, i: usize) -> (core::cmp::Reverse<u32>, core::cmp::Reverse<u32>, u32) {
    (core::cmp::Reverse(s.share[i]), core::cmp::Reverse(s.domains[i].queued), s.domains[i].id)
}

/// A domain's name for the flows: its name, `kernel`, `irq` or `dN`.
fn name_of(s: &Sample, id: u32) -> Text {
    if id == snap::INTERRUPTS {
        return text!("irq");
    }
    match s.domains[..s.n].iter().find(|d| d.id == id) {
        Some(d) if !d.name().is_empty() => text!("{}", d.name()),
        _ => text!("d{}", id),
    }
}

/// A bar `w` pixels wide at `x, y`, `fill` of `of` filled.
fn bar<D: Draw>(c: &mut D, x: i32, y: i32, w: i32, fill: u64, of: u64, colour: u32) {
    c.fill(Rect::new(x, y + 4, w, LH - 8), TRACK);
    if of > 0 && fill > 0 {
        let px = ((fill.min(of) * w as u64).div_ceil(of)) as i32;
        c.fill(Rect::new(x, y + 4, px.max(1), LH - 8), colour);
    }
}

/// The header line and the harts.
fn draw_harts<D: Draw>(c: &mut D) {
    let s = &st().s;
    c.fill(Rect::new(0, 0, W, TABLE_Y - 4), BACKGROUND);
    let head = text!("{} harts  {} domains  {} actors  trace {}", s.harts, s.total, s.actors, if s.recording { "on" } else { "off" });
    c.text(X, 4, head.as_bytes(), HEAD, Some(BACKGROUND));
    let per = (W - X) / s.harts.max(1) as i32;
    for h in 0..s.harts {
        let x = X + h as i32 * per;
        let now = s.history[h][HISTORY - 1];
        let label = text!("hart {} {:3}%", h, now);
        c.text(x, HARTS_Y, label.as_bytes(), TEXT, Some(BACKGROUND));
        // As many of the last seconds as fit (all of them up to 4 harts).
        let fit = (((per - CW) / STEP) as usize).min(HISTORY);
        c.fill(Rect::new(x, GRAPH_Y, fit as i32 * STEP, GRAPH_H), PANEL);
        for (k, &p) in s.history[h][HISTORY - fit..].iter().enumerate() {
            let bh = (p as i32 * GRAPH_H + 99) / 100;
            if bh > 0 {
                c.fill(Rect::new(x + k as i32 * STEP, GRAPH_Y + GRAPH_H - bh, STEP - 1, bh), CPU);
            }
        }
    }
}

/// The domain table, `ROWS` busiest.
fn draw_table<D: Draw>(c: &mut D) {
    let s = &st().s;
    c.fill(Rect::new(0, TABLE_Y - 4, W, FLOWS_Y - TABLE_Y), BACKGROUND);
    let cols = [(COL_NAME, "domain"), (COL_ACT, "act"), (COL_MAIL, "mail"), (COL_CPU, "cpu"), (COL_BUDGET, "budget"), (COL_PAGES, "pages"), (COL_GRANTS, "granted")];
    for (x, t) in cols {
        c.text(x, TABLE_Y, t.as_bytes(), DIM, Some(BACKGROUND));
    }
    for (i, d) in s.domains[..s.n.min(ROWS)].iter().enumerate() {
        let y = ROWS_Y + i as i32 * LH;
        if i % 2 == 1 {
            c.fill(Rect::new(0, y, W, LH), PANEL);
        }
        let bg = if i % 2 == 1 { PANEL } else { BACKGROUND };
        let suspended = d.flags & snap::SUSPENDED != 0;
        let name = if d.name().is_empty() { text!("d{}", d.id) } else { text!("{}", d.name()) };
        c.text(COL_NAME, y, name.as_bytes(), if suspended { ALERT } else { TEXT }, Some(bg));
        c.text(COL_ACT, y, text!("{:3}", d.actors).as_bytes(), TEXT, Some(bg));
        // Mailboxes: the bar is full at 64 messages waiting.
        bar(c, COL_MAIL, y, 6 * CW, d.queued as u64, 64, if d.deepest >= 32 { ALERT } else { MAIL });
        c.text(COL_MAIL + 7 * CW, y, text!("{:3}", d.queued.min(999)).as_bytes(), TEXT, Some(bg));
        let share = s.share[i];
        bar(c, COL_CPU, y, 8 * CW, share as u64, 1000, CPU);
        c.text(COL_CPU + 9 * CW, y, text!("{:3}%", (share + 5) / 10).as_bytes(), TEXT, Some(bg));
        if d.cpu_left == snap::UNLIMITED {
            c.text(COL_BUDGET, y, b"-", DIM, Some(bg));
        } else {
            // What is left of the budget, and how many seconds of it.
            let left_ms = d.cpu_left * 1000 / s.timebase;
            let colour = if suspended { ALERT } else { BUDGET };
            bar(c, COL_BUDGET, y, 6 * CW, d.cpu_left, d.cpu_left + d.cpu_used, colour);
            c.text(COL_BUDGET + 7 * CW, y, text!("{}.{}s", left_ms / 1000, left_ms % 1000 / 100).as_bytes(), TEXT, Some(bg));
        }
        c.text(COL_PAGES, y, text!("{:5}", d.pages).as_bytes(), TEXT, Some(bg));
        let g = grants(d.grants);
        let colour = if d.grants & snap::grant::RUN != 0 { TEXT } else { DIM };
        c.text(COL_GRANTS, y, &g.as_bytes()[..g.as_bytes().len().min(GRANTS_W + 1)], colour, Some(bg));
    }
}

/// What a domain was granted, as words: `-` for one root did not run
/// from the disk, else `console` and its manifest's grants, cut to
/// `GRANTS_W` characters with a `+`.
fn grants(g: u32) -> Text {
    if g & snap::grant::RUN == 0 {
        return text!("-");
    }
    let mut t = text!("console");
    snap::grant::each(g, |n| {
        let _ = write!(t, " {}", n);
    });
    if t.len > GRANTS_W + 1 {
        t.len = GRANTS_W;
        let _ = t.write_str("+");
    }
    t
}

/// The busiest flows.
fn draw_flows<D: Draw>(c: &mut D) {
    let s = &st().s;
    c.fill(Rect::new(0, FLOWS_Y - 4, W, H - FLOWS_Y + 4), BACKGROUND);
    let head = if s.recording { "messages/s" } else { "messages/s (the trace is off)" };
    c.text(X, FLOWS_Y, head.as_bytes(), DIM, Some(BACKGROUND));
    let top = s.flows[..s.flow_n].iter().map(|f| f.count).max().unwrap_or(0) as u64;
    // Two columns of `FLOW_ROWS`.
    for (i, f) in s.flows[..s.flow_n.min(2 * FLOW_ROWS)].iter().enumerate() {
        let x = X + (i / FLOW_ROWS) as i32 * (W / 2);
        let y = FLOWS_Y + LH + 2 + (i % FLOW_ROWS) as i32 * LH;
        let t = text!("{:>10} > {:<10}", name_of(s, f.from).as_str(), name_of(s, f.to).as_str());
        c.text(x, y, t.as_bytes(), TEXT, Some(BACKGROUND));
        bar(c, x + 24 * CW, y, 4 * CW, f.count as u64, top, HEAD);
        c.text(x + 29 * CW, y, text!("{:4}", f.count.min(9999)).as_bytes(), TEXT, Some(BACKGROUND));
    }
}

impl Text {
    fn as_str(&self) -> &str {
        core::str::from_utf8(self.as_bytes()).unwrap_or("?")
    }
}

/// Answer `#start` with `#exited(code)` and end, dropping every
/// capability first (they belong to the domain).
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
    for c in [g.display, g.memory, g.timer, g.domain, g.tracer, g.shells, g.spawn_domain] {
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
/// else a list window.
async fn open() -> Result<Window, Error> {
    let g = st().gui;
    if !st().want_lists {
        let (s, shared) = Surface::new(g.memory, g.domain, W as u32, H as u32, 2).await?;
        let events = events_cap(g.me, EVENTS)?;
        match Display(g.display).window(&s, shared, events).await {
            Ok(w) => {
                let a = st();
                (a.surface, a.window) = (Some(s), Some(w));
                return Ok(w);
            }
            // A bridge proxy refuses buffer capabilities: the display is on
            // another instance.
            Err(Error::BadCap) => {
                let _ = rt::drop_cap(s.buf);
            }
            Err(e) => return Err(e),
        }
    }
    let events = events_cap(g.me, EVENTS)?;
    let l = Display(g.display).list_window(W as u32, H as u32, 2, events, &QUEUE).await?;
    let a = st();
    (a.list, a.window) = (Some(l), Some(l.window));
    Ok(l.window)
}

/// Draw the sample into the frame not on screen and show it. A list
/// window's sections go out one at a time, so no draw list overflows.
async fn show() -> Result<(), Error> {
    let a = st();
    let Some(w) = a.window else { return Ok(()) };
    let k = 1 - a.shown;
    let all = Rect::new(0, 0, W, H);
    if let Some(s) = a.surface {
        let mut c = s.canvas(k);
        draw_harts(&mut c);
        draw_table(&mut c);
        draw_flows(&mut c);
        w.present(k, all).await?;
    } else if let Some(l) = a.list {
        draw_harts(&mut l.pen(k));
        l.flush().await?;
        draw_table(&mut l.pen(k));
        l.flush().await?;
        draw_flows(&mut l.pen(k));
        l.present(k, all).await?;
    }
    st().shown = k;
    Ok(())
}

/// Through a capability that may only `#snapshot`, `#stop` must be
/// refused (`monitor check`).
async fn check() {
    let t = st().gui.tracer;
    let m = rt::trace::TraceRequest::Stop.encode().message;
    let refused = match rt::exec::ask(t, &m) {
        Ok(a) => matches!(rt::trace::TraceReply::decode(&*a.await, &[]), Ok(rt::trace::TraceReply::Error { .. })),
        Err(_) => false,
    };
    rt::println!("monitor: the trace service {} #stop through the monitor's capability", if refused { "refused" } else { "ACCEPTED" });
}

/// Open the window, then sample and show once a second.
async fn run() {
    let w = match open().await {
        Ok(w) => w,
        Err(e) => {
            match Display(st().gui.display).size().await {
                Ok((sw, sh)) if e == Error::BadAddr && (sw < W as u32 || sh < H as u32) => {
                    rt::println!("monitor: needs a {}x{} window, and the screen is {}x{}", W, H, sw, sh)
                }
                _ => rt::println!("monitor: could not open a window: {:?}", e),
            }
            finish(1);
        }
    };
    if st().check {
        check().await;
    }
    let timer = st().gui.timer;
    let tb = st().start.map_or(1, |s| s.timebase);
    loop {
        if let Err(e) = sample().await {
            rt::println!("monitor: no snapshot: {:?}", e);
            finish(1);
        }
        if show().await.is_err() {
            // The window is gone (closed, or the compositor restarted).
            finish(1);
        }
        let s = &st().s;
        if s.samples == 1 {
            let _ = w.title("every second").await;
            rt::println!("monitor: window at {},{}, showing {} harts, {} domains, {} actors{}", w.x, w.y, s.harts, s.total, s.actors, if st().list.is_some() { " (a list window)" } else { "" });
        }
        if s.samples == 2 {
            let s = &st().s;
            let busiest = if s.n > 0 { name_of(s, s.domains[0].id) } else { text!("none") };
            rt::println!("monitor: busiest domain {} at {}% of a hart; {} flows", busiest.as_str(), (s.share[0] + 5) / 10, s.flow_n);
            // What the snapshot says root granted the monitor itself.
            if let Some(d) = s.domains[..s.n].iter().find(|d| d.name() == "monitor") {
                rt::println!("monitor: granted to monitor: {}", grants(d.grants).as_str());
            }
        }
        sleep(timer, tb).await;
    }
}

fn event(e: Event) {
    let a = st();
    if let Event::Close = e {
        rt::println!("monitor: closed");
        finish(0);
    }
    a.events += 1;
    if a.events % 8 == 0 {
        if let Some(w) = a.window {
            let _ = w.ack(8);
        }
    }
}

fn monitor(_state: usize, d: &'static Delivery) {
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
    for w in start.args.words() {
        match w {
            "lists" => a.want_lists = true,
            "notrace" => a.record = false,
            "check" => a.check = true,
            _ => {}
        }
    }
    if !a.gui.ready() || a.gui.timer == NO_CAP || a.gui.tracer == NO_CAP {
        let mut console = start.console;
        let why = if a.gui.ready() { "no trace service for it" } else { "no display here: run it from the terminal window" };
        let _ = write!(console, "monitor: {}\r\n", why);
        finish(1);
    }
    if exec().spawn(run()).is_err() {
        finish(1);
    }
}

// What it needs from the root actor (see `rt::manifest!`).
rt::manifest!(window, observe);
rt::entry!(_start, monitor);
