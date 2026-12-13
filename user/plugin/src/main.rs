//! A plugin for the embedding demo (GUI design, step 5).
//!
//! It owns no window and holds no display capability. An app embeds it
//! with `#plugin(width, height, stride)` and caps [a writable buffer, a
//! capability back to the app]: the plugin draws into the buffer (green,
//! with its name), sends the app `#damage` and prints `plugin: drawn`
//! once the app answers that the frame is on screen. It can draw nowhere
//! else: the buffer is the only memory of the app's it can reach.
#![no_std]
#![no_main]

use rt::abi::{CapSlot, Delivery, NO_CAP};
use rt::display::{Embed, Response};
use rt::exec::{ask, Executor};
use rt::gfx::{rgb, Canvas};

/// The colour the plugin fills its buffer with (`demo=embed` checks it).
const GREEN: u32 = rgb(60, 200, 90);

static mut EXEC: Executor<2, 32> = Executor::new();

fn exec() -> &'static mut Executor<2, 32> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

async fn draw(addr: u64, width: u32, height: u32, stride: u32, host: CapSlot) {
    // SAFETY: the buffer stays mapped while we hold its capability.
    let mut c = unsafe { Canvas::new(addr, width, height, stride) };
    let d = c.fill(c.bounds(), GREEN);
    c.text(8, 8, b"plugin", 0, None);
    let m = Embed::Damage { x: d.x as u64, y: d.y as u64, w: d.w as u64, h: d.h as u64 }.encode().message;
    let Ok(a) = ask(host, &m) else { return };
    let r = a.await;
    let r: &Delivery = &r;
    match Response::decode(r, &[]) {
        Ok(Response::Ok) => rt::println!("plugin: drawn"),
        _ => rt::println!("plugin: the app did not show the frame"),
    }
}

fn plugin(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    if let Ok(Some(Embed::Start { width, height, stride, buffer, host })) = Embed::decode(d, &[]) {
        let (Ok(_buf), Ok(host)) = (rt::keep(buffer), rt::keep(host)) else { return };
        // The buffer's address is the same in every domain.
        let addr = d.cap_addr[0];
        if addr == 0 || host == NO_CAP {
            return;
        }
        let _ = exec().spawn(draw(addr, width as u32, height as u32, stride as u32, host));
    }
}

rt::entry!(_start, plugin);
