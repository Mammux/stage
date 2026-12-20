//! The app host: what every graphical program did by hand before the
//! toolkit. It takes the root actor's set-up and `#start`, opens a
//! window sized to the widget tree (a surface window, or a list window
//! when the display refuses the surface or the program is run with
//! `lists`), draws the tree into the frame not on screen and presents
//! it, turns events into widget actions, returns event credit, opens the
//! window again after a compositor restart, and on exit drops every
//! capability and answers `#start` with `#exited`.
//!
//! An app implements [`App`] and names itself with [`crate::app!`],
//! which makes the statics and the handler. The host runs three tasks
//! in the app's executor: `run` (opens the window, then draws whenever
//! the tree has damage), `watch` (reopens the window) and, if the app
//! asks for ticks, `ticker`.

use core::fmt::Write as _;

use rt::abi::{Delivery, Error, NO_CAP};
use rt::console::Console;
use rt::display::{events_cap, reopen, Display, Event, ListWindow, Queue, Surface, Window};
use rt::exec::{notified, sleep, Asked, Executor};
use rt::gfx::{Draw, Rect};
use rt::program::{Args, Gui, Started};

use crate::paint::Painter;
use crate::tree::{Action, Id, Ui};

/// The badge on the event capability the host gives the compositor.
pub const EVENTS: u64 = 1 << 63 | 0x0e17;
/// The notification bit that wakes the drawing task.
pub const REDRAW: u64 = 1 << 62;
/// The executor the host runs its tasks in.
pub type Exec = Executor<4, 96>;

/// A graphical program built from widgets.
pub trait App: 'static {
    /// Make the widgets, once, at `#start`. `args` are the program's.
    fn build(&mut self, ui: &mut Ui, ctx: &mut Ctx, args: &Args);

    /// A widget did something.
    fn action(&mut self, _ui: &mut Ui, _ctx: &mut Ctx, _a: Action) {}

    /// The window is on screen for the first time (or again, after a
    /// compositor restart), with its surface's top left at `at`.
    fn opened(&mut self, _ui: &mut Ui, _ctx: &mut Ctx, _at: (i32, i32)) {}

    /// Called every [`Ctx::every`] milliseconds, once asked for.
    fn tick(&mut self, _ui: &mut Ui, _ctx: &mut Ctx) {}

    /// The close box was clicked: exits with code 0 unless the app
    /// overrides it.
    fn close(&mut self, _ui: &mut Ui, ctx: &mut Ctx) {
        ctx.exit(0);
    }

    /// Draw area `id` (see [`Painter::area`]).
    fn area<D: Draw>(&mut self, _ui: &Ui, _id: Id, _d: &mut D) {}
}

/// Draws an app's areas.
struct Areas<'a, A: App>(&'a mut A);

impl<A: App> Painter for Areas<'_, A> {
    fn area<D: Draw>(&mut self, ui: &Ui, id: Id, d: &mut D) {
        self.0.area(ui, id, d)
    }
}

/// What an app can ask of the host, and what it may want to know.
pub struct Ctx {
    title: [u8; rt::display::TITLE_MAX],
    title_len: usize,
    title_new: bool,
    exit: Option<u64>,
    every_ms: u64,
    /// The program's capabilities from the root actor.
    pub gui: Gui,
    /// Timer ticks per second.
    pub timebase: u64,
    lists: bool,
}

impl Ctx {
    const fn new() -> Ctx {
        Ctx { title: [0; rt::display::TITLE_MAX], title_len: 0, title_new: false, exit: None, every_ms: 0, gui: Gui::new(), timebase: 1, lists: false }
    }

    /// The window's title (beside the label its starter chose).
    pub fn set_title(&mut self, s: &str) {
        let b = rt::utf8::floor(s.as_bytes(), self.title.len());
        self.title[..b.len()].copy_from_slice(b);
        self.title_len = b.len();
        self.title_new = true;
    }

    /// End the program with `code` once this call returns.
    pub fn exit(&mut self, code: u64) {
        self.exit = Some(code);
    }

    /// Call [`App::tick`] every `ms` milliseconds (0: stop).
    pub fn every(&mut self, ms: u64) {
        self.every_ms = ms;
    }

    /// The window draws through a draw list (it may be on another
    /// instance).
    pub fn lists(&self) -> bool {
        self.lists
    }
}

/// The host's state. [`crate::app!`] keeps one in a static.
pub struct Host {
    name: &'static str,
    queue: &'static Queue,
    attached: bool,
    start: Option<Started>,
    surface: Option<Surface>,
    list: Option<ListWindow>,
    window: Option<Window>,
    /// The frame on screen, and what was drawn into it that the other
    /// frame lacks.
    shown: u32,
    last: [Rect; 4],
    nlast: usize,
    events: u64,
    painting: bool,
    ticking: bool,
    closing: bool,
    want_lists: bool,
    announced: bool,
    pub ctx: Ctx,
}

impl Host {
    /// The host of program `name`, recording list-window commands into
    /// `queue`.
    pub const fn new(name: &'static str, queue: &'static Queue) -> Host {
        Host {
            name,
            queue,
            attached: false,
            start: None,
            surface: None,
            list: None,
            window: None,
            shown: 1,
            last: [Rect::EMPTY; 4],
            nlast: 0,
            events: 0,
            painting: false,
            ticking: false,
            closing: false,
            want_lists: false,
            announced: false,
            ctx: Ctx::new(),
        }
    }

    /// True the first time only: give the tree its room then.
    pub fn attach_once(&mut self) -> bool {
        !core::mem::replace(&mut self.attached, true)
    }

    /// The window, once open.
    pub fn window(&self) -> Option<Window> {
        self.window
    }

    /// The program's console, once started.
    pub fn console(&self) -> Option<Console> {
        self.start.map(|s| s.console)
    }
}

/// Everything the host works on, from the app's statics.
pub struct Parts<A: 'static> {
    pub app: &'static mut A,
    pub ui: &'static mut Ui,
    pub host: &'static mut Host,
    pub exec: &'static mut Exec,
}

/// How tasks reach the statics again after each `.await`.
pub type Get<A> = fn() -> Parts<A>;

/// The handler's work: every delivery goes here.
pub fn handle<A: App>(d: &'static Delivery, get: Get<A>) {
    let p = get();
    if p.exec.deliver(d) {
        return;
    }
    if p.host.ctx.gui.take(d) {
        return;
    }
    if d.badge == EVENTS {
        if let Ok(Some(e)) = Event::decode(d, &[]) {
            event(get, e);
        }
        return;
    }
    let Some(start) = Started::from(d) else { return };
    let Ok(start) = start.keep() else { return };
    let p = get();
    let h = &mut *p.host;
    h.start = Some(start);
    h.ctx.timebase = start.timebase.max(1);
    h.want_lists = start.args.words().any(|w| w == "lists");
    let g = h.ctx.gui;
    if !g.ready() || g.timer == NO_CAP {
        let mut console = start.console;
        let _ = write!(console, "{}: no display here: run it from the terminal window\r\n", h.name);
        finish(get, 1);
    }
    p.app.build(p.ui, &mut p.host.ctx, &start.args);
    if p.ui.overflowed() {
        rt::println!("{}: the widget tree is too small for its widgets", p.host.name);
    }
    if let Some(code) = p.host.ctx.exit {
        finish(get, code);
    }
    if p.exec.spawn(run(get)).is_err() {
        finish(get, 1);
    }
}

/// An event from the window: to the widgets, then to the app.
fn event<A: App>(get: Get<A>, e: Event) {
    let p = get();
    p.host.events += 1;
    if p.host.events.is_multiple_of(8) {
        if let Some(w) = p.host.window {
            let _ = w.ack(8);
        }
    }
    let action = match e {
        Event::Key { code, down, modifiers } => p.ui.key(code, down != 0, modifiers),
        Event::Pointer { x, y, buttons } => p.ui.pointer(x as i64 as i32, y as i64 as i32, buttons),
        Event::Focus { on } => {
            p.ui.window_focus(on != 0);
            None
        }
        Event::Close => {
            p.app.close(p.ui, &mut p.host.ctx);
            None
        }
    };
    if let Some(a) = action {
        p.app.action(p.ui, &mut p.host.ctx, a);
    }
    after(get);
}

/// After the app ran from the handler: exit if it asked to, start ticks
/// if it asked for them, draw if something changed.
fn after<A: App>(get: Get<A>) {
    let p = get();
    if let Some(code) = p.host.ctx.exit {
        finish(get, code);
    }
    if p.host.ctx.every_ms > 0 && !p.host.ticking && p.host.window.is_some() {
        p.host.ticking = true;
        if p.exec.spawn(ticker(get)).is_err() {
            p.host.ticking = false;
        }
    }
    let p = get();
    if p.ui.has_damage() || p.host.ctx.title_new {
        p.exec.notify(REDRAW);
    }
}

/// Open the window, then draw whenever there is damage.
async fn run<A: App>(get: Get<A>) {
    if let Err(e) = open(get).await {
        rt::println!("{}: could not open a window: {:?}", get().host.name, e);
        finish(get, 1);
    }
    if let Some(w) = get().host.window {
        if let Ok(asked) = w.watch() {
            let _ = get().exec.spawn(watch(get, asked));
        }
    }
    after(get);
    loop {
        paint(get).await;
        notified(REDRAW).await;
    }
}

/// Open a window the size the tree asks for (within the screen): a
/// surface window if the display takes the surface, else a list window.
async fn open<A: App>(get: Get<A>) -> Result<(), Error> {
    let g = get().host.ctx.gui;
    let (pw, ph) = get().ui.preferred();
    let (sw, sh) = Display(g.display).size().await.map(|(w, h)| (w as i32, h as i32)).unwrap_or((1024, 768));
    // Room for the frame and title bar the compositor adds.
    let (w, h) = (pw.clamp(16, (sw - 8).max(16)), ph.clamp(16, (sh - 40).max(16)));
    if !get().host.want_lists {
        let (s, shared) = Surface::new(g.memory, g.domain, w as u32, h as u32, 2).await?;
        let events = events_cap(g.me, EVENTS)?;
        match Display(g.display).window(&s, shared, events).await {
            Ok(win) => {
                let host = &mut *get().host;
                (host.surface, host.window) = (Some(s), Some(win));
                opened(get, w, h);
                return Ok(());
            }
            // A bridge proxy refuses buffer capabilities: the display is
            // on another instance. Draw with commands instead.
            Err(Error::BadCap) => {
                let _ = rt::drop_cap(s.buf);
            }
            Err(e) => return Err(e),
        }
    }
    let events = events_cap(g.me, EVENTS)?;
    let l = Display(g.display).list_window(w as u32, h as u32, 2, events, get().host.queue).await?;
    let host = &mut *get().host;
    (host.list, host.window) = (Some(l), Some(l.window));
    host.ctx.lists = true;
    opened(get, w, h);
    Ok(())
}

/// A window is open: lay the tree out in it, and draw it all.
fn opened<A: App>(get: Get<A>, w: i32, h: i32) {
    let p = get();
    p.ui.layout(w, h);
    p.host.shown = 1;
    p.host.nlast = 0;
    p.host.announced = false;
    if p.host.ctx.title_len > 0 {
        p.host.ctx.title_new = true;
    }
}

/// Draw the damage into the frame not on screen and present it, until
/// there is none. One drawing at a time: a second caller returns at once
/// (the first sees its damage when it looks again).
async fn paint<A: App>(get: Get<A>) {
    if core::mem::replace(&mut get().host.painting, true) {
        return;
    }
    while let Some(win) = get().host.window {
        if core::mem::replace(&mut get().host.ctx.title_new, false) {
            let c = &get().host.ctx;
            let mut t = [0u8; rt::display::TITLE_MAX];
            let n = c.title_len;
            t[..n].copy_from_slice(&c.title[..n]);
            let _ = win.title(core::str::from_utf8(&t[..n]).unwrap_or("")).await;
        }
        if !get().ui.has_damage() {
            break;
        }
        let (dmg, n) = get().ui.take_damage();
        let (last, nlast) = (get().host.last, get().host.nlast);
        let k = 1 - get().host.shown;
        let mut total = Rect::EMPTY;
        let mut failed = false;
        for r in dmg[..n].iter().chain(last[..nlast].iter()) {
            total = total.union(r);
            if draw(get, k, *r).await.is_err() {
                failed = true;
                break;
            }
        }
        if failed {
            break;
        }
        let shown = match get().host.list {
            Some(l) => l.present(k, total).await,
            None => win.present(k, total).await,
        };
        if shown.is_err() {
            // The window closed: `watch` opens it again.
            get().ui.invalidate();
            break;
        }
        let p = get();
        p.host.shown = k;
        p.host.last = dmg;
        p.host.nlast = n;
        if !p.host.announced {
            p.host.announced = true;
            p.app.opened(p.ui, &mut p.host.ctx, (win.x, win.y));
            if let Some(code) = p.host.ctx.exit {
                finish(get, code);
            }
        }
    }
    get().host.painting = false;
}

/// Draw `region` of the tree into frame (or layer) `k`. A list window's
/// commands go out every few nodes, so that its queue never overflows.
async fn draw<A: App>(get: Get<A>, k: u32, region: Rect) -> Result<(), Error> {
    let mut from = 0;
    loop {
        let p = get();
        let next = if let Some(s) = p.host.surface {
            p.ui.paint(&mut s.canvas(k), region, from, usize::MAX, &mut Areas(p.app))
        } else if let Some(l) = p.host.list {
            let next = p.ui.paint(&mut l.pen(k), region, from, 12, &mut Areas(p.app));
            if next.is_some() {
                l.flush().await?;
            }
            next
        } else {
            None
        };
        match next {
            Some(i) => from = i,
            None => return Ok(()),
        }
    }
}

/// Wait for the window to close; unless the app is ending, open it again
/// (the compositor restarted) and draw it all.
async fn watch<A: App>(get: Get<A>, mut asked: Asked) {
    loop {
        asked.await;
        let h = &mut *get().host;
        if h.closing {
            return;
        }
        if let Some(w) = h.window.take() {
            w.close();
        }
        let tb = h.ctx.timebase;
        let g = h.ctx.gui;
        let reopened = if let Some(mut s) = h.surface {
            let r = reopen(Display(g.display), &mut s, g.memory, g.me, EVENTS, g.timer, tb / 20, 100).await;
            get().host.surface = Some(s);
            r
        } else {
            let (w, hh) = get().ui.size();
            let mut last = Err(Error::Dead);
            for _ in 0..100 {
                let Ok(events) = events_cap(g.me, EVENTS) else { break };
                match Display(g.display).list_window(w as u32, hh as u32, 2, events, get().host.queue).await {
                    Ok(l) => {
                        get().host.list = Some(l);
                        last = Ok(l.window);
                        break;
                    }
                    Err(e) => last = Err(e),
                }
                sleep(g.timer, tb / 20).await;
            }
            last
        };
        match reopened {
            Ok(w) => {
                let p = get();
                p.host.window = Some(w);
                let (ww, wh) = p.ui.size();
                opened(get, ww, wh);
                rt::println!("{}: window reopened at {},{}", get().host.name, w.x, w.y);
                paint(get).await;
                match w.watch() {
                    Ok(next) => asked = next,
                    Err(_) => return,
                }
            }
            Err(e) => {
                rt::println!("{}: no window any more ({:?})", get().host.name, e);
                finish(get, 1);
            }
        }
    }
}

/// Call the app's `tick` every so often, and draw what it changed.
async fn ticker<A: App>(get: Get<A>) {
    loop {
        let h = &*get().host;
        let ms = h.ctx.every_ms;
        if ms == 0 || h.window.is_none() {
            get().host.ticking = false;
            return;
        }
        sleep(h.ctx.gui.timer, (ms * h.ctx.timebase / 1000).max(1)).await;
        let p = get();
        p.app.tick(p.ui, &mut p.host.ctx);
        if let Some(code) = p.host.ctx.exit {
            finish(get, code);
        }
        paint(get).await;
    }
}

/// Answer `#start` with `#exited(code)` and end. Capabilities belong to
/// the domain, not the actor, so drop them first: the window closes, and
/// nothing is left to keep the domain's memory.
pub fn finish<A: App>(get: Get<A>, code: u64) -> ! {
    let h = &mut *get().host;
    h.closing = true;
    if let Some(w) = h.window.take() {
        w.close();
    }
    if let Some(s) = h.surface.take() {
        let _ = rt::drop_cap(s.buf);
    }
    h.list = None;
    let g = h.ctx.gui;
    for c in [g.display, g.memory, g.timer, g.domain, g.shells, g.spawn_domain, g.tracer] {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
    if let Some(s) = h.start.take() {
        let _ = s.exit(code);
        let _ = rt::drop_cap(s.console.0);
    }
    if g.me != NO_CAP {
        let _ = rt::drop_cap(g.me);
    }
    rt::exit()
}
