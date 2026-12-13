//! A small windowed app for the GUI demos (GUI design, step 2).
//!
//! Set-up by its starter: `#start(colour, width, height)` with caps
//! [display, memory actor], `#grant` with caps [own domain (MAP), own
//! actor (SEND, for events)], then `#open` with a continuation. It
//! allocates a double-buffered surface, opens a window, fills it with its
//! colour and its name, presents it, and answers `#opened(id, x, y)`
//! once the frame is on screen.
//!
//! `#close` from the compositor (the close box) closes the window.
#![no_std]
#![no_main]

use rt::abi::{tag, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::display::{events_cap, Display, Event, Surface, Window};
use rt::exec::Executor;

/// The badge on the event capability the app gives the compositor.
const EVENTS: u64 = 1 << 63 | 0xe7;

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
}

static mut A: App = App { display: NO_CAP, memory: NO_CAP, domain: NO_CAP, me: NO_CAP, colour: 0, width: 0, height: 0, surface: None, window: None };
static mut EXEC: Executor<4, 48> = Executor::new();

fn a() -> &'static mut App {
    unsafe { &mut *core::ptr::addr_of_mut!(A) }
}

fn exec() -> &'static mut Executor<4, 48> {
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

async fn open() -> Result<Window, Error> {
    let a = a();
    let (s, shared) = Surface::new(a.memory, a.domain, a.width, a.height, 2).await?;
    a.surface = Some(s);
    let events = events_cap(a.me, EVENTS)?;
    let w = Display(a.display).window(&s, shared, events).await?;
    a.window = Some(w);
    let mut c = s.canvas(0);
    let mut d = c.fill(c.bounds(), a.colour);
    d = d.union(&c.text(8, 8, b"winapp", 0, None));
    w.title("hello").await?;
    w.present(0, d).await?;
    Ok(w)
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
        t if t == tag!("open") && d.is_request() => {
            let Ok(k) = rt::keep(d.reply) else { return };
            let task = async move {
                let m = match open().await {
                    Ok(w) => Message::with(tag!("opened"), [w.id, w.x as u64, w.y as u64]),
                    Err(e) => Message::with(tag!("error"), [e.code() as u64]),
                };
                let _ = rt::send(k, NO_CAP, &m);
            };
            if exec().spawn(task).is_err() {
                let _ = rt::send(k, NO_CAP, &Message::with(tag!("error"), [Error::Full.code() as u64]));
            }
            return;
        }
        _ => {}
    }
    if d.badge != EVENTS {
        return;
    }
    if let Ok(Some(Event::Close)) = Event::decode(d, &[]) {
        if let Some(w) = a.window.take() {
            w.close();
        }
    }
}

rt::entry!(_start, app);
