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
use crate::exec::{ask, ask_buf, Reply};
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
        if width == 0 || height == 0 || frames == 0 || pages > 1024 {
            return Err(Error::BadAddr);
        }
        let m = Memory(memory);
        let (buf, addr) = m.alloc_buf(domain, pages).await?;
        let (buf, shared) = m.share(buf, 0).await?;
        Ok((Surface { buf, addr, width, height, stride, frames }, shared))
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
        self.call(Request::Title { text: &b[..b.len().min(TITLE_MAX)] }).await
    }

    /// Return credit for `n` events (one-way).
    pub fn ack(&self, n: u64) -> Result<(), Error> {
        crate::send(self.cap, NO_CAP, &Request::Ack { n }.encode().message).map(drop)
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

/// Bits of `Event::Key`'s `modifiers`.
pub const SHIFT: u64 = 1;
pub const CTRL: u64 = 2;
pub const ALT: u64 = 4;

/// The character a key (Linux evdev code) types on a US keyboard, with
/// or without shift; `\r` for Enter, 8 for Backspace, `\t` for Tab.
pub fn ascii(code: u64, shift: bool) -> Option<u8> {
    const PLAIN: &[u8; 58] = b"\0\x1b1234567890-=\x08\tqwertyuiop[]\r\0asdfghjkl;'`\0\\zxcvbnm,./\0*\0 ";
    const SHIFTED: &[u8; 58] = b"\0\x1b!@#$%^&*()_+\x08\tQWERTYUIOP{}\r\0ASDFGHJKL:\"~\0|ZXCVBNM<>?\0*\0 ";
    let t = if shift { SHIFTED } else { PLAIN };
    match t.get(code as usize) {
        Some(&0) | None => None,
        Some(&c) => Some(c),
    }
}
