//! The GUI (GUI design): starting the GPU driver at boot, and the checks
//! of the GUI demos that run after it.
//!
//! The GPU's registers and IRQ line follow the disk's, the network
//! card's and the entropy device's in the root actor's capability table;
//! the input devices' follow the GPU's.
//!
//! With a GPU, the compositor starts after the driver, in a domain pinned
//! to hart 0 (its actors share the scene without locks). Programs the
//! root actor starts get a display capability whose badge names a label
//! it registered with the compositor (`display_for`).
//!
//! `demo=gpu` (step 1): the root actor asks the driver for the mode and
//! the framebuffer, draws a test pattern (four coloured quadrants and a
//! black square in the middle), flushes it and prints `gpu: test pattern
//! on screen`. The host then takes a screendump through QMP and checks
//! the pixels, and types `exit`. This boot starts no compositor.
//!
//! `demo=windows` (step 2): two `winapp`s, A and B, open overlapping
//! windows. The root actor reads the framebuffer itself: each window
//! shows its colour, B (opened last) is on top and has the focused frame,
//! the labels are drawn, the desktop shows elsewhere. Then it kills B's
//! domain, and B's window must go (the kernel's `#unreferenced` closes
//! it), showing A beneath. It prints `windows: on screen` for the host's
//! screendump check.
//!
//! `demo=input` (step 3): one `winapp` opens a window and the root actor
//! prints `input: ready`. The host then clicks in the window, types `hi`
//! and Enter, and drags the window by its title bar, all through QMP, and
//! checks the screen; the app's `winapp: typed hi` and `winapp: click at`
//! lines show the events arrived.
//!
//! The terminal (step 4): a `term` window running a shell with the
//! `user` profile, in a domain under the terminal's (killing the
//! terminal's domain ends its shell too). `term` is a program on the
//! disk: the root actor loads it from there at boot when the screen is
//! shown (`gui=on`) and for `demo=term`, and gives it what a desktop
//! shell's program gets (`setup_app`), including a capability for
//! asking for its shell (`shell_for`). In `demo=term` the root actor
//! prints `term: ready` once the shell has greeted the window; the host
//! types `ls`, `run hello`, `run term 40 12 &` (a second terminal, which
//! it ends) and `exit` into the windows through QMP and reads the text
//! back off screendumps, and the root actor checks the terminal's grid
//! (`#screen`) once the shell has exited.
//!
//! Remote windows: `demo=drawlist` (a list window shows what a surface
//! window shows) and `demo=rwindow` (a linked instance's clock in a
//! window here); `display_for_peer` and `give_display` pass a display
//! with a desktop shell's `HOST:run` and hand it to the program there.

use rt::abi::{boot, rights, tag, CapSlot, Error, Message, NO_CAP};
use rt::display::{theme, BORDER, TITLE_H};
use rt::domain::{Memory, Spawn};
use rt::gfx::{rgb, Canvas, Rect, CHAR_H, CHAR_W};
use rt::gpu::{Gpu, Mode};
use rt::println;

use rt::caretaker::Caretaker;
use rt::supervisor::{Child, Event, Supervisor};

use crate::boot::{b, call, grant, load_program, load_program_on, load_under, only, DMA, MEMORY, ROOT_DOMAIN, SPAWN, TIMER};

const REPORT: CapSlot = CapSlot(1);
/// Where the GPU driver sees its registers.
const GPU_VA: u64 = 0x1000_0000;

/// The GPU driver and the compositor (unbadged, all rights), once up.
static mut GPU: CapSlot = NO_CAP;
static mut COMP: CapSlot = NO_CAP;
/// Labels registered with the compositor so far.
static mut LABELS: u64 = 0;

/// Where the input drivers see their device registers.
const INPUT_VA: u64 = 0x1000_0000;
/// The compositor's badge bits for input drivers (`compositor::INPUT`).
const INPUT_BADGE: u64 = 1 << 63 | 0x100;

/// The GPU's registers and line.
fn gpu_slots() -> (CapSlot, CapSlot) {
    let first = 10 + 2 * (b().disk as u32 + b().net as u32 + b().rng as u32);
    (CapSlot(first), CapSlot(first + 1))
}

/// Input device `k`'s registers and line, after the GPU's.
fn input_slots(k: u32) -> (CapSlot, CapSlot) {
    let first = gpu_slots().0 .0 + 2 * b().gpu as u32 + 2 * k;
    (CapSlot(first), CapSlot(first + 1))
}

/// Start the virtio-gpu driver in a domain of its own.
pub async fn start() -> Result<(), Error> {
    let (dom, gpu) = load_program("gpu").await?;
    let mmio = Memory(MEMORY).map_mmio(dom, GPU_VA, gpu_slots().0).await?;
    let _ = rt::drop_cap(mmio);
    grant(gpu, tag!("start"), GPU_VA, [only(MEMORY, rights::SEND), only(dom, rights::MAP | rights::GRANT)])?;
    grant(gpu, tag!("grant"), 0, [only(DMA, rights::GRANT), only(gpu_slots().1, rights::SEND)])?;
    // `#init(width, height)`: the size asked for at boot, or zeros.
    call(gpu, &Message::with(tag!("init"), [b().screen.0, b().screen.1])).await?;
    unsafe { GPU = gpu };
    // The step 1 test draws on the framebuffer itself.
    if b().gui_test & boot::GPU_TEST == 0 {
        start_compositor(gpu).await?;
    }
    Ok(())
}

/// The compositor's supervisor (step 5): at most three restarts in ten
/// seconds.
static mut GUISUP: Supervisor<1> = Supervisor::new(["compositor"]);
const COMPOSITOR: usize = 0;

fn guisup() -> &'static mut Supervisor<1> {
    unsafe { &mut *core::ptr::addr_of_mut!(GUISUP) }
}

/// The compositor, under its supervisor, then the input drivers.
async fn start_compositor(_gpu: CapSlot) -> Result<(), Error> {
    guisup().configure(SPAWN, NO_CAP, 3, 10 * b().timebase);
    rt::supervisor::start(guisup, COMPOSITOR, start_comp_child).await?;
    for k in 0..b().inputs as u32 {
        start_input(unsafe { COMP }, k).await?;
    }
    Ok(())
}

/// Start a compositor, in a domain whose actors stay on hart 0, and
/// connect what the last one had (step 5): the labels by name, the input
/// drivers, and every display caretaker, which is pointed at the new
/// compositor with its label's badge. Apps whose windows closed with the
/// old one open them again through their unchanged display capability.
async fn start_comp_child(_: usize) -> Result<Child, Error> {
    let home = (b().harts > 1).then_some(0);
    let (dom, comp) = load_program_on("compositor", 0, 0, home).await?;
    let gpu = unsafe { GPU };
    grant(comp, tag!("start"), 0, [only(gpu, rights::SEND), only(SPAWN, rights::SEND)])?;
    grant(comp, tag!("grant"), 0, [only(dom, rights::SPAWN | rights::GRANT), only(comp, rights::SEND)])?;
    // List windows' layers (remote windows): the compositor allocates them.
    grant(comp, tag!("memory"), 0, [only(MEMORY, rights::SEND), only(dom, rights::MAP | rights::GRANT)])?;
    call(comp, &Message::new(tag!("init"))).await?;
    rt::send(comp, NO_CAP, &Message::with(tag!("keymap"), [b().keymap]))?;
    let old = core::mem::replace(unsafe { &mut *core::ptr::addr_of_mut!(COMP) }, only(comp, rights::SEND | rights::GRANT));
    if old != NO_CAP {
        let _ = rt::drop_cap(old);
    }
    let comp_send = unsafe { COMP };
    for id in 1..=unsafe { LABELS } as usize {
        let l = labels()[id];
        rt::send_buf(comp_send, NO_CAP, &Message::with(tag!("label"), [id as u64, l.remote as u64]), &l.name[..l.len])?;
        if l.revoke != NO_CAP {
            rt::caretaker::retarget(l.revoke, rt::mint(comp_send, 1 << 63 | id as u64, rights::SEND)?, NO_CAP)?;
        } else {
            // A revoked label stays revoked.
            rt::send(comp_send, NO_CAP, &Message::with(tag!("revoke"), [id as u64]))?;
        }
    }
    for k in 0..INPUTS_MAX {
        let input = unsafe { INPUT_DRV[k] };
        if input != NO_CAP {
            wire_input(comp_send, input, k as u32)?;
        }
    }
    Ok(Child { actor: comp, domain: dom, publish: NO_CAP })
}

/// The compositor went down: restart it. True if the delivery was the
/// compositor supervisor's.
pub fn handle_sup(d: &rt::abi::Delivery) -> bool {
    match guisup().handle(d) {
        Event::Restart(_, why) => {
            println!("root: the compositor went down ({}), restarting it", rt::abi::down::name(why));
            let task = async {
                match rt::supervisor::start(guisup, COMPOSITOR, start_comp_child).await {
                    Ok(()) => println!("root: compositor is back (restart {})", guisup().restarts(COMPOSITOR)),
                    Err(e) => println!("root: the compositor could not be restarted: {:?}", e),
                }
            };
            if crate::boot::exec().spawn(task).is_err() {
                println!("root: no room to restart the compositor");
            }
            true
        }
        Event::GaveUp(_, why) => {
            println!("root: the compositor went down ({}) too often: giving up on it", rt::abi::down::name(why));
            true
        }
        Event::None => false,
    }
}

/// The input drivers (SEND and GRANT, to mint from), to wire them to a
/// restarted compositor.
const INPUTS_MAX: usize = 2;
static mut INPUT_DRV: [CapSlot; INPUTS_MAX] = [NO_CAP; INPUTS_MAX];

/// Wire input driver `k` to the compositor both ways: events one way,
/// credit the other. A new `#sink` gives the driver full credit again.
fn wire_input(comp: CapSlot, input: CapSlot, k: u32) -> Result<(), Error> {
    grant(comp, tag!("input"), k as u64, [only(input, rights::SEND), NO_CAP])?;
    grant(input, tag!("sink"), 0, [rt::mint(comp, INPUT_BADGE | k as u64, rights::SEND)?, NO_CAP])
}

/// Input driver `k` (keyboard or tablet) in a domain of its own, wired to
/// the compositor.
async fn start_input(comp: CapSlot, k: u32) -> Result<(), Error> {
    let (dom, input) = load_program("input").await?;
    let mmio = Memory(MEMORY).map_mmio(dom, INPUT_VA, input_slots(k).0).await?;
    let _ = rt::drop_cap(mmio);
    grant(input, tag!("start"), INPUT_VA, [only(MEMORY, rights::SEND), only(dom, rights::MAP | rights::GRANT)])?;
    grant(input, tag!("grant"), 0, [only(DMA, rights::GRANT), only(input_slots(k).1, rights::SEND)])?;
    call(input, &Message::new(tag!("init"))).await?;
    wire_input(comp, input, k)?;
    unsafe { INPUT_DRV[k as usize] = only(input, rights::SEND | rights::GRANT) };
    let _ = (rt::drop_cap(dom), rt::drop_cap(input));
    Ok(())
}

/// Labels the compositor can show (its `MAX_LABELS`), and how long a
/// label's name may be.
const MAX_LABELS: usize = 16;
const NAME_MAX: usize = 24;

/// What the root actor remembers of a label (step 5): its name, to
/// register it again with a restarted compositor, and the revoke
/// capability of the caretaker in front of the display capability it
/// handed out.
#[derive(Clone, Copy)]
struct Label {
    name: [u8; NAME_MAX],
    len: usize,
    revoke: CapSlot,
    /// The caretaker's forward capability with GRANT, to mint each
    /// holder of the label its own SEND-only copy.
    forward: CapSlot,
    /// The label is for a program on a linked instance (remote windows):
    /// the compositor sends its events through a bridge with `Push`.
    remote: bool,
}

static mut LABEL_TAB: [Label; MAX_LABELS] = [Label { name: [0; NAME_MAX], len: 0, revoke: NO_CAP, forward: NO_CAP, remote: false }; MAX_LABELS];
static mut DISPLAY_CARE: [Caretaker; MAX_LABELS] = [const { Caretaker::new() }; MAX_LABELS];
rt::caretaker_entry!(display_caretaker_main);

fn labels() -> &'static mut [Label; MAX_LABELS] {
    unsafe { &mut *core::ptr::addr_of_mut!(LABEL_TAB) }
}

/// A display capability for a program the root actor starts: SEND only,
/// to a caretaker in front of the compositor, badged with a new label
/// that the compositor shows as `name` on every window opened through it
/// (the label of that name, if there is one and it was not revoked: all
/// of its holders lose their windows when it is revoked).
/// The root actor keeps the caretaker's revoke capability: it can take
/// the display away (`revoke_display`) and point it at a restarted
/// compositor. Returns the capability and the label.
pub async fn display_for(name: &str) -> Result<(CapSlot, u64), Error> {
    display_for_kind(name, false).await
}

/// [`display_for`], with whether the label is for a remote window.
async fn display_for_kind(name: &str, remote: bool) -> Result<(CapSlot, u64), Error> {
    let comp = unsafe { COMP };
    if comp == NO_CAP {
        return Err(Error::Dead);
    }
    // A label of that name that is not revoked serves again (each run of
    // the same program): another SEND-only forward capability to its
    // caretaker, minted from the one the root actor keeps with GRANT (the
    // revoke capability is badged, and a badge cannot be changed).
    let n = name.len().min(NAME_MAX);
    for id in 1..=unsafe { LABELS } as usize {
        let l = labels()[id];
        if l.len == n && l.name[..n] == name.as_bytes()[..n] && l.revoke != NO_CAP {
            return Ok((rt::mint(l.forward, 0, rights::SEND)?, id as u64));
        }
    }
    let id = unsafe {
        if LABELS as usize + 1 >= MAX_LABELS {
            return Err(Error::Full);
        }
        LABELS += 1;
        LABELS
    };
    let l = &mut labels()[id as usize];
    l.len = name.len().min(NAME_MAX);
    l.name[..l.len].copy_from_slice(&name.as_bytes()[..l.len]);
    l.remote = remote;
    rt::send_buf(comp, NO_CAP, &Message::with(tag!("label"), [id, remote as u64]), name.as_bytes())?;
    let target = rt::mint(comp, 1 << 63 | id, rights::SEND)?;
    let state = unsafe { core::ptr::addr_of_mut!(DISPLAY_CARE[id as usize]) };
    let r = rt::caretaker::caretaker_giving(SPAWN, ROOT_DOMAIN, display_caretaker_main as *const () as u64, state, target, rights::SEND | rights::GRANT).await?;
    let l = &mut labels()[id as usize];
    (l.revoke, l.forward) = (r.revoke, r.forward);
    Ok((rt::mint(r.forward, 0, rights::SEND)?, id))
}

/// Take label `id`'s display away (step 5): revoke the caretaker in
/// front of it, so its holder can open no more windows, then have the
/// compositor close every window opened through it and refuse the label
/// from now on. The app keeps running.
pub async fn revoke_display(id: u64) -> Result<(), Error> {
    let l = &mut labels()[id as usize];
    let revoke = core::mem::replace(&mut l.revoke, NO_CAP);
    if revoke == NO_CAP {
        return Err(Error::Dead);
    }
    let forward = core::mem::replace(&mut l.forward, NO_CAP);
    if forward != NO_CAP {
        let _ = rt::drop_cap(forward);
    }
    let r = rt::exec::ask(revoke, &rt::protocols::caretaker::Request::Revoke.encode().message)?.await;
    let _ = rt::drop_cap(revoke);
    if r.tag != tag!("ok") {
        return Err(Error::Dead);
    }
    call(unsafe { COMP }, &Message::with(tag!("revoke"), [id])).await?;
    Ok(())
}

/// Whether there is a compositor to open windows on.
pub fn has_display() -> bool {
    unsafe { COMP != NO_CAP }
}

/// A display labelled `name` for a program a linked instance runs for a
/// desktop shell here (remote windows): as [`display_for`], with GRANT,
/// so that the bridge can pass it on.
pub async fn display_for_peer(name: &str) -> Result<CapSlot, Error> {
    let (display, id) = display_for_kind(name, true).await?;
    let _ = rt::drop_cap(display);
    rt::mint(labels()[id as usize].forward, 0, rights::SEND | rights::GRANT)
}

/// Give a program that a linked instance's desktop shell runs here the
/// GUI set-up before its `#start` (remote windows): `display` is that
/// instance's display, through the bridge, and the rest is ours: the
/// memory actor, its own domain and actor, the timer and the wall clock.
pub fn give_display(actor: CapSlot, dom: CapSlot, display: CapSlot, grants: crate::run::Grants) -> Result<(), Error> {
    setup(actor, dom, display, crate::boot::ROOT_GUEST_SHELLS, grants)
}

/// What a graphical program gets before `#start`, as its manifest
/// (`grants`) asks: for `window`, `display`, the memory actor, its own
/// domain and actor, the timer and the wall-clock epoch; for `shells`, a
/// capability to ask us for shells (badge `shells`, see [`shell_for`])
/// with its domain to create them under; for `observe` (the monitor
/// app), the trace service, through a capability that may only
/// `#snapshot`.
fn setup(actor: CapSlot, dom: CapSlot, display: CapSlot, shells: u64, grants: crate::run::Grants) -> Result<(), Error> {
    use rt::program::Setup;
    if grants.window {
        rt::send(actor, NO_CAP, &Setup::Display { display, memory: only(MEMORY, rights::SEND) }.encode().message)?;
        let own = Setup::Own { domain: only(dom, rights::MAP | rights::GRANT), actor: only(actor, rights::SEND | rights::GRANT) };
        rt::send(actor, NO_CAP, &own.encode().message)?;
        rt::send(actor, NO_CAP, &Setup::Clock { epoch_ns: crate::wall::epoch_ns(), timer: only(TIMER, rights::SEND) }.encode().message)?;
    } else if display != NO_CAP {
        let _ = rt::drop_cap(display);
    }
    if grants.shells {
        let shells = Setup::Shells { shells: crate::boot::client(crate::boot::SELF, shells & !crate::boot::CLIENT), domain: only(dom, rights::SPAWN | rights::GRANT) };
        rt::send(actor, NO_CAP, &shells.encode().message)?;
    }
    if grants.observe {
        let tracer = rt::mint(crate::boot::TRACER, rt::abi::snapshot::OBSERVER, rights::SEND)?;
        rt::send(actor, NO_CAP, &Setup::Observe { tracer }.encode().message)?;
    }
    Ok(())
}

/// Whether there is a compositor, so that [`setup_app`] gives what it
/// gives.
pub fn has_compositor() -> bool {
    (unsafe { COMP }) != NO_CAP
}

/// A program that a desktop shell runs (the clock app, the terminal),
/// between loading and `#start`: a display labelled with its name and
/// the rest of [`setup`]. Nothing if there is no compositor.
pub async fn setup_app(actor: CapSlot, dom: CapSlot, name: &str, grants: crate::run::Grants) -> Result<(), Error> {
    if unsafe { COMP } == NO_CAP || !(grants.window || grants.shells || grants.observe) {
        return Ok(());
    }
    let display = if grants.window { display_for(name).await?.0 } else { NO_CAP };
    setup(actor, dom, display, crate::boot::ROOT_SHELLS, grants)
}

/// `#shell` from a program we set up (badge `ROOT_SHELLS`, or
/// `ROOT_GUEST_SHELLS` for a linked instance's program): load a shell
/// under the domain it sent, wired to the terminal it sent, with the
/// `user` profile; a desktop shell (whose programs get a display) for
/// our own programs. Answers with the shell.
pub fn shell_for(d: &rt::abi::Delivery) {
    let keep = |c: CapSlot| rt::keep(c).unwrap_or(NO_CAP);
    let (k, term, dom) = (keep(d.reply), keep(d.caps[0]), keep(d.caps[1]));
    let profile = if d.badge == crate::boot::ROOT_SHELLS { crate::boot::ROOT_DESKTOP } else { crate::boot::ROOT_USER };
    if k == NO_CAP || exec_spawn(shell_task(k, term, dom, profile)).is_err() {
        for c in [k, term, dom] {
            if c != NO_CAP {
                let _ = rt::drop_cap(c);
            }
        }
    }
}

fn exec_spawn<F: core::future::Future<Output = ()> + 'static>(f: F) -> Result<(), ()> {
    crate::boot::exec().spawn(f).map_err(|_| ())
}

async fn shell_task(k: CapSlot, term: CapSlot, dom: CapSlot, profile: u64) {
    use rt::program::{Shelled, TERMINAL_BYE, TERMINAL_TTY};
    let r = async {
        if term == NO_CAP || dom == NO_CAP {
            return Err("a terminal and a domain");
        }
        let (sdom, shell) = load_under("shell", dom).await.map_err(|_| "load the shell")?;
        let mint = |badge: u64, r: u8| rt::mint(term, badge, r).unwrap_or(NO_CAP);
        let tty = [mint(TERMINAL_TTY, rights::SEND), mint(TERMINAL_TTY, rights::SEND | rights::GRANT), mint(TERMINAL_BYE, rights::SEND)];
        let wired = crate::sessions::profile_shell(shell, sdom, tty, profile);
        let answer = only(shell, rights::SEND);
        let _ = rt::drop_cap(sdom);
        let _ = rt::drop_cap(shell);
        wired.map(|_| answer)
    };
    match r.await {
        Ok(shell) => {
            let _ = rt::send(k, NO_CAP, &Shelled::Shell { shell }.encode().message);
        }
        Err(why) => {
            println!("root: no shell for a terminal: {}", why);
            let _ = rt::send(k, NO_CAP, &Message::with(tag!("error"), [Error::BadCap as i64 as u64]));
        }
    }
    for c in [term, dom] {
        if c != NO_CAP {
            let _ = rt::drop_cap(c);
        }
    }
}

/// Give a program the root actor started the timer, so it can retry
/// opening its window while the compositor restarts.
fn give_timer(app: CapSlot) -> Result<u64, Error> {
    let mut m = Message::with(tag!("timer"), [b().timebase]);
    m.caps[0] = only(TIMER, rights::SEND);
    rt::send(app, NO_CAP, &m)
}

/// The GUI test the boot asked for.
pub async fn test() {
    let t = b().gui_test;
    let ok = if t & boot::GPU_TEST != 0 {
        gpu_test().await
    } else if t & boot::WINDOWS_TEST != 0 {
        windows_test().await
    } else if t & boot::INPUT_TEST != 0 {
        input_test().await
    } else if t & boot::TERM_TEST != 0 {
        term_test().await
    } else if t & boot::WINREVOKE_TEST != 0 {
        winrevoke_test().await
    } else if t & boot::WINRESTART_TEST != 0 {
        winrestart_test().await
    } else if t & boot::EMBED_TEST != 0 {
        embed_test().await
    } else if t & boot::CLOCK_TEST != 0 {
        clock_test().await
    } else if t & boot::MONITOR_TEST != 0 {
        monitor_test().await
    } else if t & boot::UI_TEST != 0 {
        ui_test().await
    } else if t & boot::DRAWLIST_TEST != 0 {
        drawlist_test().await
    } else if t & boot::RWINDOW_TEST != 0 {
        rwindow_test().await
    } else {
        // The screen is shown: open a terminal on it.
        if unsafe { COMP } != NO_CAP {
            if let Err(what) = start_terminal().await {
                println!("gui: no terminal: {}", what);
            }
        }
        return;
    };
    if let Err(what) = ok {
        println!("gui: test failed: {}", what);
        let _ = rt::send(REPORT, NO_CAP, &Message::with(tag!("done"), [0, 0]));
    }
}

/// The colours of the test pattern's quadrants, left to right, top to
/// bottom (`cargo xtask test` checks the same ones).
const QUADRANTS: [u32; 4] = [rgb(255, 0, 0), rgb(0, 255, 0), rgb(0, 0, 255), rgb(255, 255, 255)];

async fn gpu_test() -> Result<(), &'static str> {
    let gpu = unsafe { GPU };
    if gpu == NO_CAP {
        return Err("no GPU driver (is there a virtio-gpu device?)");
    }
    let gpu = Gpu(gpu);
    let m = mode().await?;
    // SAFETY: the driver's answer maps the framebuffer here while we hold it.
    let mut c = unsafe { Canvas::new(m.addr, m.width, m.height, m.stride) };
    let (w, h) = (c.width / 2, c.height / 2);
    for (k, &colour) in QUADRANTS.iter().enumerate() {
        c.fill(Rect::new((k as i32 % 2) * w, (k as i32 / 2) * h, w, h), colour);
    }
    c.fill(Rect::new(w - 32, h - 32, 64, 64), 0);
    gpu.flush(c.bounds()).await.map_err(|_| "#flush")?;
    let _ = rt::drop_cap(m.framebuffer);
    println!("gpu: test pattern on screen ({}x{})", m.width, m.height);
    Ok(())
}

/// A `winapp` the root actor started, and its window.
struct App {
    domain: CapSlot,
    /// The app (SEND), and its display's label.
    actor: CapSlot,
    label: u64,
    x: i32,
    y: i32,
}

/// Start a `winapp` labelled `name` with a `w` × `h` window of `colour`;
/// returns once its first frame is on screen.
async fn start_app(name: &str, colour: u32, w: u32, h: u32) -> Result<App, &'static str> {
    let (dom, app) = load_program("winapp").await.map_err(|_| "load winapp")?;
    let (display, label) = display_for(name).await.map_err(|_| "display capability")?;
    let mut m = Message::with(tag!("start"), [colour as u64, w as u64, h as u64]);
    m.caps = [display, only(MEMORY, rights::SEND)];
    rt::send(app, NO_CAP, &m).map_err(|_| "start winapp")?;
    grant(app, tag!("grant"), 0, [only(dom, rights::MAP | rights::GRANT), only(app, rights::SEND | rights::GRANT)]).map_err(|_| "grant")?;
    give_timer(app).map_err(|_| "timer")?;
    let r = call(app, &Message::new(tag!("open"))).await.map_err(|_| "winapp could not open its window")?;
    let actor = only(app, rights::SEND);
    let _ = rt::drop_cap(app);
    Ok(App { domain: dom, actor, label, x: r.data[1] as i32, y: r.data[2] as i32 })
}

/// The GPU's mode and framebuffer. The driver answers `Full` while it is
/// busy with another `#mode` or a flush (the compositor's, as windows
/// draw), so ask again for up to a second.
async fn mode() -> Result<Mode, &'static str> {
    for _ in 0..100 {
        match Gpu(unsafe { GPU }).mode().await {
            Ok(m) => return Ok(m),
            Err(Error::Full) => crate::sessions::sleep_ms(10).await,
            Err(_) => break,
        }
    }
    Err("#mode")
}

/// The root actor's own view of the framebuffer.
async fn screen() -> Result<(Mode, Canvas), &'static str> {
    let m = mode().await?;
    // SAFETY: mapped while we hold `m.framebuffer`.
    Ok((m, unsafe { Canvas::new(m.addr, m.width, m.height, m.stride) }))
}

/// Pixels of colour `c` in `r`.
fn count(fb: &Canvas, r: Rect, c: u32) -> usize {
    let mut n = 0;
    for y in r.y..r.bottom() {
        for x in r.x..r.right() {
            n += (fb.get(x, y) == c) as usize;
        }
    }
    n
}

/// Wait up to `ms` for `f` to hold.
async fn until(ms: u64, f: impl Fn() -> bool) -> bool {
    for _ in 0..ms / 20 {
        if f() {
            return true;
        }
        crate::sessions::sleep_ms(20).await;
    }
    f()
}

pub const COLOUR_A: u32 = rgb(40, 120, 220);
pub const COLOUR_B: u32 = rgb(230, 140, 40);

async fn windows_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    let a = start_app("app A", COLOUR_A, 320, 200).await?;
    let bb = start_app("app B", COLOUR_B, 320, 200).await?;
    let (m, fb) = screen().await?;
    let mut ok = 0;
    let mut failed = 0;
    let mut check = |good: bool, what: &str| {
        if good {
            ok += 1;
        } else {
            failed += 1;
        }
        println!("windows: {} {}", if good { "ok  " } else { "FAIL" }, what);
    };
    // B opens below and to the right of A, overlapping it.
    check(bb.x > a.x && bb.y > a.y && bb.x < a.x + 320 && bb.y < a.y + 200, "the second window opens overlapping the first");
    check(fb.get(a.x + 10, a.y + 50) == COLOUR_A, "app A's surface is on screen");
    check(fb.get(bb.x + 10, bb.y + 50) == COLOUR_B, "app B's surface is on top where they overlap");
    check(fb.get(bb.x + 30, bb.y - TITLE_H + 1) == theme::FRAME_FOCUSED, "app B, opened last, has the focused title bar");
    check(fb.get(a.x + 30, a.y - TITLE_H + 1) == theme::FRAME, "app A's title bar is unfocused");
    let bar = |x: i32, y: i32| Rect::new(x, y - TITLE_H, 120, TITLE_H);
    check(count(&fb, bar(bb.x, bb.y), theme::LABEL_TEXT) > 20 && count(&fb, bar(a.x, a.y), theme::LABEL_TEXT) > 20, "both title bars show their label");
    check(fb.get(a.x - BORDER, a.y + 100) == theme::FRAME, "app A has a border");
    check(fb.get(m.width as i32 - 10, m.height as i32 - 10) == theme::DESKTOP, "the desktop shows elsewhere");
    // Killing B's domain drops its window capability: the window closes.
    let _ = Spawn(SPAWN).kill(bb.domain).await;
    let gone = until(3000, || fb.get(bb.x + 10, bb.y + 50) == COLOUR_A).await;
    check(gone, "killing app B's domain closes its window and shows app A beneath");
    let stats = call(unsafe { COMP }, &Message::new(tag!("stats"))).await.map_err(|_| "#stats")?;
    check(stats.data[1] == 1, "the compositor has one window left");
    let _ = rt::drop_cap(m.framebuffer);
    let _ = a.domain;
    if failed > 0 {
        println!("windows: {} of {} checks failed", failed, ok + failed);
        return Err("windows");
    }
    println!("windows: all {} checks passed after {} compositions", ok, stats.data[0]);
    println!("windows: on screen, A at {},{}, B was at {},{}", a.x, a.y, bb.x, bb.y);
    Ok(())
}

async fn input_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    if b().inputs < 2 {
        return Err("needs a virtio keyboard and a virtio tablet");
    }
    let a = start_app("app A", COLOUR_A, 320, 200).await?;
    println!("input: ready, window at {},{}", a.x, a.y);
    Ok(())
}

/// A terminal window: its actor (unbadged, for `#screen`) and where its
/// surface is on screen.
struct Terminal {
    actor: CapSlot,
}

/// Start the `term` program from the disk, as a desktop shell's `run
/// term` would, with a grid that fits the screen; it opens its window
/// and asks us for its shell (`shell_for`). We keep its actor, unbadged,
/// for `#screen`.
async fn start_terminal() -> Result<Terminal, &'static str> {
    // As many cells as fit the screen, up to 80 x 24: QEMU's window can
    // make the mode smaller than asked for (640 x 480 with GTK).
    let mode = mode().await?;
    let _ = rt::drop_cap(mode.framebuffer);
    let cols = (mode.width as i32 - 2 * BORDER - 24) / CHAR_W;
    let rows = (mode.height as i32 - TITLE_H - 2 * BORDER - 24) / CHAR_H;
    let (dom, term, grants) = crate::run::load_file(b"term").await?;
    let set = setup_app(term, dom, "terminal", grants).await;
    let _ = rt::drop_cap(dom);
    set.map_err(|_| "display capability")?;
    let mut args = [0u8; 24];
    let n = decimal(cols.max(1) as u64, &mut args);
    args[n] = b' ';
    let n = n + 1 + decimal(rows.max(1) as u64, &mut args[n + 1..]);
    let console = crate::boot::console_client();
    let start = rt::program::Request::Start { console, timebase: b().timebase, args: &args[..n] }.encode();
    rt::send_buf(term, NO_CAP, &start.message, start.payload).map_err(|_| "start term")?;
    // Ready once its shell has greeted it (in a window: it opens its
    // window before it asks for the shell).
    static mut GRID: [u8; 2048] = [0; 2048];
    let grid = unsafe { &mut *core::ptr::addr_of_mut!(GRID) };
    for _ in 0..300 {
        if let Some((len, _)) = screen_text(term, grid).await {
            if grid[..len].windows(10).any(|w| w == b"Type help.") {
                return Ok(Terminal { actor: term });
            }
        }
        crate::sessions::sleep_ms(100).await;
    }
    Err("the terminal's shell did not greet it")
}

/// `n` in decimal at the start of `out`; its length.
fn decimal(mut n: u64, out: &mut [u8]) -> usize {
    let mut digits = [0u8; 20];
    let mut k = 0;
    loop {
        digits[k] = b'0' + (n % 10) as u8;
        k += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    for i in 0..k {
        out[i] = digits[k - 1 - i];
    }
    k
}

/// The terminal's grid as text, and whether its shell has exited.
async fn screen_text(term: CapSlot, out: &mut [u8; 2048]) -> Option<(usize, bool)> {
    let r = call(term, &Message::new(tag!("screen"))).await.ok()?;
    // SAFETY: copied out before the next ask.
    let p = unsafe { r.payload() };
    let n = p.len().min(out.len());
    out[..n].copy_from_slice(&p[..n]);
    Some((n, r.data[0] != 0))
}

async fn term_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    let t = start_terminal().await?;
    println!("term: ready");
    // A static buffer keeps the task small enough for root's executor.
    static mut TEXT: [u8; 2048] = [0; 2048];
    let text = unsafe { &mut *core::ptr::addr_of_mut!(TEXT) };
    let mut seen = (0, false);
    // The host drives the terminal through `ls` and `run hello` before
    // the ANSI test clears and scrolls the grid; note those outputs as
    // they appear instead of expecting them on the final screen.
    let mut saw_files = false;
    let mut saw_hello = false;
    for _ in 0..3000 {
        seen = screen_text(t.actor, text).await.ok_or("#screen")?;
        let now = core::str::from_utf8(&text[..seen.0]).unwrap_or("");
        saw_files |= now.contains("file(s)");
        saw_hello |= now.contains("first primes") && now.contains("exited with code 0");
        if seen.1 {
            break;
        }
        crate::sessions::sleep_ms(10).await;
    }
    let s = core::str::from_utf8(&text[..seen.0]).unwrap_or("");
    let mut ok = 0;
    let mut failed = 0;
    let mut check = |good: bool, what: &str| {
        if good {
            ok += 1;
        } else {
            failed += 1;
        }
        println!("term: {} {}", if good { "ok  " } else { "FAIL" }, what);
    };
    check(seen.1, "the shell exited (exit typed into the window)");
    check(s.contains("stage> run term 40 12 &"), "the typed command is echoed");
    check(s.contains("run: term exited with code 0"), "run term & ran a second terminal from the disk, which exited");
    check(saw_files, "ls lists the disk in the window");
    check(saw_hello, "run hello writes to the terminal and exits");
    check(s.contains("[shell exited]"), "the terminal shows that its shell exited");
    if b().keymap == 1 {
        check(s.matches(rt::abi::boot::NORWEGIAN_TEXT).count() >= 2, "the Norwegian text typed came back (typed, and echoed by the shell)");
    }
    if failed > 0 {
        println!("term: the window held:\n{}", s);
        println!("term: {} of {} checks failed", failed, ok + failed);
        return Err("term");
    }
    println!("term: all {} checks passed", ok);
    // Leave the host time for its last screendump, then end the boot: the
    // console shell was never touched, so it answers and exits.
    crate::sessions::sleep_ms(2000).await;
    let _ = rt::send_buf(b().shell, NO_CAP, &Message::new(tag!("bytes")), b"echo console shell still answers\rexit\r");
    Ok(())
}

/// A tally of checks, printed as they run under `name`.
struct Checks {
    name: &'static str,
    ok: u32,
    failed: u32,
}

impl Checks {
    fn new(name: &'static str) -> Checks {
        Checks { name, ok: 0, failed: 0 }
    }

    fn check(&mut self, good: bool, what: &str) {
        if good {
            self.ok += 1;
        } else {
            self.failed += 1;
        }
        println!("{}: {} {}", self.name, if good { "ok  " } else { "FAIL" }, what);
    }

    /// Print the result; then, if all passed, end the boot through the
    /// console shell (which nobody else touched).
    fn finish(&self) -> Result<(), &'static str> {
        if self.failed > 0 {
            println!("{}: {} of {} checks failed", self.name, self.failed, self.ok + self.failed);
            return Err("checks failed");
        }
        println!("{}: all {} checks passed", self.name, self.ok);
        let _ = rt::send_buf(b().shell, NO_CAP, &Message::new(tag!("bytes")), b"exit\r");
        Ok(())
    }
}

/// `demo=winrevoke` (step 5): two apps; the root actor revokes the
/// second one's display.
async fn winrevoke_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    let a = start_app("app A", COLOUR_A, 320, 200).await?;
    let bb = start_app("app B", COLOUR_B, 320, 200).await?;
    let (m, fb) = screen().await?;
    let mut c = Checks::new("winrevoke");
    c.check(fb.get(bb.x + 10, bb.y + 50) == COLOUR_B, "app B's window is on top before the revocation");
    c.check(revoke_display(bb.label).await.is_ok(), "the root actor revokes app B's display (caretaker, then label)");
    let gone = until(3000, || fb.get(bb.x + 10, bb.y + 50) == COLOUR_A).await;
    c.check(gone, "app B's window is gone and app A shows beneath");
    let stats = call(unsafe { COMP }, &Message::new(tag!("stats"))).await.map_err(|_| "#stats")?;
    c.check(stats.data[1] == 1, "the compositor has one window left");
    // B is still running: it answers, but can open no window.
    let again = rt::exec::call(bb.actor, &Message::new(tag!("open"))).await;
    c.check(matches!(again, Err(rt::exec::CallError::Refused(_))), "app B still answers, but cannot open a new window");
    // Not even with a capability minted straight to the compositor.
    let direct = rt::mint(unsafe { COMP }, 1 << 63 | bb.label, rights::SEND).map_err(|_| "mint")?;
    let r = rt::exec::call(direct, &rt::display::Request::Window { width: 8, height: 8, stride: 32, frames: 1, surface: NO_CAP, events: NO_CAP }.encode().message).await;
    let _ = rt::drop_cap(direct);
    c.check(matches!(r, Err(rt::exec::CallError::Refused(e)) if e == Error::Dead.code() as i64), "the compositor refuses the revoked label itself");
    c.check(fb.get(a.x + 10, a.y + 50) == COLOUR_A && fb.get(a.x + 30, a.y - TITLE_H + 1) == theme::FRAME_FOCUSED, "app A keeps its window and gets the focus");
    let _ = rt::drop_cap(m.framebuffer);
    c.finish()
}

/// Pixels of colour `c` on the screen, sampled every fourth pixel both
/// ways.
fn sampled(fb: &Canvas, c: u32) -> usize {
    sampled_every(fb, c, 4)
}

/// The same, every `step`th pixel: 2 for thin strokes such as text.
fn sampled_every(fb: &Canvas, c: u32, step: usize) -> usize {
    let mut n = 0;
    for y in (0..fb.height).step_by(step) {
        for x in (0..fb.width).step_by(step) {
            n += (fb.get(x, y) == c) as usize;
        }
    }
    n
}

/// `demo=winrestart` (step 5): two apps; the compositor faults; its
/// supervisor starts a new one, and the apps open their windows again.
async fn winrestart_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    let a = start_app("app A", COLOUR_A, 320, 200).await?;
    let bb = start_app("app B", COLOUR_B, 320, 200).await?;
    let (m, fb) = screen().await?;
    let mut c = Checks::new("winrestart");
    // A 320 x 200 window is 4,000 samples, and the one on top covers
    // most of the other (about 900 samples of it show). The apps may
    // reopen in either order.
    let shown = |fb: &Canvas| {
        let (a, b) = (sampled(fb, COLOUR_A), sampled(fb, COLOUR_B));
        a > 600 && b > 600 && a + b > 4500
    };
    c.check(shown(&fb), "both windows are on screen");
    // The compositor faults (as a bug in it would make it).
    let _ = rt::send(unsafe { COMP }, NO_CAP, &Message::new(tag!("crash")));
    let back = until(5000, || guisup().restarts(COMPOSITOR) == 1 && guisup().actor(COMPOSITOR) != NO_CAP).await;
    c.check(back, "the supervisor restarts the compositor");
    let (mut open, mut inputs) = (0, 0);
    for _ in 0..100 {
        (open, inputs) = match call(unsafe { COMP }, &Message::new(tag!("stats"))).await {
            Ok(s) => (s.data[1], s.data[4]),
            Err(_) => (0, 0),
        };
        if open == 2 {
            break;
        }
        crate::sessions::sleep_ms(50).await;
    }
    c.check(open == 2, "both apps open their windows again on the new compositor");
    c.check(inputs == b().inputs, "the input drivers are wired to the new compositor");
    c.check(until(3000, || shown(&fb)).await, "both windows are back on screen, drawn from the apps' own surfaces");
    c.check(sampled_every(&fb, theme::LABEL_TEXT, 2) > 10, "their title bars show the labels the root actor registered again");
    // The revoke capability still works on the new compositor.
    c.check(revoke_display(bb.label).await.is_ok(), "app B's display can still be revoked");
    let one = call(unsafe { COMP }, &Message::new(tag!("stats"))).await.map(|s| s.data[1]).unwrap_or(0);
    c.check(one == 1 && until(3000, || sampled(&fb, COLOUR_B) == 0).await, "revoking it closes app B's window on the new compositor");
    let _ = (rt::drop_cap(m.framebuffer), a.domain);
    c.finish()
}

/// `plugin`'s colour and `winapp`'s placeholder for a plugin that went.
const PLUGIN_GREEN: u32 = rgb(60, 200, 90);
const PLACEHOLDER: u32 = rgb(96, 96, 96);

/// `demo=embed` (step 5): an app embeds a plugin from another domain;
/// the plugin's domain is killed.
async fn embed_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    let host = start_app("host", COLOUR_A, 320, 200).await?;
    let (pdom, plugin) = load_program("plugin").await.map_err(|_| "load plugin")?;
    let (r, actor) = (Rect::new(40, 60, 160, 100), host.actor);
    grant(actor, tag!("spawn"), 0, [only(SPAWN, rights::SEND), NO_CAP]).map_err(|_| "spawn")?;
    let mut m = Message::with(tag!("plug"), [r.x as u64, r.y as u64, r.w as u64, r.h as u64]);
    m.caps = [only(plugin, rights::SEND), only(plugin, rights::SEND)];
    rt::send(actor, NO_CAP, &m).map_err(|_| "plug")?;
    let _ = rt::drop_cap(plugin);
    let (m, fb) = screen().await?;
    let (x, y) = (host.x + r.x, host.y + r.y);
    let mut c = Checks::new("embed");
    let shown = until(3000, || fb.get(x + 80, y + 60) == PLUGIN_GREEN).await;
    c.check(shown, "the plugin's pixels show in its rectangle of the app's window");
    c.check(fb.get(x, y + 50) == PLUGIN_GREEN && fb.get(x + r.w - 1, y + r.h - 1) == PLUGIN_GREEN, "they fill the rectangle to its edges");
    c.check(fb.get(x - 1, y + 50) == COLOUR_A && fb.get(x + r.w, y + 50) == COLOUR_A && fb.get(x + 50, y + r.h) == COLOUR_A, "and nothing outside it");
    // The plugin's domain dies (a crash, or its banker killing it).
    let _ = Spawn(SPAWN).kill(pdom).await;
    let placeholder = until(3000, || fb.get(x + 80, y + 60) == PLACEHOLDER).await;
    c.check(placeholder, "the app hears #down and draws a placeholder in the rectangle");
    c.check(fb.get(host.x + 10, host.y + 180) == COLOUR_A && fb.get(host.x + 300, host.y + 100) == COLOUR_A, "the rest of the app's window is untouched");
    let stats = call(unsafe { COMP }, &Message::new(tag!("stats"))).await.map_err(|_| "#stats")?;
    c.check(stats.data[1] == 1, "the app's window stays open");
    let _ = rt::drop_cap(m.framebuffer);
    c.finish()
}

/// `demo=drawlist` (remote windows, step 2): a `winapp` draws one test
/// scene into its surface and into a list window beside it (`#scene`);
/// the root actor compares the two on the framebuffer pixel by pixel.
async fn drawlist_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    const W: i32 = 320;
    const H: i32 = 200;
    let a = start_app("lists", COLOUR_A, W as u32, H as u32).await?;
    let t0 = rt::time();
    let r = call(a.actor, &Message::new(tag!("scene"))).await.map_err(|_| "#scene")?;
    let us = (rt::time() - t0) * 1_000_000 / b().timebase.max(1);
    if r.tag != tag!("scene") {
        return Err("winapp could not draw the scene");
    }
    let (lx, ly, bytes, checks) = (r.data[0] as i32, r.data[1] as i32, r.data[2], r.data[3]);
    // The app's limit check opened a second list window and dropped it:
    // wait for it to close (it may cover part of the first).
    for _ in 0..100 {
        let stats = call(unsafe { COMP }, &Message::new(tag!("stats"))).await.map_err(|_| "#stats")?;
        if stats.data[1] == 2 {
            break;
        }
        crate::sessions::sleep_ms(20).await;
    }
    // Its close damaged the screen: read it only once the compositor has
    // redrawn and flushed everything (it draws into the framebuffer we
    // read, a band at a time).
    call(unsafe { COMP }, &Message::new(tag!("sync"))).await.map_err(|_| "#sync")?;
    let (m, fb) = screen().await?;
    let mut c = Checks::new("drawlist");
    c.check(lx >= a.x + W && (ly - a.y).abs() < H, "the list window opens beside the surface window");
    let (mut same, mut colours) = (0, [0u32; 16]);
    let mut ncol = 0;
    for y in 0..H {
        for x in 0..W {
            let p = fb.get(a.x + x, a.y + y);
            let q = fb.get(lx + x, ly + y);
            same += (p == q) as i32;
            if p != q && (y * W + x + 1 - same) <= 4 {
                println!("drawlist: differs at {},{}: {:06x} vs {:06x}", x, y, p, q);
            }
            if ncol < colours.len() && !colours[..ncol].contains(&p) {
                colours[ncol] = p;
                ncol += 1;
            }
        }
    }
    c.check(ncol >= 12, "the scene is drawn (many colours: shapes, antialiased edges, text)");
    c.check(same == W * H, "the list window shows the surface's pixels, every one");
    if same != W * H {
        println!("drawlist: {} of {} pixels differ", W * H - same, W * H);
    }
    c.check(checks & 1 != 0, "a malformed draw list is refused");
    c.check(checks & 2 != 0, "#draw to a surface window is refused");
    c.check(checks & 4 != 0, "a label's third list window is refused (two at most)");
    c.check(bytes > 0 && bytes < 2048, "the scene's commands fit in one #draw");
    let _ = rt::drop_cap(m.framebuffer);
    println!("drawlist: the scene took {} bytes of commands; the app's #scene took {} us", bytes, us);
    if c.failed == 0 {
        println!("drawlist: the list window shows the surface's pixels ({} x {})", W, H);
    }
    c.finish()
}

/// `demo=rwindow` (remote windows, step 5), on alpha, linked to beta: a
/// terminal; the host types `beta:run clock &` into it, checks the
/// clock's window, closes it, runs it again and kills beta. The root
/// actor follows the windows through the compositor's `#stats`: the
/// clock's window opens, closes with its close box, opens again, and
/// closes when the link is lost.
async fn rwindow_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    let t = start_terminal().await?;
    println!("rwindow: ready");
    let windows = || async { call(unsafe { COMP }, &Message::new(tag!("stats"))).await.map(|s| s.data[1]).unwrap_or(0) };
    let mut c = Checks::new("rwindow");
    let steps: [(u64, &str); 8] = [
        (2, "beta:run clock & opens the clock's window here"),
        (1, "its close box closes it (the clock on beta exits)"),
        (2, "beta:run term & opens beta's terminal here"),
        (1, "its close box closes it (the terminal on beta exits)"),
        (2, "beta:run monitor & opens beta's system monitor here"),
        (1, "its close box closes it (the monitor on beta exits)"),
        (2, "beta:run clock & opens it again"),
        (1, "losing the link closes it"),
    ];
    for (want, what) in steps {
        let mut n = 0;
        for _ in 0..900 {
            n = windows().await;
            if n == want {
                break;
            }
            crate::sessions::sleep_ms(100).await;
        }
        c.check(n == want, what);
    }
    // A static buffer keeps the task small enough for root's executor.
    static mut TEXT: [u8; 2048] = [0; 2048];
    let text = unsafe { &mut *core::ptr::addr_of_mut!(TEXT) };
    let (len, _) = screen_text(t.actor, text).await.ok_or("#screen")?;
    let said = core::str::from_utf8(&text[..len]).unwrap_or("");
    c.check(said.contains("run: clock exited with code 0"), "the terminal's shell says the clock exited with code 0");
    c.check(said.contains("run: term exited with code 0"), "and that beta's terminal exited with code 0");
    c.check(said.contains("run: monitor exited with code 0"), "and that beta's monitor exited with code 0");
    if c.failed > 0 {
        return c.finish();
    }
    println!("rwindow: all {} checks passed", c.ok);
    // Leave the host time for its last screendump before the boot ends.
    crate::sessions::sleep_ms(2000).await;
    let _ = rt::send_buf(b().shell, NO_CAP, &Message::new(tag!("bytes")), b"exit\r");
    Ok(())
}

/// `demo=clock` (the clock app): a terminal; the host types `run clock &`
/// into it, checks the clock's face, hands and readout on two
/// screendumps a second apart, and clicks the clock's close box. The root
/// actor follows through the compositor's `#stats` and the terminal's
/// `#screen`, then has the console shell (no display) try `run clock`.
async fn clock_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    let t = start_terminal().await?;
    println!("clock: ready");
    let windows = || async { call(unsafe { COMP }, &Message::new(tag!("stats"))).await.map(|s| s.data[1]).unwrap_or(0) };
    let mut c = Checks::new("clock");
    // The host runs the clock and closes it, twice.
    for round in ["", " again"] {
        let mut n = 0;
        for _ in 0..600 {
            n = windows().await;
            if n == 2 {
                break;
            }
            crate::sessions::sleep_ms(100).await;
        }
        c.check(n == 2, if round.is_empty() { "run clock & in the terminal opens a second window" } else { "run clock lists & opens it again, in a list window" });
        for _ in 0..600 {
            n = windows().await;
            if n == 1 {
                break;
            }
            crate::sessions::sleep_ms(100).await;
        }
        c.check(n == 1, if round.is_empty() { "its close box closes it (the app exits)" } else { "and closes it again" });
    }
    // A static buffer keeps the task small enough for root's executor.
    static mut TEXT: [u8; 2048] = [0; 2048];
    let text = unsafe { &mut *core::ptr::addr_of_mut!(TEXT) };
    let mut said = false;
    for _ in 0..50 {
        let (len, _) = screen_text(t.actor, text).await.ok_or("#screen")?;
        said = core::str::from_utf8(&text[..len]).unwrap_or("").contains("run: clock exited with code 0");
        if said {
            break;
        }
        crate::sessions::sleep_ms(100).await;
    }
    c.check(said, "the terminal's shell says the clock exited with code 0, and kept its prompt meanwhile");
    c.check(crate::wall::epoch_ns() > 1_700_000_000_000_000_000, "the wall clock comes from the real-time clock");
    if c.failed > 0 {
        return c.finish();
    }
    println!("clock: all {} checks passed", c.ok);
    // Leave the host time for its last screendump before the boot ends.
    crate::sessions::sleep_ms(2000).await;
    // The console shell has no display: the clock says so and exits 1.
    let _ = rt::send_buf(b().shell, NO_CAP, &Message::new(tag!("bytes")), b"run clock\rexit\r");
    Ok(())
}

/// `demo=ui` (the GUI toolkit): a terminal; the host types `run gallery
/// &` into it, works every widget of the gallery and quits it, then runs
/// `run gallery lists &` and closes that with its close box. The root
/// actor follows the windows through the compositor's `#stats` and the
/// terminal's `#screen`, then has the console shell (no display) try
/// `run gallery`.
async fn ui_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    let t = start_terminal().await?;
    println!("ui: ready");
    let windows = || async { call(unsafe { COMP }, &Message::new(tag!("stats"))).await.map(|s| s.data[1]).unwrap_or(0) };
    let mut c = Checks::new("ui");
    for round in ["", " again"] {
        let mut n = 0;
        for _ in 0..900 {
            n = windows().await;
            if n == 2 {
                break;
            }
            crate::sessions::sleep_ms(100).await;
        }
        c.check(n == 2, if round.is_empty() { "run gallery & in the terminal opens a second window" } else { "run gallery lists & opens it again, in a list window" });
        for _ in 0..1200 {
            n = windows().await;
            if n == 1 {
                break;
            }
            crate::sessions::sleep_ms(100).await;
        }
        c.check(n == 1, if round.is_empty() { "its Quit button closes it (the app exits)" } else { "and its close box closes it again" });
    }
    // A static buffer keeps the task small enough for root's executor.
    static mut TEXT: [u8; 2048] = [0; 2048];
    let text = unsafe { &mut *core::ptr::addr_of_mut!(TEXT) };
    let mut said = false;
    for _ in 0..50 {
        let (len, _) = screen_text(t.actor, text).await.ok_or("#screen")?;
        said = core::str::from_utf8(&text[..len]).unwrap_or("").matches("run: gallery exited with code 0").count() == 2;
        if said {
            break;
        }
        crate::sessions::sleep_ms(100).await;
    }
    c.check(said, "the terminal's shell says the gallery exited with code 0, twice");
    // A third time, as a list window, whose layers live in the compositor:
    // the compositor faults under it, and the toolkit opens the window
    // again and draws it anew from its widget tree.
    let mut n = 0;
    for _ in 0..900 {
        n = windows().await;
        if n == 2 {
            break;
        }
        crate::sessions::sleep_ms(100).await;
    }
    c.check(n == 2, "run gallery lists & opens it a third time");
    // Time for the host to type a name into it.
    crate::sessions::sleep_ms(5000).await;
    let _ = rt::send(unsafe { COMP }, NO_CAP, &Message::new(tag!("crash")));
    let back = until(5000, || guisup().restarts(COMPOSITOR) == 1 && guisup().actor(COMPOSITOR) != NO_CAP).await;
    c.check(back, "the compositor faults and its supervisor restarts it");
    for _ in 0..100 {
        n = windows().await;
        if n == 2 {
            break;
        }
        crate::sessions::sleep_ms(50).await;
    }
    c.check(n == 2, "the terminal and the gallery open their windows again");
    let (m, fb) = screen().await?;
    // The toolkit's window colour (`ui::theme::WINDOW`) fills most of the
    // gallery (about 6,700 samples are the window), but the terminal may
    // now cover much of it.
    let drawn = until(5000, || sampled(&fb, rgb(44, 48, 58)) > 300).await;
    c.check(drawn, "the gallery draws its list window again from its widget tree");
    let _ = rt::drop_cap(m.framebuffer);
    if c.failed > 0 {
        return c.finish();
    }
    println!("ui: all {} checks passed", c.ok);
    // Leave the host time for its last screendump before the boot ends.
    crate::sessions::sleep_ms(2000).await;
    // The console shell has no display: the gallery says so and exits 1.
    let _ = rt::send_buf(b().shell, NO_CAP, &Message::new(tag!("bytes")), b"run gallery\rexit\r");
    Ok(())
}

/// `demo=monitor` (the system monitor): a terminal; the host types `run
/// monitor check &` into it, and once the window is open the root actor
/// runs `burn 8 quiet` from the console shell; the host reads the monitor's
/// harts and domains off the screen, closes it, runs it again as `run
/// monitor lists &` and closes that. The root actor follows the windows
/// through the compositor's `#stats`, and at the end has the console
/// shell (no display) try `run monitor`.
async fn monitor_test() -> Result<(), &'static str> {
    if unsafe { COMP } == NO_CAP {
        return Err("no compositor (is there a virtio-gpu device?)");
    }
    let _t = start_terminal().await?;
    println!("monitor: ready");
    let windows = || async { call(unsafe { COMP }, &Message::new(tag!("stats"))).await.map(|s| s.data[1]).unwrap_or(0) };
    let mut c = Checks::new("monitor");
    for round in ["", " again"] {
        let mut n = 0;
        for _ in 0..900 {
            n = windows().await;
            if n == 2 {
                break;
            }
            crate::sessions::sleep_ms(100).await;
        }
        c.check(n == 2, if round.is_empty() { "run monitor check & in the terminal opens a second window" } else { "run monitor lists & opens it again, in a list window" });
        if round.is_empty() {
            // Something busy for the monitor to show for a few seconds:
            // burn, quiet, from the console shell. Only once the monitor is
            // open: while a hog runs, at -smp 4 the host's typing sometimes
            // reaches the terminal very late.
            let _ = rt::send_buf(b().shell, NO_CAP, &Message::new(tag!("bytes")), b"run burn 8 quiet &\r");
        }
        for _ in 0..900 {
            n = windows().await;
            if n == 1 {
                break;
            }
            crate::sessions::sleep_ms(100).await;
        }
        c.check(n == 1, if round.is_empty() { "its close box closes it (the app exits)" } else { "and closes it again" });
    }
    if c.failed > 0 {
        return c.finish();
    }
    println!("monitor: all {} checks passed", c.ok);
    crate::sessions::sleep_ms(2000).await;
    // The console shell has no display: the monitor says so and exits 1.
    let _ = rt::send_buf(b().shell, NO_CAP, &Message::new(tag!("bytes")), b"run monitor\rexit\r");
    Ok(())
}
