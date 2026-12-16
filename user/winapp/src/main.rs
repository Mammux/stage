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
//!
//! Embedding (step 5): `#spawn` with caps [spawn actor], then `#plug(x,
//! y, w, h)` with caps [a plugin actor, the same plugin again] makes the
//! app allocate a `w` × `h` buffer, give the plugin a writable copy
//! (`#plugin`) with a capability back (badge `EMBED`) and monitor it. The
//! plugin's `#damage` redraws the window with the buffer copied into that
//! rectangle and is answered once on screen. When the plugin goes down,
//! the app draws a grey placeholder there instead and prints `winapp:
//! plugin down, placeholder drawn`; the rest of the window is untouched.
//!
//! Draw lists (remote windows, `demo=drawlist`): `#scene` with a
//! continuation, after `#open`, draws one test scene (every draw-list
//! command, a blit from a second frame or layer, a view, shapes big
//! enough for the compositor to draw in bands) both into the surface and
//! into a new list window of the same size placed to its right, and
//! answers `#scene(x, y, bytes, checks)` once both are on screen: where
//! the list window is, the draw-list bytes sent, and bits for the
//! compositor's refusals it checked (`SCENE_*`).
#![no_std]
#![no_main]

use rt::abi::{rights, tag, CapSlot, Delivery, Error, Message, NO_CAP};
use rt::domain::{Memory, Spawn};
use rt::gfx::{rgb, Canvas, Draw, SUB};
use rt::display::{ascii, events_cap, reopen, Display, Embed, Event, ListWindow, Queue, Response, Surface, Window, SHIFT};
use rt::exec::Executor;
use rt::gfx::Rect;
use rt::protocols::input::BUTTON_LEFT;

/// The badge on the event capability the app gives the compositor.
const EVENTS: u64 = 1 << 63 | 0xe7;
/// The badge on the capability the app gives an embedded plugin.
const EMBED: u64 = 1 << 63 | 0xeb;
/// What an embedded plugin's rectangle shows once the plugin is gone.
pub const PLACEHOLDER: u32 = rgb(96, 96, 96);

/// An embedded plugin's rectangle in the surface and its buffer.
#[derive(Clone, Copy, PartialEq)]
enum Plug {
    None,
    Live,
    Down,
}
const LINE_MAX: usize = 36;

/// `#scene`'s check bits: a malformed draw list is refused, a `#draw` to
/// a surface window is refused, and a label's third list window is
/// refused.
pub const SCENE_MALFORMED: u64 = 1;
pub const SCENE_NOT_LIST: u64 = 2;
pub const SCENE_LIMIT: u64 = 4;

/// The list window's command queues (the second is for the limit check).
static QUEUE: Queue = Queue::new();
static SPARE: Queue = Queue::new();

/// The test scene, the same whatever `c` draws on; `scratch` is another
/// frame or layer of the same window. The damage.
fn scene<D: Draw>(c: &mut D, scratch: &mut D) -> Rect {
    scratch.fill(scratch.bounds(), rgb(10, 80, 40));
    scratch.disc(30 * SUB, 30 * SUB, 20 * SUB, rgb(250, 200, 0));
    let d = c.fill(c.bounds(), rgb(240, 240, 232));
    c.shade(Rect::new(10, 10, 100, 40), rgb(200, 0, 0), 96);
    c.frame(Rect::new(5, 5, 310, 190), 3, rgb(0, 0, 128));
    c.line(0, 0, 319, 199, rgb(0, 0, 0));
    c.line(319, 0, -40, 230, rgb(0, 90, 0));
    // Big enough to be drawn in several bands.
    c.disc(200 * SUB + 77, 90 * SUB, 85 * SUB + 40, rgb(30, 60, 200));
    c.capsule(20 * SUB, 180 * SUB, 300 * SUB + 100, 20 * SUB, 9 * SUB, rgb(200, 40, 40));
    c.text(12, 60, b"draw list", rgb(20, 20, 20), None);
    c.text(12, 80, b"on black", rgb(255, 255, 255), Some(0));
    c.blit(scratch, Rect::new(0, 0, 60, 60), 250, 130);
    let mut v = c.view(Rect::new(100, 120, 60, 60));
    v.fill(v.bounds(), rgb(90, 0, 90));
    v.disc(0, 0, 40 * SUB, rgb(255, 255, 255));
    v.text(-4, 20, b"clipped", 0, None);
    v.blit(scratch, Rect::new(20, 20, 50, 50), 30, 30);
    d
}

/// `#scene`: the scene in the surface (frame 0, frame 1 the scratch) and
/// in a list window (layer 0, layer 1 the scratch), side by side.
async fn show_scene() -> Result<Message, Error> {
    let a = a();
    let (Some(s), Some(w)) = (a.surface, a.window) else { return Err(Error::BadCap) };
    a.scene = true;
    let d = scene(&mut s.canvas(0), &mut s.canvas(1));
    w.present(0, d).await?;
    let a = crate::a();
    a.shown = 0;
    let events = events_cap(a.me, EVENTS)?;
    let mut l = Display(a.display).list_window(a.width, a.height, 2, events, &QUEUE).await?;
    (l.window.x, l.window.y) = (w.x + a.width as i32 + 24, w.y);
    l.window.move_to(l.window.x, l.window.y).await?;
    l.window.title("lists").await?;
    let d = scene(&mut l.pen(0), &mut l.pen(1));
    l.present(0, d).await?;
    let mut checks = 0;
    // A command the compositor does not know.
    let bad = rt::display::Request::Draw { cmds: &[42, 0, 0] }.encode();
    let malformed = rt::exec::ask_buf(l.window.cap, &bad.message, bad.payload)?.await;
    if malformed.tag == tag!("error") {
        checks |= SCENE_MALFORMED;
    }
    let not_list = rt::exec::ask_buf(w.cap, &bad.message, &[2])?.await;
    if not_list.tag == tag!("error") {
        checks |= SCENE_NOT_LIST;
    }
    // The label's second list window opens; its third is refused.
    let a = crate::a();
    let second = Display(a.display).list_window(8, 8, 1, NO_CAP, &SPARE).await;
    let third = Display(a.display).list_window(8, 8, 1, NO_CAP, &SPARE).await;
    if second.is_ok() && third.is_err() {
        checks |= SCENE_LIMIT;
    }
    if let Ok(s) = second {
        s.window.close();
    }
    crate::a().list = Some(l);
    Ok(Message::with(tag!("scene"), [l.window.x as u64, l.window.y as u64, QUEUE.sent(), checks]))
}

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
    spawn: CapSlot,
    plug: Plug,
    plug_rect: Rect,
    plug_canvas: Option<Canvas>,
    /// The plugin's `#damage` waiting for the frame that shows it.
    plug_damage: CapSlot,
    /// `#scene`: the surface shows the test scene; the list window.
    scene: bool,
    list: Option<ListWindow>,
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
    spawn: NO_CAP,
    plug: Plug::None,
    plug_rect: Rect::EMPTY,
    plug_canvas: None,
    plug_damage: NO_CAP,
    scene: false,
    list: None,
};
static mut EXEC: Executor<6, 192> = Executor::new();

fn a() -> &'static mut App {
    unsafe { &mut *core::ptr::addr_of_mut!(A) }
}

fn exec() -> &'static mut Executor<6, 192> {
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
    let r = a.plug_rect;
    match (a.plug, a.plug_canvas) {
        (Plug::Live, Some(p)) => {
            c.blit(&p, p.bounds(), r.x, r.y);
        }
        (Plug::Down, _) => {
            c.fill(r, PLACEHOLDER);
            c.text(r.x + 8, r.y + 8, b"plugin gone", 0, None);
        }
        _ => {}
    }
    d
}

/// Embed a plugin in `r`: a buffer for it, a writable copy and a
/// capability back for the plugin, and a monitor on it.
async fn embed(r: Rect, plugin: CapSlot, watch: CapSlot) {
    let a = a();
    let stride = r.w as u32 * 4;
    let pages = (stride as u64 * r.h as u64).div_ceil(4096);
    let set_up = async {
        let m = Memory(a.memory);
        let (buf, addr) = m.alloc_buf(a.domain, pages).await?;
        let (_buf, copy) = m.share(buf, rights::WRITE).await?;
        let a = crate::a();
        // SAFETY: mapped while we hold the buffer.
        a.plug_canvas = Some(unsafe { Canvas::new(addr, r.w as u32, r.h as u32, stride) });
        a.plug_rect = r;
        a.plug = Plug::Live;
        let host = rt::mint(a.me, EMBED, rights::SEND)?;
        let m = Embed::Start { width: r.w as u64, height: r.h as u64, stride: stride as u64, buffer: copy, host }.encode().message;
        rt::send(plugin, NO_CAP, &m)?;
        Spawn(a.spawn).monitor(watch)
    };
    let Ok(down) = set_up.await else {
        rt::println!("winapp: could not embed the plugin");
        return;
    };
    down.await;
    // The plugin is gone, whatever the reason.
    let a = crate::a();
    a.plug = Plug::Down;
    if a.plug_damage != NO_CAP {
        let _ = rt::drop_cap(core::mem::replace(&mut a.plug_damage, NO_CAP));
    }
    rt::println!("winapp: plugin down, placeholder drawn");
    changed();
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
        // A plugin's damage that this frame showed.
        if a.plug_damage != NO_CAP {
            let _ = rt::respond(core::mem::replace(&mut a.plug_damage, NO_CAP), Response::Ok);
        }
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
    if a.scene {
        // The test scene stays as drawn.
        return;
    }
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
        t if t == tag!("spawn") => {
            a.spawn = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
            return;
        }
        t if t == tag!("plug") && d.badge == 0 => {
            let r = Rect::new(d.data[0] as i32, d.data[1] as i32, d.data[2] as i32, d.data[3] as i32);
            let fits = r.intersect(&Rect::new(0, 0, a.width as i32, a.height as i32)) == r && !r.is_empty();
            let (Ok(plugin), Ok(watch)) = (rt::keep(d.caps[0]), rt::keep(d.caps[1])) else { return };
            if fits && a.plug == Plug::None && a.spawn != NO_CAP {
                let _ = exec().spawn(embed(r, plugin, watch));
            }
            return;
        }
        t if t == tag!("timer") => {
            a.timer = rt::keep(d.caps[0]).unwrap_or(NO_CAP);
            a.timebase = d.data[0];
            return;
        }
        t if t == tag!("scene") && d.is_request() && d.badge == 0 => {
            let Ok(k) = rt::keep(d.reply) else { return };
            let task = async move {
                let m = show_scene().await.unwrap_or_else(|e| Message::with(tag!("error"), [e.code() as u64]));
                let _ = rt::send(k, NO_CAP, &m);
            };
            if exec().spawn(task).is_err() {
                let _ = rt::send(k, NO_CAP, &Message::with(tag!("error"), [Error::Full.code() as u64]));
            }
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
    if d.badge == EMBED {
        if let Ok(Some(Embed::Damage { .. })) = Embed::decode(d, &[]) {
            // One frame at a time: a second damage before the first is
            // shown is answered with that frame too.
            if a.plug == Plug::Live && a.plug_damage == NO_CAP {
                if let Ok(k) = rt::keep(d.reply) {
                    a.plug_damage = k;
                }
            } else {
                let _ = rt::respond(d.reply, Response::Ok);
            }
            changed();
        }
        return;
    }
    if d.badge == EVENTS {
        if let Ok(Some(e)) = Event::decode(d, &[]) {
            event(e);
        }
    }
}

rt::entry!(_start, app);
