//! The GPU driver client (GUI design, step 1).

pub use protocols::gpu::*;

use abi::{CapSlot, Error};

use crate::exec::{ask, Reply};

/// The display mode and the framebuffer, as `#mode` answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    /// Bytes per row.
    pub stride: u32,
    /// The writable framebuffer capability, kept in a slot.
    pub framebuffer: CapSlot,
    /// Where the framebuffer is mapped (the same in every domain).
    pub addr: u64,
}

/// A GPU driver capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gpu(pub CapSlot);

fn answer(r: &Reply) -> Result<Response, Error> {
    match Response::decode(r, &[]) {
        Ok(Response::Error { code }) => Err(Error::from_code(code.code() as i64).unwrap_or(Error::BadCap)),
        Ok(r) => Ok(r),
        Err(protocols::DecodeError::Broken(_)) => Err(Error::Dead),
        Err(_) => Err(Error::BadCap),
    }
}

impl Gpu {
    /// The mode and a writable capability to the framebuffer.
    pub async fn mode(self) -> Result<Mode, Error> {
        let r = ask(self.0, &Request::Mode.encode().message)?.await;
        match answer(&r)? {
            Response::Mode { width, height, stride, framebuffer } => {
                let addr = r.cap_addr[0];
                let framebuffer = crate::keep(framebuffer)?;
                Ok(Mode { width: width as u32, height: height as u32, stride: stride as u32, framebuffer, addr })
            }
            _ => Err(Error::BadCap),
        }
    }

    /// Show a rectangle of the framebuffer; answered once it is on screen.
    pub async fn flush(self, r: crate::gfx::Rect) -> Result<(), Error> {
        if r.is_empty() {
            return Ok(());
        }
        let m = Request::Flush { x: r.x as u64, y: r.y as u64, w: r.w as u64, h: r.h as u64 }.encode().message;
        answer(&ask(self.0, &m)?.await).map(drop)
    }

    /// Move the cursor (one-way).
    pub fn cursor(self, x: i32, y: i32, visible: bool) -> Result<(), Error> {
        let m = Request::Cursor { x: x.max(0) as u64, y: y.max(0) as u64, visible: visible as u64 }.encode().message;
        crate::send(self.0, abi::NO_CAP, &m).map(drop)
    }
}
