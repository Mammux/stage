//! The compositor (GUI design, step 2): windows as capabilities.
//!
//! One domain, pinned to one hart, so its actors never run at the same
//! time and share the scene below without locks:
//!
//! * **The core** (this program's first actor) is also the display actor.
//!   Apps hold a SEND capability to it whose badge names a label the
//!   root actor registered (`#label(id)` with the name as payload, only
//!   through the root's unbadged capability). `#window` keeps the app's
//!   read-only surface buffer and its event capability, spawns a window
//!   actor, and answers with a badged SEND-only capability to it; the
//!   core drops its own, so the app's is the only one.
//! * **A window actor** per window takes `#present`, `#move`, `#raise`,
//!   `#title` and `#ack`. When the app drops its capability or dies, the
//!   kernel's `#unreferenced` closes the window.
//!
//! Composition: requests add screen rectangles to the damage and kick the
//! core (`#compose`). The core latches each presented frame, redraws the
//! damage back to front a band of rows per handler run (`#band` to
//! itself, so no run comes near the slice), asks the GPU driver to
//! `#flush` it, and then answers the presents it latched: the frame
//! callback. It never waits for an app; it draws each window's last
//! presented frame. Every window gets a border and a title bar with its
//! label, which the app cannot change, before its own title.
//!
//! Input (step 3): the input drivers send `#key` and `#pointer` with
//! credit, which the core returns 16 at a time. Keys go to the focused
//! window, with the shift, control and alt state. The pointer moves the
//! GPU's cursor plane (no composition). A left click raises and focuses
//! the window under it; on the close box it sends `#close`, on the title
//! bar it starts a drag that moves the window, in the surface it sends
//! the click and grabs the pointer until the buttons are released.
//! Clicking the desktop takes the focus away. An app may have 32 events
//! outstanding and returns credit with `#ack`; past that, its key events
//! are dropped and counted and its pointer motion is folded into one
//! event that goes out with the next credit.
//!
//! Set-up by the root actor: `#start` with caps [GPU driver, spawn
//! actor], `#grant` with caps [own domain (SPAWN, GRANT), own actor
//! (SEND)], then `#init` with a continuation; then `#input(k)` with caps
//! [input driver `k`] for each input driver, whose events come through a
//! capability badged `INPUT | k`.
#![no_std]
#![no_main]

use rt::abi::{rights, tag, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::display::theme::*;
use rt::display::{Event, Request, Response, ALT, BORDER, CTRL, EVENT_CREDIT, SHIFT, TITLE_H, TITLE_MAX};
use rt::protocols::input::{self, BUTTON_LEFT, POINTER_RANGE};
use rt::domain::Spawn;
use rt::exec::Executor;
use rt::gfx::{Canvas, Rect, CHAR_W};
use rt::gpu::Gpu;
use rt::protocols::Code;

const MAX_WINDOWS: usize = 16;
const MAX_LABELS: usize = 16;
const LABEL_MAX: usize = 24;
/// Rows redrawn per handler run.
const BAND: i32 = 96;
/// Badge bit 63 of everything minted here; window capabilities add
/// `WINDOW` and their number.
const WINDOW: u64 = 1 << 63 | 0x57_0000;
/// Badge bits of the input drivers' capabilities to the core (the root
/// actor mints them).
pub const INPUT: u64 = 1 << 63 | 0x100;
const INPUTS: usize = 2;
/// Events from a driver before the core returns credit.
const ACK_EVERY: u64 = 16;


#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Free,
    Opening,
    Live,
}

#[derive(Clone, Copy)]
struct Win {
    state: State,
    label: usize,
    surface: CapSlot,
    addr: u64,
    width: i32,
    height: i32,
    stride: u32,
    frames: u32,
    events: CapSlot,
    /// The surface's top left on screen.
    x: i32,
    y: i32,
    /// The frame on screen, and the one the last `#present` named.
    shown: u32,
    next: u32,
    /// The continuation of the `#present` not yet answered, and whether
    /// the composition under way will answer it.
    present: CapSlot,
    answering: bool,
    credit: u64,
    /// Pointer motion waiting for credit, and key events dropped for the
    /// lack of it.
    pointer: Option<(i32, i32, u64)>,
    dropped: u64,
    title: [u8; TITLE_MAX],
    title_len: usize,
    /// The continuation of the app's `#watch`, dropped when the window
    /// closes for any reason, so the app hears `#broken`.
    watch: CapSlot,
}

const NO_WIN: Win = Win {
    state: State::Free,
    label: 0,
    surface: NO_CAP,
    addr: 0,
    width: 0,
    height: 0,
    stride: 0,
    frames: 0,
    events: NO_CAP,
    x: 0,
    y: 0,
    shown: 0,
    next: 0,
    present: NO_CAP,
    answering: false,
    credit: 0,
    pointer: None,
    dropped: 0,
    title: [0; TITLE_MAX],
    title_len: 0,
    watch: NO_CAP,
};

struct Comp {
    gpu: Gpu,
    spawn: CapSlot,
    domain: CapSlot,
    /// A SEND capability to the core, for `#compose` and `#band`.
    core: CapSlot,
    fb: Option<Canvas>,
    wins: [Win; MAX_WINDOWS],
    /// Window numbers from the bottom of the stack to the top.
    z: [usize; MAX_WINDOWS],
    nz: usize,
    labels: [[u8; LABEL_MAX]; MAX_LABELS],
    label_len: [usize; MAX_LABELS],
    /// Labels the root actor revoked (step 5): their windows closed and
    /// they open no more.
    revoked: u32,
    /// Each window slot's generation, bumped when its window closes: a
    /// window actor's state carries the generation it was made for, so an
    /// actor whose window is gone cannot reach the slot's next window.
    gens: [u32; MAX_WINDOWS],
    /// Screen area to redraw, and the composition under way.
    damage: Rect,
    composing: bool,
    kicked: bool,
    region: Rect,
    band: i32,
    /// The window with the keyboard (the top one, until step 3).
    focus: Option<usize>,
    placed: i32,
    /// Compositions done, for the tests.
    frames: u64,
    /// The input drivers, and events taken from each since the last
    /// `#ack`.
    inputs: [CapSlot; INPUTS],
    consumed: [u64; INPUTS],
    /// The pointer on screen and its buttons; the modifier keys held.
    px: i32,
    py: i32,
    buttons: u64,
    modifiers: u64,
    /// A window being dragged by its title bar (and where in it the
    /// pointer took hold), or one that has the pointer while a button
    /// pressed in it is held.
    drag: Option<(usize, i32, i32)>,
    grab: Option<usize>,
}

static mut C: Comp = Comp {
    gpu: Gpu(NO_CAP),
    spawn: NO_CAP,
    domain: NO_CAP,
    core: NO_CAP,
    fb: None,
    wins: [NO_WIN; MAX_WINDOWS],
    z: [0; MAX_WINDOWS],
    nz: 0,
    labels: [[0; LABEL_MAX]; MAX_LABELS],
    label_len: [0; MAX_LABELS],
    revoked: 0,
    gens: [0; MAX_WINDOWS],
    damage: Rect::EMPTY,
    composing: false,
    kicked: false,
    region: Rect::EMPTY,
    band: 0,
    focus: None,
    placed: 0,
    frames: 0,
    inputs: [NO_CAP; INPUTS],
    consumed: [0; INPUTS],
    px: -1,
    py: -1,
    buttons: 0,
    modifiers: 0,
    drag: None,
    grab: None,
};

static mut EXEC: Executor<8, 48> = Executor::new();

fn c() -> &'static mut Comp {
    unsafe { &mut *core::ptr::addr_of_mut!(C) }
}

fn exec() -> &'static mut Executor<8, 48> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

fn error(reply: CapSlot, e: Error) {
    let _ = rt::respond(reply, Response::Error { code: Code::from_error(e) });
}

impl Win {
    /// The window with its border and title bar, on screen.
    fn outer(&self) -> Rect {
        Rect::new(self.x - BORDER, self.y - TITLE_H - BORDER, self.width + 2 * BORDER, self.height + TITLE_H + 2 * BORDER)
    }

    fn close_box(&self) -> Rect {
        let o = self.outer();
        Rect::new(o.right() - BORDER - 17, o.y + BORDER + 3, 14, 14)
    }

    fn canvas(&self, frame: u32) -> Canvas {
        let bytes = self.stride as u64 * self.height as u64;
        // SAFETY: the surface is mapped (read-only) while we hold it, and
        // `#window` checked that it holds `frames` frames.
        unsafe { Canvas::new(self.addr + frame as u64 * bytes, self.width as u32, self.height as u32, self.stride) }
    }
}

impl Comp {
    fn screen(&self) -> Rect {
        self.fb.map_or(Rect::EMPTY, |f| f.bounds())
    }

    fn damage(&mut self, r: Rect) {
        self.damage = self.damage.union(&r.intersect(&self.screen()));
        self.kick();
    }

    /// Ask the core to compose, once.
    fn kick(&mut self) {
        if !self.kicked && !self.composing {
            self.kicked = true;
            let _ = rt::send(self.core, NO_CAP, &Message::new(tag!("compose")));
        }
    }

    fn raise(&mut self, i: usize) {
        if let Some(k) = self.z[..self.nz].iter().position(|&w| w == i) {
            self.z.copy_within(k + 1..self.nz, k);
            self.z[self.nz - 1] = i;
        }
        self.set_focus(Some(i));
        self.damage(self.wins[i].outer());
    }

    fn set_focus(&mut self, f: Option<usize>) {
        if self.focus != f {
            for w in [self.focus, f].into_iter().flatten() {
                let o = self.wins[w].outer();
                self.damage(Rect::new(o.x, o.y, o.w, TITLE_H + BORDER));
            }
            if let Some(old) = self.focus {
                self.event(old, Event::Focus { on: 0 });
            }
            self.focus = f;
            if let Some(new) = f {
                self.event(new, Event::Focus { on: 1 });
            }
        }
    }

    /// Latch the presented frames and start redrawing the damage.
    fn start(&mut self) {
        self.kicked = false;
        if self.composing || self.fb.is_none() {
            return;
        }
        let mut answers = false;
        for w in self.wins.iter_mut().filter(|w| w.state == State::Live && w.present != NO_CAP && !w.answering) {
            w.answering = true;
            w.shown = w.next;
            answers = true;
        }
        self.region = self.damage;
        self.damage = Rect::EMPTY;
        if self.region.is_empty() {
            if answers {
                self.answer();
            }
            return;
        }
        self.composing = true;
        self.band = self.region.y;
        self.next_band();
    }

    /// Redraw one band of the region; then the next, or the flush.
    fn next_band(&mut self) {
        let r = self.region;
        let rows = BAND.min(r.bottom() - self.band);
        self.draw(Rect::new(r.x, self.band, r.w, rows));
        self.band += rows;
        if self.band < r.bottom() {
            let _ = rt::send(self.core, NO_CAP, &Message::new(tag!("band")));
            return;
        }
        let gpu = self.gpu;
        let flushed = async move {
            let _ = gpu.flush(r).await;
            let c = c();
            c.frames += 1;
            c.composing = false;
            c.answer();
            if !c.damage.is_empty() || c.wins.iter().any(|w| w.state == State::Live && w.present != NO_CAP) {
                c.start();
            }
        };
        if exec().spawn(flushed).is_err() {
            // No room for the task: drop this frame's flush and try again.
            self.composing = false;
            self.damage(r);
        }
    }

    /// Answer the presents the last composition latched.
    fn answer(&mut self) {
        for w in self.wins.iter_mut().filter(|w| w.answering) {
            w.answering = false;
            let k = core::mem::replace(&mut w.present, NO_CAP);
            let _ = rt::respond(k, Response::Ok);
        }
    }

    /// Draw everything inside `clip` (screen coordinates).
    fn draw(&mut self, clip: Rect) {
        let Some(fb) = self.fb else { return };
        let mut v = fb.view(clip);
        let (ox, oy) = (clip.x, clip.y);
        v.fill(v.bounds(), DESKTOP);
        for k in 0..self.nz {
            let i = self.z[k];
            let w = self.wins[i];
            if w.state != State::Live || w.outer().intersect(&clip).is_empty() {
                continue;
            }
            let o = w.outer().offset(-ox, -oy);
            let frame = if self.focus == Some(i) { FRAME_FOCUSED } else { FRAME };
            // Border and title bar, then the title: the label, which only
            // the starter chose, then the app's own title.
            v.fill(Rect::new(o.x, o.y, o.w, TITLE_H + BORDER), frame);
            v.fill(Rect::new(o.x, o.y + TITLE_H + BORDER, BORDER, w.height), frame);
            v.fill(Rect::new(o.right() - BORDER, o.y + TITLE_H + BORDER, BORDER, w.height), frame);
            v.fill(Rect::new(o.x, o.bottom() - BORDER, o.w, BORDER), frame);
            let (tx, ty) = (o.x + BORDER + 4, o.y + BORDER + 2);
            let label = &self.labels[w.label][..self.label_len[w.label]];
            let room = ((o.w - 2 * BORDER - 28) / CHAR_W).max(0) as usize;
            let label = &label[..label.len().min(room)];
            v.text(tx, ty, label, LABEL_TEXT, None);
            let left = room.saturating_sub(label.len() + 1);
            if w.title_len > 0 && left > 0 {
                let t = &w.title[..w.title_len.min(left)];
                v.text(tx + (label.len() as i32 + 1) * CHAR_W, ty, t, TITLE_TEXT, None);
            }
            let cb = w.close_box().offset(-ox, -oy);
            v.fill(cb, CLOSE_BOX);
            v.line(cb.x + 3, cb.y + 3, cb.right() - 4, cb.bottom() - 4, TITLE_TEXT);
            v.line(cb.x + 3, cb.bottom() - 4, cb.right() - 4, cb.y + 3, TITLE_TEXT);
            let src = w.canvas(w.shown);
            v.blit(&src, src.bounds(), w.x - ox, w.y - oy);
        }
    }

    /// Where the next window opens: down and to the right of the last.
    fn place(&mut self, w: i32, h: i32) -> (i32, i32) {
        let s = self.screen();
        let k = self.placed % 8;
        self.placed += 1;
        let x = (64 + 48 * k).min((s.w - w - BORDER).max(BORDER));
        let y = (64 + 40 * k).min((s.h - h - BORDER).max(TITLE_H + BORDER));
        (x, y)
    }

    /// Close window `i`: its capabilities go, its continuation breaks.
    fn close(&mut self, i: usize) {
        let w = self.wins[i];
        if w.state != State::Live {
            return;
        }
        for k in [w.surface, w.events, w.present, w.watch] {
            if k != NO_CAP {
                let _ = rt::drop_cap(k);
            }
        }
        self.wins[i] = NO_WIN;
        self.gens[i] = self.gens[i].wrapping_add(1);
        if self.drag.is_some_and(|d| d.0 == i) {
            self.drag = None;
        }
        if self.grab == Some(i) {
            self.grab = None;
        }
        if let Some(k) = self.z[..self.nz].iter().position(|&x| x == i) {
            self.z.copy_within(k + 1..self.nz, k);
            self.nz -= 1;
        }
        if self.focus == Some(i) {
            self.focus = None;
            let top = self.nz.checked_sub(1).map(|k| self.z[k]);
            self.set_focus(top);
        }
        self.damage(w.outer());
    }
}

impl Comp {
    /// Send an event to window `i`'s app, if it has credit.
    fn event(&mut self, i: usize, e: Event) -> bool {
        let w = &mut self.wins[i];
        if w.state != State::Live || w.events == NO_CAP {
            return false;
        }
        if w.credit == 0 {
            w.dropped += 1;
            return false;
        }
        if rt::send(w.events, NO_CAP, &e.encode().message).is_ok() {
            w.credit -= 1;
            return true;
        }
        false
    }

    /// Pointer motion for window `i` at `x, y` in its surface: now, or
    /// with the next credit.
    fn pointer_event(&mut self, i: usize, x: i32, y: i32, buttons: u64) {
        if self.wins[i].credit == 0 {
            self.wins[i].pointer = Some((x, y, buttons));
        } else {
            self.event(i, Event::Pointer { x: x as i64 as u64, y: y as i64 as u64, buttons });
        }
    }

    /// One event taken from driver `k`: return credit every so often.
    fn consumed(&mut self, k: usize) {
        self.consumed[k] += 1;
        if self.consumed[k] >= ACK_EVERY {
            let n = core::mem::take(&mut self.consumed[k]);
            let _ = rt::send(self.inputs[k], NO_CAP, &input::Request::Ack { n }.encode().message);
        }
    }

    fn key(&mut self, code: u64, down: u64) {
        let bit = match code {
            42 | 54 => SHIFT,
            29 | 97 => CTRL,
            56 | 100 => ALT,
            _ => 0,
        };
        if down != 0 {
            self.modifiers |= bit;
        } else {
            self.modifiers &= !bit;
        }
        if let Some(f) = self.focus {
            let modifiers = self.modifiers;
            self.event(f, Event::Key { code, down, modifiers });
        }
    }

    /// The topmost window whose frame holds `x, y`.
    fn under(&self, x: i32, y: i32) -> Option<usize> {
        self.z[..self.nz].iter().rev().copied().find(|&i| self.wins[i].state == State::Live && self.wins[i].outer().contains(x, y))
    }

    fn pointer(&mut self, x16: u64, y16: u64, buttons: u64) {
        let s = self.screen();
        let x = ((x16.min(POINTER_RANGE - 1) * s.w as u64) / POINTER_RANGE) as i32;
        let y = ((y16.min(POINTER_RANGE - 1) * s.h as u64) / POINTER_RANGE) as i32;
        if (x, y) != (self.px, self.py) {
            let _ = self.gpu.cursor(x, y, true);
        }
        let (old, pressed, released) = (self.buttons, buttons & !self.buttons, self.buttons & !buttons);
        (self.px, self.py, self.buttons) = (x, y, buttons);
        if let Some((i, dx, dy)) = self.drag {
            if buttons & BUTTON_LEFT != 0 && (x - dx, y - dy) != (self.wins[i].x, self.wins[i].y) {
                let before = self.wins[i].outer();
                (self.wins[i].x, self.wins[i].y) = (x - dx, y - dy);
                self.damage(before);
                self.damage(self.wins[i].outer());
            }
            if released & BUTTON_LEFT != 0 {
                self.drag = None;
            }
            return;
        }
        if pressed & BUTTON_LEFT != 0 && self.grab.is_none() {
            let Some(i) = self.under(x, y) else {
                self.set_focus(None);
                return;
            };
            if self.focus != Some(i) || self.z[self.nz - 1] != i {
                self.raise(i);
            }
            let w = self.wins[i];
            if w.close_box().contains(x, y) {
                self.event(i, Event::Close);
                return;
            }
            if y < w.y {
                self.drag = Some((i, x - w.x, y - w.y));
                return;
            }
            if x >= w.x && y < w.y + w.height && x < w.x + w.width {
                self.grab = Some(i);
            }
        }
        // The window holding the pointer, else the focused one under it.
        let target = self.grab.or(self.focus.filter(|&f| self.under(x, y) == Some(f)));
        if let Some(i) = target {
            let w = self.wins[i];
            let inside = x >= w.x && y >= w.y && x < w.x + w.width && y < w.y + w.height;
            if inside || self.grab == Some(i) || old != buttons {
                self.pointer_event(i, x - w.x, y - w.y, buttons);
            }
        }
        if buttons == 0 {
            self.grab = None;
        }
    }
}

/// `#window` to the display actor.
fn open(d: &Delivery, width: u64, height: u64, stride: u64, frames: u64) {
    let c = c();
    let reply = d.reply;
    if c.revoked & 1 << (d.badge & 0x1f) != 0 {
        return error(reply, Error::Dead);
    }
    let s = c.screen();
    let bytes = stride.saturating_mul(height).saturating_mul(frames);
    let fits = (1..=s.w as u64).contains(&width) && (1..=s.h as u64).contains(&height) && (1..=4).contains(&frames) && stride >= width * 4 && stride % 4 == 0;
    if d.caps[0] == NO_CAP || d.cap_addr[0] == 0 || !fits || bytes > d.cap_pages[0] as u64 * 4096 {
        return error(reply, Error::BadAddr);
    }
    let Some(i) = c.wins.iter().position(|w| w.state == State::Free) else { return error(reply, Error::Full) };
    let (Ok(surface), Ok(k)) = (rt::keep(d.caps[0]), rt::keep(reply)) else { return };
    let events = if d.caps[1] == NO_CAP { NO_CAP } else { rt::keep(d.caps[1]).unwrap_or(NO_CAP) };
    let label = (d.badge & 0xff) as usize;
    let (x, y) = c.place(width as i32, height as i32);
    c.wins[i] = Win {
        state: State::Opening,
        label: if label < MAX_LABELS { label } else { 0 },
        surface,
        addr: d.cap_addr[0],
        width: width as i32,
        height: height as i32,
        stride: stride as u32,
        frames: frames as u32,
        events,
        x,
        y,
        credit: EVENT_CREDIT,
        ..NO_WIN
    };
    let task = async move {
        let c = crate::c();
        let opened = async {
            let state = i as u64 | (c.gens[i] as u64) << 8;
            let actor = Spawn(c.spawn).actor(c.domain, window_main as *const () as u64, state).await?;
            let cap = rt::mint(actor, WINDOW | i as u64, rights::SEND);
            let _ = rt::drop_cap(actor);
            cap
        };
        match opened.await {
            Ok(cap) => {
                let c = crate::c();
                c.wins[i].state = State::Live;
                c.z[c.nz] = i;
                c.nz += 1;
                let _ = rt::respond(k, Response::Window { id: i as u64, x: x as u64, y: y as u64, window: cap });
                c.raise(i);
            }
            Err(e) => {
                let c = crate::c();
                for s in [c.wins[i].surface, c.wins[i].events] {
                    let _ = rt::drop_cap(s);
                }
                c.wins[i] = NO_WIN;
                error(k, e);
            }
        }
    };
    if exec().spawn(task).is_err() {
        error(k, Error::Full);
        for s in [surface, events] {
            let _ = rt::drop_cap(s);
        }
        c.wins[i] = NO_WIN;
    }
}

fn core(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    let c = c();
    match d.tag {
        t if t == tag!("start") && d.badge == 0 => {
            c.gpu = Gpu(rt::keep(d.caps[0]).expect("gpu cap"));
            c.spawn = rt::keep(d.caps[1]).expect("spawn cap");
            return;
        }
        t if t == tag!("grant") && d.badge == 0 => {
            c.domain = rt::keep(d.caps[0]).expect("domain cap");
            c.core = rt::keep(d.caps[1]).expect("own cap");
            return;
        }
        t if t == tag!("init") && d.badge == 0 && d.is_request() => {
            let Ok(k) = rt::keep(d.reply) else { return };
            let task = async move {
                let c = crate::c();
                match c.gpu.mode().await {
                    Ok(m) => {
                        // SAFETY: the driver's capability keeps it mapped.
                        c.fb = Some(unsafe { Canvas::new(m.addr, m.width, m.height, m.stride) });
                        rt::println!("compositor: {}x{} screen", m.width, m.height);
                        c.damage(Rect::new(0, 0, m.width as i32, m.height as i32));
                        let _ = rt::respond(k, Response::Ok);
                    }
                    Err(e) => error(k, e),
                }
            };
            if exec().spawn(task).is_err() {
                error(k, Error::Full);
            }
            return;
        }
        t if t == tag!("label") && d.badge == 0 => {
            let i = d.data[0] as usize;
            if i < MAX_LABELS {
                let p = unsafe { d.payload() };
                let n = p.len().min(LABEL_MAX);
                c.labels[i][..n].copy_from_slice(&p[..n]);
                c.label_len[i] = n;
            }
            return;
        }
        // Step 5: take every window of a label away, and refuse it new
        // ones. Only through the root actor's unbadged capability.
        t if t == tag!("revoke") && d.badge == 0 => {
            let label = d.data[0] as usize;
            if label < MAX_LABELS {
                c.revoked |= 1 << label;
                for i in 0..MAX_WINDOWS {
                    if c.wins[i].state != State::Free && c.wins[i].label == label {
                        c.close(i);
                    }
                }
            }
            if d.is_request() {
                let _ = rt::respond(d.reply, Response::Ok);
            }
            return;
        }
        // Step 5's restart test: fault as a bug would.
        t if t == tag!("crash") && d.badge == 0 => rt::crash(),
        t if t == tag!("stats") && d.badge == 0 => {
            let open = c.wins.iter().filter(|w| w.state == State::Live).count() as u64;
            let dropped = c.wins.iter().map(|w| w.dropped).sum();
            let inputs = c.inputs.iter().filter(|&&k| k != NO_CAP).count() as u64;
            let _ = rt::send(d.reply, NO_CAP, &Message::with(tag!("stats"), [c.frames, open, c.focus.map_or(u64::MAX, |f| f as u64), dropped, inputs]));
            return;
        }
        t if t == tag!("input") && d.badge == 0 => {
            let k = d.data[0] as usize;
            if k < INPUTS {
                c.inputs[k] = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
            }
            return;
        }
        t if t == tag!("compose") => return c.start(),
        t if t == tag!("band") && c.composing => return c.next_band(),
        _ => {}
    }
    if d.badge & !0xff == INPUT && ((d.badge & 0xff) as usize) < INPUTS {
        let k = (d.badge & 0xff) as usize;
        match input::decode(d) {
            Ok(Some(input::Request::Key { code, down })) => c.key(code, down),
            Ok(Some(input::Request::Pointer { x, y, buttons })) => c.pointer(x, y, buttons),
            _ => return,
        }
        return c.consumed(k);
    }
    let payload = unsafe { d.payload() };
    match rt::display::decode_request(d, payload) {
        Ok(Some(r)) => match r.request {
            Request::Window { width, height, stride, frames, .. } if d.badge & 1 << 63 != 0 => open(d, width, height, stride, frames),
            _ => error(r.reply, Error::BadCap),
        },
        Ok(None) => {}
        Err(_) => {}
    }
}

/// A window actor's entry: the state is the window's number and the
/// slot's generation when it was made.
#[no_mangle]
pub extern "C" fn window_main(state: usize, d: &'static Delivery) -> ! {
    let c = c();
    let (i, gen) = (state & 0xff, (state >> 8) as u32);
    let mine = c.gens[i] == gen;
    if rt::unreferenced(d) {
        if mine {
            c.close(i);
        }
        rt::exit()
    }
    window(i, mine, d);
    rt::done()
}

fn window(i: usize, mine: bool, d: &'static Delivery) {
    let c = c();
    let payload = unsafe { d.payload() };
    let Ok(Some(r)) = rt::display::decode_request(d, payload) else { return };
    if !mine || c.wins[i].state != State::Live {
        return error(r.reply, Error::Dead);
    }
    let w = c.wins[i];
    match r.request {
        Request::Present { frame, x, y, w: dw, h } => {
            if w.present != NO_CAP || frame >= w.frames as u64 {
                return error(r.reply, if frame >= w.frames as u64 { Error::BadAddr } else { Error::Full });
            }
            let Ok(k) = rt::keep(r.reply) else { return };
            c.wins[i].present = k;
            c.wins[i].next = frame as u32;
            // The damage, clipped to the surface; a changed frame shows
            // all of it, since the other frame may differ anywhere.
            let all = Rect::new(0, 0, w.width, w.height);
            let damage = if frame as u32 != w.shown { all } else { Rect::new(x as i32, y as i32, dw as i32, h as i32) };
            c.damage(damage.intersect(&all).offset(w.x, w.y));
            c.kick();
        }
        Request::Move { x, y } => {
            c.wins[i].x = x as i64 as i32;
            c.wins[i].y = y as i64 as i32;
            c.damage(w.outer());
            c.damage(c.wins[i].outer());
            let _ = rt::respond(r.reply, Response::Ok);
        }
        Request::Raise => {
            c.raise(i);
            let _ = rt::respond(r.reply, Response::Ok);
        }
        Request::Title { text } => {
            let n = text.len().min(TITLE_MAX);
            c.wins[i].title[..n].copy_from_slice(&text[..n]);
            c.wins[i].title_len = n;
            let o = w.outer();
            c.damage(Rect::new(o.x, o.y, o.w, TITLE_H + BORDER));
            let _ = rt::respond(r.reply, Response::Ok);
        }
        Request::Ack { n } => {
            c.wins[i].credit = (w.credit + n).min(EVENT_CREDIT);
            if let Some((x, y, b)) = c.wins[i].pointer.take() {
                c.pointer_event(i, x, y, b);
            }
        }
        Request::Watch => {
            // Kept until the window closes: then dropped, and the app
            // hears `#broken`.
            if w.watch != NO_CAP {
                return error(r.reply, Error::Full);
            }
            if let Ok(k) = rt::keep(r.reply) {
                c.wins[i].watch = k;
            }
        }
        Request::Window { .. } => error(r.reply, Error::BadCap),
    }
}

rt::entry!(_start, core);
