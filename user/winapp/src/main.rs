//! A small windowed app for the GUI demos (GUI design, steps 2 and 3).
//!
//! Set-up by its starter: `#start(colour, width, height)` with caps
//! [display, memory actor], `#grant` with caps [own domain (MAP), own
//! actor (SEND, for events)], then `#open` with a continuation. It
//! allocates a double-buffered surface, opens a window, fills it with its
//! colour and its name, presents it, and answers `#opened(id, x, y)`
//! once the frame is on screen.
//!
//! Events: the keys it is sent are typed into a line of text under its
//! name (Enter prints `winapp: typed <line>` on the kernel console), a
//! left click puts a black mark where it landed (and prints `winapp:
//! click at x,y`), and `#close` (the close box) closes the window. It
//! redraws the whole surface into the frame not on screen, presents it,
//! and returns event credit every eight events.
//!
//! Step 5: with `#timer(timebase)` and caps [timer], the app watches its
//! window (`Window::watch`). When the window closes without the app
//! asking, it opens it again on the same surface (`rt::display::reopen`),
//! retrying for up to five seconds while the compositor restarts, and
//! prints `winapp: window reopened`, or `winapp: no window any more`
//! when its display capability was revoked.
#![no_std]
#![no_main]

use rt::abi::{tag, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::display::{ascii, events_cap, reopen, Display, Event, Surface, Window, SHIFT};
use rt::exec::Executor;
use rt::gfx::Rect;
use rt::protocols::input::BUTTON_LEFT;

/// The badge on the event capability the app gives the compositor.
const EVENTS: u64 = 1 << 63 | 0xe7;
const LINE_MAX: usize = 36;

struct App {
    display: CapSlot,
    memory: CapSlot,
    domain: CapSlot,
    me: CapSlot,
    colour: u32,
    width: u32,
    height: u32,
    surface: Option<Surface>,
    window: Option<Window>,
    /// The frame on screen; whether the surface needs drawing again, and
    /// whether a task is drawing it.
    shown: u32,
    dirty: bool,
    painting: bool,
    line: [u8; LINE_MAX],
    len: usize,
    mark: Option<(i32, i32)>,
    left: bool,
    events: u64,
    timer: CapSlot,
    timebase: u64,
    /// The user closed the window: do not open it again.
    closing: bool,
}

static mut A: App = App {
    display: NO_CAP,
    memory: NO_CAP,
    domain: NO_CAP,
    me: NO_CAP,
    colour: 0,
    width: 0,
    height: 0,
    surface: None,
    window: None,
    shown: 0,
    dirty: false,
    painting: false,
    line: [0; LINE_MAX],
    len: 0,
    mark: None,
    left: false,
    events: 0,
    timer: NO_CAP,
    timebase: 0,
    closing: false,
};
static mut EXEC: Executor<4, 48> = Executor::new();

fn a() -> &'static mut App {
    unsafe { &mut *core::ptr::addr_of_mut!(A) }
}

fn exec() -> &'static mut Executor<4, 48> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

/// Draw everything into frame `k`; the damage.
fn draw(k: u32) -> Rect {
    let a = a();
    let Some(s) = a.surface else { return Rect::EMPTY };
    let mut c = s.canvas(k);
    let d = c.fill(c.bounds(), a.colour);
    c.text(8, 8, b"winapp", 0, None);
    c.text(8, 40, &a.line[..a.len], 0, None);
    if let Some((x, y)) = a.mark {
        c.fill(Rect::new(x - 3, y - 3, 7, 7), 0);
    }
    d
}

async fn open() -> Result<Window, Error> {
    let a = a();
    let (s, shared) = Surface::new(a.memory, a.domain, a.width, a.height, 2).await?;
    a.surface = Some(s);
    let events = events_cap(a.me, EVENTS)?;
    let w = Display(a.display).window(&s, shared, events).await?;
    a.window = Some(w);
    let d = draw(0);
    w.title("hello").await?;
    w.present(0, d).await?;
    Ok(w)
}

/// Draw and present until nothing changed meanwhile.
async fn paint() {
    loop {
        let a = a();
        let Some(w) = a.window else { break };
        a.dirty = false;
        let k = 1 - a.shown;
        let d = draw(k);
        if w.present(k, d).await.is_err() {
            break;
        }
        let a = crate::a();
        a.shown = k;
        if !a.dirty {
            break;
        }
    }
    a().painting = false;
}

/// Wait for the window to close; unless the app closed it, open it
/// again and repaint.
async fn watch() {
    loop {
        let Some(w) = a().window else { return };
        let Ok(asked) = w.watch() else { return };
        asked.await;
        let a = a();
        if let Some(w) = a.window.take() {
            w.close();
        }
        let Some(mut s) = a.surface else { return };
        if a.closing {
            return;
        }
        let pause = a.timebase / 20;
        match reopen(Display(a.display), &mut s, a.memory, a.me, EVENTS, a.timer, pause, 100).await {
            Ok(w) => {
                let a = crate::a();
                a.surface = Some(s);
                a.window = Some(w);
                rt::println!("winapp: window reopened at {},{}", w.x, w.y);
                changed();
                let _ = w.title("hello").await;
            }
            Err(e) => {
                // Dead at once: the display capability was revoked.
                rt::println!("winapp: no window any more ({:?})", e);
                return;
            }
        }
    }
}

fn changed() {
    let a = a();
    a.dirty = true;
    if !a.painting {
        a.painting = true;
        if exec().spawn(paint()).is_err() {
            a.painting = false;
        }
    }
}

fn event(e: Event) {
    let a = a();
    match e {
        Event::Key { code, down, modifiers } if down != 0 => match ascii(code, modifiers & SHIFT != 0) {
            Some(b'\r') => {
                let line = core::str::from_utf8(&a.line[..a.len]).unwrap_or("?");
                rt::println!("winapp: typed {}", line);
            }
            Some(8) => {
                a.len = a.len.saturating_sub(1);
                changed();
            }
            Some(ch) if (0x20..0x7f).contains(&ch) && a.len < LINE_MAX => {
                a.line[a.len] = ch;
                a.len += 1;
                changed();
            }
            _ => {}
        },
        Event::Pointer { x, y, buttons } => {
            let left = buttons & BUTTON_LEFT != 0;
            if left && !a.left {
                let (x, y) = (x as i64 as i32, y as i64 as i32);
                rt::println!("winapp: click at {},{}", x, y);
                a.mark = Some((x, y));
                changed();
            }
            a.left = left;
        }
        Event::Close => {
            a.closing = true;
            if let Some(w) = a.window.take() {
                rt::println!("winapp: closing");
                w.close();
            }
        }
        _ => {}
    }
    a.events += 1;
    if a.events % 8 == 0 {
        if let Some(w) = a.window {
            let _ = w.ack(8);
        }
    }
}

fn app(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) {
        return;
    }
    let a = a();
    match d.tag {
        t if t == tag!("start") => {
            a.display = rt::keep(d.caps[0]).expect("display cap");
            a.memory = rt::keep(d.caps[1]).expect("memory cap");
            a.colour = d.data[0] as u32;
            (a.width, a.height) = (d.data[1] as u32, d.data[2] as u32);
            return;
        }
        t if t == tag!("grant") => {
            a.domain = rt::keep(d.caps[0]).expect("domain cap");
            a.me = rt::keep(d.caps[1]).expect("own cap");
            return;
        }
        t if t == tag!("timer") => {
            a.timer = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
            a.timebase = d.data[0];
            return;
        }
        t if t == tag!("open") && d.is_request() => {
            let Ok(k) = rt::keep(d.reply) else { return };
            let task = async move {
                let opened = open().await;
                let m = match opened {
                    Ok(w) => Message::with(tag!("opened"), [w.id, w.x as u64, w.y as u64]),
                    Err(e) => Message::with(tag!("error"), [e.code() as u64]),
                };
                let _ = rt::send(k, NO_CAP, &m);
                if opened.is_ok() && crate::a().timer != NO_CAP {
                    let _ = exec().spawn(watch());
                }
            };
            if exec().spawn(task).is_err() {
                let _ = rt::send(k, NO_CAP, &Message::with(tag!("error"), [Error::Full.code() as u64]));
            }
            return;
        }
        _ => {}
    }
    if d.badge == EVENTS {
        if let Ok(Some(e)) = Event::decode(d, &[]) {
            event(e);
        }
    }
}

rt::entry!(_start, app);
