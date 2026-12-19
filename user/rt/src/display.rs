//! The display client (GUI design, step 2): surfaces and windows.
//!
//! ```ignore
//! let (s, shared) = Surface::new(MEMORY, MY_DOMAIN, 320, 200, 2).await?;
//! let w = Display(display).window(&s, shared, my_events).await?;
//! let mut c = s.canvas(0);
//! let damage = c.fill(c.bounds(), gfx::rgb(0, 0, 255));
//! w.present(0, damage).await?;   // on screen; draw into frame 1 next
//! ```

pub use protocols::display::*;

use abi::{rights, CapSlot, Error, NO_CAP};

use crate::domain::Memory;
use crate::exec::{ask, ask_buf, Asked, Reply};
use crate::gfx::{Canvas, Rect};

fn answer(r: &Reply) -> Result<Response, Error> {
    match Response::decode(r, &[]) {
        Ok(Response::Error { code }) => Err(Error::from_code(code.code() as i64).unwrap_or(Error::BadCap)),
        Ok(r) => Ok(r),
        Err(protocols::DecodeError::Broken(_)) => Err(Error::Dead),
        Err(_) => Err(Error::BadCap),
    }
}

/// A surface: a buffer of `frames` frames to draw windows into.
#[derive(Clone, Copy, Debug)]
pub struct Surface {
    /// The writable buffer capability.
    pub buf: CapSlot,
    pub addr: u64,
    pub width: u32,
    pub height: u32,
    /// Bytes per row.
    pub stride: u32,
    pub frames: u32,
}

impl Surface {
    /// Allocate a surface in `domain` (a capability with MAP) through the
    /// memory actor; also returns the read-only capability for the
    /// compositor. At most 1,024 pages in all.
    pub async fn new(memory: CapSlot, domain: CapSlot, width: u32, height: u32, frames: u32) -> Result<(Surface, CapSlot), Error> {
        let stride = width * 4;
        let pages = (stride as u64 * height as u64 * frames as u64).div_ceil(4096);
        if width == 0 || height == 0 || frames == 0 || pages > abi::layout::BUF_MAX_PAGES as u64 {
            return Err(Error::BadAddr);
        }
        let m = Memory(memory);
        let (buf, addr) = m.alloc_buf(domain, pages).await?;
        let (buf, shared) = m.share(buf, 0).await?;
        Ok((Surface { buf, addr, width, height, stride, frames }, shared))
    }

    /// A new read-only capability to the surface, for a window opened
    /// after the last one closed (the old one went to the compositor).
    pub async fn share(&mut self, memory: CapSlot) -> Result<CapSlot, Error> {
        let (buf, shared) = Memory(memory).share(self.buf, 0).await?;
        self.buf = buf;
        Ok(shared)
    }

    /// The canvas of frame `k`.
    pub fn canvas(&self, k: u32) -> Canvas {
        let k = k.min(self.frames - 1) as u64;
        // SAFETY: the buffer stays mapped while `buf` is held, and holds
        // `frames` frames of `height` rows.
        unsafe { Canvas::new(self.addr + k * self.stride as u64 * self.height as u64, self.width, self.height, self.stride) }
    }
}

/// A capability to the compositor's display actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Display(pub CapSlot);

/// A window: the capability, its number and where it opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub cap: CapSlot,
    pub id: u64,
    pub x: i32,
    pub y: i32,
}

impl Display {
    /// The screen's size in pixels: a window must fit it.
    pub async fn size(self) -> Result<(u32, u32), Error> {
        match answer(&ask(self.0, &Request::Size.encode().message)?.await)? {
            Response::Size { width, height } => Ok((width as u32, height as u32)),
            _ => Err(Error::BadCap),
        }
    }

    /// Open a window for `s`, given the surface's read-only capability
    /// (`shared`, which moves to the compositor) and the capability events
    /// go to (SEND; copied if it has GRANT, else moved).
    pub async fn window(self, s: &Surface, shared: CapSlot, events: CapSlot) -> Result<Window, Error> {
        let m = Request::Window { width: s.width as u64, height: s.height as u64, stride: s.stride as u64, frames: s.frames as u64, surface: shared, events }.encode().message;
        let r = ask(self.0, &m)?.await;
        match answer(&r)? {
            Response::Window { id, x, y, window } => Ok(Window { cap: crate::keep(window)?, id, x: x as i32, y: y as i32 }),
            _ => Err(Error::BadCap),
        }
    }
}

impl Window {
    async fn call(&self, r: Request<'_>) -> Result<(), Error> {
        let w = r.encode();
        answer(&ask_buf(self.cap, &w.message, w.payload)?.await).map(drop)
    }

    /// Show frame `frame`, of which `damage` changed; returns once it is
    /// on screen, when the other frame may be drawn.
    pub async fn present(&self, frame: u32, damage: Rect) -> Result<(), Error> {
        let d = damage;
        self.call(Request::Present { frame: frame as u64, x: d.x.max(0) as u64, y: d.y.max(0) as u64, w: d.w.max(0) as u64, h: d.h.max(0) as u64 }).await
    }

    pub async fn move_to(&self, x: i32, y: i32) -> Result<(), Error> {
        self.call(Request::Move { x: x as i64 as u64, y: y as i64 as u64 }).await
    }

    pub async fn raise(&self) -> Result<(), Error> {
        self.call(Request::Raise).await
    }

    pub async fn title(&self, text: &str) -> Result<(), Error> {
        let b = text.as_bytes();
        self.call(Request::Title { text: crate::utf8::floor(b, TITLE_MAX) }).await
    }

    /// Return credit for `n` events (one-way).
    pub fn ack(&self, n: u64) -> Result<(), Error> {
        crate::send(self.cap, NO_CAP, &Request::Ack { n }.encode().message).map(drop)
    }

    /// An ask that is never answered while the window is open: it
    /// completes (with `#broken`) once the window has closed for any
    /// reason, such as its label being revoked or the compositor dying.
    pub fn watch(&self) -> Result<Asked, Error> {
        ask(self.cap, &Request::Watch.encode().message)
    }

    /// Close the window: drop the capability.
    pub fn close(self) {
        let _ = crate::drop_cap(self.cap);
    }
}

/// The compositor's colours, which tests compare pixels with.
pub mod theme {
    use crate::gfx::rgb;
    pub const DESKTOP: u32 = rgb(36, 40, 48);
    /// Border and title bar of the window with the keyboard, and of the
    /// others.
    pub const FRAME_FOCUSED: u32 = rgb(64, 110, 170);
    pub const FRAME: u32 = rgb(88, 92, 104);
    pub const TITLE_TEXT: u32 = rgb(255, 255, 255);
    /// The label, which only the app's starter chose.
    pub const LABEL_TEXT: u32 = rgb(255, 220, 120);
    pub const CLOSE_BOX: u32 = rgb(200, 70, 60);
}

/// A SEND-only, GRANT-less copy of `actor` badged `badge`, for
/// [`Display::window`]'s `events`.
pub fn events_cap(actor: CapSlot, badge: u64) -> Result<CapSlot, Error> {
    crate::mint(actor, badge, rights::SEND)
}

/// Bits of `Event::Key`'s `modifiers`, and the layout in bits 8 to 15
/// (`rt::keymap`).
pub use crate::keymap::{ALT, ALTGR, CTRL, LAYOUT_SHIFT, SHIFT};

/// The character a key (Linux evdev code) types on a US keyboard, with
/// or without shift; `\r` for Enter, 8 for Backspace, `\t` for Tab.
/// [`crate::keymap::Keys`] follows the layout the compositor was given.
pub fn ascii(code: u64, shift: bool) -> Option<u8> {
    const PLAIN: &[u8; 58] = b"\0\x1b1234567890-=\x08\tqwertyuiop[]\r\0asdfghjkl;'`\0\\zxcvbnm,./\0*\0 ";
    const SHIFTED: &[u8; 58] = b"\0\x1b!@#$%^&*()_+\x08\tQWERTYUIOP{}\r\0ASDFGHJKL:\"~\0|ZXCVBNM<>?\0*\0 ";
    let t = if shift { SHIFTED } else { PLAIN };
    match t.get(code as usize) {
        Some(&0) | None => None,
        Some(&c) => Some(c),
    }
}

/// Open a window for `s` again after its last one closed (step 5): share
/// the surface anew and ask `display`. While the display answers
/// `#error(Dead)` (a compositor restarting behind the app's caretaker),
/// wait `pause` ticks of `timer` and try again, at most `tries` times. A
/// display capability that is dead itself (its caretaker revoked) fails
/// with `Dead` at once. `me` and `badge` make the event capability.
pub async fn reopen(display: Display, s: &mut Surface, memory: CapSlot, me: CapSlot, badge: u64, timer: CapSlot, pause: u64, tries: u32) -> Result<Window, Error> {
    let mut last = Error::Dead;
    for _ in 0..tries {
        let shared = s.share(memory).await?;
        let events = events_cap(me, badge)?;
        let m = Request::Window { width: s.width as u64, height: s.height as u64, stride: s.stride as u64, frames: s.frames as u64, surface: shared, events }.encode().message;
        let asked = match ask(display.0, &m) {
            Ok(a) => a,
            Err(e) => {
                // Not sent: the capabilities are still ours.
                let _ = (crate::drop_cap(shared), crate::drop_cap(events));
                return Err(e);
            }
        };
        match answer(&asked.await) {
            Ok(Response::Window { id, x, y, window }) => return Ok(Window { cap: crate::keep(window)?, id, x: x as i32, y: y as i32 }),
            Ok(_) => return Err(Error::BadCap),
            Err(e) => last = e,
        }
        if timer == NO_CAP {
            break;
        }
        crate::exec::sleep(timer, pause).await;
    }
    Err(last)
}

// ---- List windows (remote windows design) ----

use core::cell::{Cell, UnsafeCell};

use crate::gfx::{blit_rects, cmd_damage, Cmd, Draw};
pub use protocols::drawlist::{LAYERS_MAX, TEXT_MAX};

/// Bytes a [`Queue`] holds: four `#draw` messages.
pub const QUEUE: usize = 8192;
const CHUNKS: usize = QUEUE / abi::PAYLOAD_MAX;

/// Draw-list commands recorded and not yet sent, in `#draw`-sized
/// chunks. An app keeps one in a static per list window (it is too big
/// for an executor slot) and hands [`Display::list_window`] a reference.
pub struct Queue {
    buf: UnsafeCell<[u8; QUEUE]>,
    len: Cell<usize>,
    /// Where each closed chunk ends.
    ends: [Cell<u16>; CHUNKS],
    chunks: Cell<usize>,
    /// The target the open chunk draws on (layer, view), once it set one.
    target: Cell<Option<(u8, Rect)>>,
    overflow: Cell<bool>,
    /// Bytes sent in `#draw`s so far.
    sent: Cell<u64>,
}

// SAFETY: an actor's handlers run one at a time.
unsafe impl Sync for Queue {}

impl Queue {
    pub const fn new() -> Queue {
        Queue {
            buf: UnsafeCell::new([0; QUEUE]),
            len: Cell::new(0),
            ends: [const { Cell::new(0) }; CHUNKS],
            chunks: Cell::new(0),
            target: Cell::new(None),
            overflow: Cell::new(false),
            sent: Cell::new(0),
        }
    }

    /// Bytes of commands sent so far.
    pub fn sent(&self) -> u64 {
        self.sent.get()
    }

    /// Bytes waiting to be sent.
    pub fn pending(&self) -> usize {
        self.len.get()
    }

    fn start(&self) -> usize {
        match self.chunks.get() {
            0 => 0,
            n => self.ends[n - 1].get() as usize,
        }
    }

    fn put(&self, cmd: &Cmd) -> bool {
        let n = cmd.len();
        let len = self.len.get();
        // SAFETY: no other reference to the buffer is live.
        let buf = unsafe { &mut *self.buf.get() };
        if len + n > QUEUE || cmd.encode(&mut buf[len..]).is_none() {
            return false;
        }
        self.len.set(len + n);
        true
    }

    /// Append `cmd`, drawn on `layer` through `view`: a `Target` first if
    /// the open chunk draws elsewhere, and a new chunk if it is full.
    fn record(&self, layer: u8, view: Rect, cmd: &Cmd) {
        if self.overflow.get() {
            return;
        }
        let target = Cmd::Target { layer, x: view.x, y: view.y, w: view.w, h: view.h };
        let need = |t: Option<(u8, Rect)>| cmd.len() + if t == Some((layer, view)) { 0 } else { target.len() };
        if self.len.get() - self.start() + need(self.target.get()) > abi::PAYLOAD_MAX {
            let k = self.chunks.get();
            if k + 1 >= CHUNKS {
                self.overflow.set(true);
                return;
            }
            self.ends[k].set(self.len.get() as u16);
            self.chunks.set(k + 1);
            self.target.set(None);
        }
        if self.target.get() != Some((layer, view)) {
            if !self.put(&target) {
                self.overflow.set(true);
                return;
            }
            self.target.set(Some((layer, view)));
        }
        if !self.put(cmd) {
            self.overflow.set(true);
        }
    }

    fn clear(&self) {
        self.len.set(0);
        self.chunks.set(0);
        self.target.set(None);
        self.overflow.set(false);
    }

    /// Send what is recorded to `window` as `#draw` asks, one after the
    /// other; each is answered once the compositor has drawn it. `Full` if
    /// more was drawn than the queue holds since the last flush (what did
    /// not fit is lost: flush more often).
    pub async fn flush(&self, window: CapSlot) -> Result<(), Error> {
        let overflow = self.overflow.get();
        let (len, chunks) = (self.len.get(), self.chunks.get());
        let mut from = 0;
        for k in 0..=chunks {
            let to = if k < chunks { self.ends[k].get() as usize } else { len };
            if to > from {
                // SAFETY: the bytes stay put until `clear` below; the
                // kernel copies them at the send.
                let cmds = unsafe { &(&*self.buf.get())[from..to] };
                let w = Request::Draw { cmds }.encode();
                let r = ask_buf(window, &w.message, w.payload);
                match r {
                    Ok(a) => {
                        if let Err(e) = answer(&a.await) {
                            self.clear();
                            return Err(e);
                        }
                    }
                    Err(e) => {
                        self.clear();
                        return Err(e);
                    }
                }
                self.sent.set(self.sent.get() + (to - from) as u64);
            }
            from = to;
        }
        self.clear();
        if overflow {
            Err(Error::Full)
        } else {
            Ok(())
        }
    }
}

impl Default for Queue {
    fn default() -> Queue {
        Queue::new()
    }
}

/// A list window: a window whose pixels the compositor draws from the
/// commands its [`Pen`]s record.
#[derive(Clone, Copy)]
pub struct ListWindow {
    pub window: Window,
    pub width: u32,
    pub height: u32,
    pub layers: u32,
    pub queue: &'static Queue,
}

impl Display {
    /// Open a list window of `layers` layers (at most [`LAYERS_MAX`]) of
    /// `width` × `height` pixels, recording into `queue` (which starts
    /// empty), with events going to `events` (as for [`Display::window`]).
    pub async fn list_window(self, width: u32, height: u32, layers: u32, events: CapSlot, queue: &'static Queue) -> Result<ListWindow, Error> {
        queue.clear();
        let m = Request::ListWindow { width: width as u64, height: height as u64, layers: layers as u64, events }.encode().message;
        let r = ask(self.0, &m)?.await;
        match answer(&r)? {
            Response::Window { id, x, y, window } => {
                let window = Window { cap: crate::keep(window)?, id, x: x as i32, y: y as i32 };
                Ok(ListWindow { window, width, height, layers, queue })
            }
            _ => Err(Error::BadCap),
        }
    }
}

impl ListWindow {
    /// The pen of layer `k`.
    pub fn pen(&self, k: u32) -> Pen {
        Pen { queue: self.queue, layer: k.min(self.layers - 1) as u8, view: Rect::new(0, 0, self.width as i32, self.height as i32), layer_size: Rect::new(0, 0, self.width as i32, self.height as i32) }
    }

    /// Send what the pens recorded; see [`Queue::flush`].
    pub async fn flush(&self) -> Result<(), Error> {
        self.queue.flush(self.window.cap).await
    }

    /// Send what the pens recorded, then show layer `layer`, of which
    /// `damage` changed; returns once it is on screen.
    pub async fn present(&self, layer: u32, damage: Rect) -> Result<(), Error> {
        self.flush().await?;
        self.window.present(layer, damage).await
    }
}

/// Draws on one layer of a [`ListWindow`] by recording commands
/// (implements [`Draw`]); [`Draw::view`] gives a pen for part of it.
#[derive(Clone, Copy)]
pub struct Pen {
    queue: &'static Queue,
    layer: u8,
    /// The view, in layer coordinates.
    view: Rect,
    layer_size: Rect,
}

impl Pen {
    fn area(&self) -> Rect {
        Rect::new(0, 0, self.view.w, self.view.h)
    }

    fn draw(&mut self, cmd: Cmd) -> Rect {
        let d = cmd_damage(self.area(), self.layer_size, &cmd);
        if !d.is_empty() {
            self.queue.record(self.layer, self.view, &cmd);
        }
        d
    }
}

impl Draw for Pen {
    fn bounds(&self) -> Rect {
        self.area()
    }
    fn fill(&mut self, r: Rect, c: u32) -> Rect {
        self.draw(Cmd::Fill { x: r.x, y: r.y, w: r.w, h: r.h, colour: c })
    }
    fn shade(&mut self, r: Rect, c: u32, alpha: u32) -> Rect {
        self.draw(Cmd::Shade { x: r.x, y: r.y, w: r.w, h: r.h, colour: c, alpha: alpha.min(255) as u8 })
    }
    fn frame(&mut self, r: Rect, t: i32, c: u32) -> Rect {
        self.draw(Cmd::Frame { x: r.x, y: r.y, w: r.w, h: r.h, t, colour: c })
    }
    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, c: u32) -> Rect {
        self.draw(Cmd::Line { x0, y0, x1, y1, colour: c })
    }
    fn text(&mut self, x: i32, y: i32, s: &[u8], fg: u32, bg: Option<u32>) -> Rect {
        // Commands of at most `TEXT_MAX` bytes, split between characters.
        let (mut d, mut rest, mut px) = (Rect::EMPTY, s, x);
        while !rest.is_empty() {
            let part = match crate::utf8::floor(rest, TEXT_MAX) {
                [] => &rest[..1],
                p => p,
            };
            d = d.union(&self.draw(Cmd::Text { x: px, y, fg, bg, text: part }));
            px += crate::utf8::count(part) as i32 * crate::gfx::CHAR_W;
            rest = &rest[part.len()..];
        }
        d
    }
    fn disc(&mut self, cx: i32, cy: i32, r: i32, c: u32) -> Rect {
        self.draw(Cmd::Disc { cx, cy, r, colour: c })
    }
    fn capsule(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, width: i32, c: u32) -> Rect {
        self.draw(Cmd::Capsule { x0, y0, x1, y1, width, colour: c })
    }
    fn blit(&mut self, src: &Pen, from: Rect, x: i32, y: i32) -> Rect {
        // As `Canvas::blit`: clip the source to its view first, then name
        // it in the source layer's coordinates.
        let Some((to, sx, sy)) = blit_rects(src.area(), self.area(), from, x, y) else { return Rect::EMPTY };
        let cmd = Cmd::Blit { src: src.layer, x: sx + src.view.x, y: sy + src.view.y, w: to.w, h: to.h, to_x: to.x, to_y: to.y };
        self.queue.record(self.layer, self.view, &cmd);
        to
    }
    fn view(&self, r: Rect) -> Pen {
        let r = r.intersect(&self.area());
        let view = if r.is_empty() { Rect::new(self.view.x, self.view.y, 0, 0) } else { r.offset(self.view.x, self.view.y) };
        Pen { view, ..*self }
    }
}
