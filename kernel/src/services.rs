//! The spawn and memory actors (milestone 5c). Kernel-implemented, but
//! addressed like any other actor: user code holds capabilities to them.
//!
//! Spawn: `#domain` -> `#domain` + domain cap; `#actor(entry, state)` with a
//! domain cap -> `#actor` + actor cap (SEND, GRANT, KILL); `#stop` with an
//! actor cap that has KILL; `#monitor` with an actor cap: the continuation
//! gets `#down(reason)` when the actor dies.
//!
//! Memory: `#alloc(va, pages, prot)` maps zeroed pages into the domain of
//! caps[0]; `#load(va)` copies the message payload there (the user-space ELF
//! loader's way of filling segments); `#map_mmio(va)` maps the register
//! range of the MMIO cap in caps[1] and gives that capability back with
//! `#ok`; `#phys(va)` with a DMA cap in caps[1]
//! replies with the physical address behind `va` (for virtqueues and DMA
//! buffers); `#sync` just replies, to tell a sender
//! that everything it sent before has been done; `#stats` answers
//! `#stats(heap bytes in use, frames in use, frames, live buffers, bytes
//! of pooled envelope nodes)`.
//!
//! Banker (milestone 6): `#domain(cpu_ms, pages, kmem_bytes)` may carry a banker actor
//! cap in caps[0], and a parent domain capability with SPAWN in caps[1]:
//! destroying the parent destroys the new domain too (SSH design, step 1); the banker answers `#exhausted` with `#grant(ms)` or
//! `#kill` and the domain cap. `#actor` takes a mailbox bound in data[2].
//!
//! Domain capabilities carry rights (design review 2, change I): `#actor`
//! needs SPAWN, `#grant` and `#kill` need BANK, and every memory request
//! that names a domain needs MAP.
//!
//! Every request with a continuation gets `#ok`, the requested reply, or
//! `#error(code)`.
//!
//! The same layouts are written down as tables in
//! `user/protocols/src/domain.rs`, which user-space clients use; change
//! both together.

use abi::{prot, rights, tag, Error, Message};

use crate::actor::{self, Ctx, Envelope};
use crate::cap::{ActorCap, Cap, ReplyCap};
use crate::domain::Domain;
use crate::mem::paging::{PTE_R, PTE_W, PTE_X};
use crate::mem::PAGE_SIZE;
use crate::user;

fn answer(r: Option<ReplyCap>, res: Result<(Message, Option<Cap>), Error>) {
    let Some(r) = r else { return };
    match res {
        Ok((m, c)) => r.send(m, [c, None]),
        Err(e) => r.send(Message::with(tag!("error"), [e.code() as u64]), [None, None]),
    }
}

fn ok() -> Result<(Message, Option<Cap>), Error> {
    Ok((Message::new(tag!("ok")), None))
}

pub fn spawn_behaviour() -> impl FnMut(&mut Ctx, Envelope) + Send {
    |_cx: &mut Ctx, mut env: Envelope| {
        let reply = env.reply.take();
        let d = env.msg.data;
        // A badged capability (`abi::spawn::ACTORS`, a program's) may only
        // start, stop and watch actors.
        let actors_only = [tag!("actor"), tag!("stop"), tag!("monitor")];
        let res = match env.msg.tag {
            t if env.badge != 0 && !actors_only.contains(&t) => Err(Error::BadCap),
            t if t == tag!("domain") => match &env.caps[1] {
                // A parent domain needs SPAWN; anything else there is refused.
                Some(Cap::Domain(_, r)) if r & rights::SPAWN == 0 => Err(Error::BadCap),
                Some(c) if !matches!(c, Cap::Domain(..)) => Err(Error::BadCap),
                parent => match Domain::new() {
                    Ok(dom) => {
                        let adopted = match parent {
                            Some(Cap::Domain(p, _)) => p.adopt(&dom),
                            _ => Ok(()),
                        };
                        match adopted {
                            Ok(()) => {
                                budget(&dom, d[0], d[1], d[2], d[3], &env.caps[0]);
                                // Word 4: home hart + 1 (0 for none).
                                if d[4] != 0 {
                                    let h = (d[4] - 1) as usize % crate::sched::harts().len();
                                    dom.home.store(h as u32, core::sync::atomic::Ordering::Relaxed);
                                }
                                Ok((Message::new(tag!("domain")), Some(Cap::Domain(dom, rights::DOMAIN_ALL))))
                            }
                            Err(e) => Err(e),
                        }
                    }
                    Err(_) => Err(Error::Full),
                },
            },
            t if t == tag!("grant") => match &env.caps[0] {
                Some(Cap::Domain(dom, r)) if r & rights::BANK != 0 => {
                    dom.grant(crate::timer::ms_to_ticks(d[0]));
                    ok()
                }
                _ => Err(Error::BadCap),
            },
            t if t == tag!("suspend") => match &env.caps[0] {
                Some(Cap::Domain(dom, r)) if r & rights::BANK != 0 => {
                    dom.suspend_explicit();
                    ok()
                }
                _ => Err(Error::BadCap),
            },
            t if t == tag!("resume") => match &env.caps[0] {
                Some(Cap::Domain(dom, r)) if r & rights::BANK != 0 => {
                    dom.resume_explicit();
                    ok()
                }
                _ => Err(Error::BadCap),
            },
            t if t == tag!("context") => match &env.caps[0] {
                Some(Cap::Domain(dom, r)) if r & rights::BANK != 0 => {
                    dom.set_class(d[0]);
                    if d[1] != 0 {
                        dom.set_slice(d[1]);
                    }
                    ok()
                }
                _ => Err(Error::BadCap),
            },
            t if t == tag!("quiesce") => match &env.caps[0] {
                Some(Cap::Domain(dom, r)) if r & rights::BANK != 0 => {
                    dom.quiesce();
                    ok()
                }
                _ => Err(Error::BadCap),
            },
            // `#name` with a domain capability (MAP) and the name as
            // payload: what the system monitor calls the domain.
            t if t == tag!("name") => match &env.caps[0] {
                Some(Cap::Domain(dom, r)) if r & rights::MAP != 0 => {
                    dom.set_name(env.payload.as_deref().unwrap_or(&[]));
                    ok()
                }
                _ => Err(Error::BadCap),
            },
            // `#granted(bits)` with a domain capability (BANK): what the
            // root actor granted the program in it, for the system monitor.
            t if t == tag!("granted") => match &env.caps[0] {
                Some(Cap::Domain(dom, r)) if r & rights::BANK != 0 => {
                    dom.set_grants(d[0] as u32);
                    ok()
                }
                _ => Err(Error::BadCap),
            },
            t if t == tag!("quota") => match &env.caps[0] {
                Some(Cap::Domain(dom, r)) if r & rights::BANK != 0 => match d[0] {
                    abi::bank::CAPS => {
                        dom.set_cap_limit(d[1] as usize);
                        ok()
                    }
                    _ => Err(Error::BadCap),
                },
                _ => Err(Error::BadCap),
            },
            t if t == tag!("kill") => match &env.caps[0] {
                Some(Cap::Domain(dom, r)) if r & rights::BANK != 0 => {
                    dom.destroy();
                    ok()
                }
                _ => Err(Error::BadCap),
            },
            t if t == tag!("actor") => match env.caps[0].take() {
                Some(Cap::Domain(dom, r)) if r & rights::SPAWN != 0 => {
                    let bound = if d[2] == 0 { actor::MAILBOX_CAPACITY } else { d[2] as usize };
                    let Some(id) = user::try_spawn(&dom, d[0] as usize, d[1] as usize, bound) else {
                        return answer(reply, Err(if dom.dead.load(core::sync::atomic::Ordering::SeqCst) { Error::Dead } else { Error::Full }));
                    };
                    let cap = Cap::Actor(ActorCap::new(id, rights::SEND | rights::GRANT | rights::KILL, 0));
                    Ok((Message::new(tag!("actor")), Some(cap)))
                }
                _ => Err(Error::BadCap),
            },
            t if t == tag!("stop") => match &env.caps[0] {
                Some(Cap::Actor(a)) if a.rights() & rights::KILL != 0 => {
                    actor::kill(a.id(), abi::down::STOPPED);
                    ok()
                }
                _ => Err(Error::BadCap),
            },
            t if t == tag!("monitor") => match (&env.caps[0], reply) {
                (Some(Cap::Actor(a)), Some(k)) => {
                    actor::monitor(a.id(), k);
                    return;
                }
                (_, k) => return answer(k, Err(Error::BadCap)),
            },
            _ => Err(Error::BadCap),
        };
        answer(reply, res);
    }
}

/// Set a new domain's budgets: `cpu_ms` of CPU time and `pages` pages (0
/// means unlimited) and `kmem` bytes of kernel memory in flight (0 means
/// the default, `abi::bank::DEFAULT_KMEM`), with `banker` (an actor
/// capability) told when any runs out; and a handler slice of `slice_ms`
/// (0 means the boot default).
pub fn budget(dom: &Domain, cpu_ms: u64, pages: u64, kmem: u64, slice_ms: u64, banker: &Option<Cap>) {
    if slice_ms != 0 {
        dom.set_slice(slice_ms);
    }
    if kmem != 0 {
        dom.kmem_left.store(kmem.min(i64::MAX as u64) as i64, core::sync::atomic::Ordering::SeqCst);
        dom.kmem_quota.store(kmem.min(i64::MAX as u64) as i64, core::sync::atomic::Ordering::SeqCst);
    }
    if let Some(Cap::Actor(a)) = banker {
        *dom.banker.lock() = Some(actor::ActorRef::new(a.id()));
    }
    if cpu_ms != 0 {
        dom.cpu_left.store(crate::timer::ms_to_ticks(cpu_ms) as i64, core::sync::atomic::Ordering::SeqCst);
    }
    if pages != 0 {
        dom.pages_left.store(pages as i64, core::sync::atomic::Ordering::SeqCst);
    }
}

fn page_flags(p: u64) -> u64 {
    let mut f = 0;
    if p & prot::R != 0 {
        f |= PTE_R;
    }
    if p & prot::W != 0 {
        f |= PTE_R | PTE_W; // W without R is reserved in RISC-V
    }
    if p & prot::X != 0 {
        f |= PTE_X;
    }
    f
}

pub fn memory_behaviour() -> impl FnMut(&mut Ctx, Envelope) + Send {
    |_cx: &mut Ctx, mut env: Envelope| {
        let reply = env.reply.take();
        let d = env.msg.data;
        let dom = match &env.caps[0] {
            // Mapping anything into a domain needs the MAP right.
            Some(Cap::Domain(dom, r)) if r & rights::MAP != 0 && !dom.dead.load(core::sync::atomic::Ordering::SeqCst) => Some(dom.clone()),
            _ => None,
        };
        let va = d[0] as usize;
        // `#read(va, len)`: payload back in the reply (checkpointing).
        if env.msg.tag == tag!("read") {
            let Some(dom) = env.caps[0].take().and_then(|c| match c {
                Cap::Domain(dom, r) if r & rights::MAP != 0 => Some(dom),
                _ => None,
            }) else {
                return answer(reply, Err(Error::BadCap));
            };
            let len = (d[1] as usize).min(abi::PAYLOAD_MAX);
            let mut buf = [0u8; abi::PAYLOAD_MAX];
            match dom.read_user(va, &mut buf[..len]) {
                Ok(()) => {
                    if let Some(r) = reply {
                        let payload = buf[..len].to_vec().into_boxed_slice();
                        r.send_with(Message::new(tag!("data")), [None, None], None, Some(payload), None);
                    }
                }
                Err(e) => answer(reply, Err(e)),
            }
            return;
        }
        // Buffers (design review 2, change K).
        if env.msg.tag == tag!("share") {
            // `#share(rights)` with a buffer: it comes back with a second
            // capability to the same frames, with at most its rights.
            return match (env.caps[0].take(), reply) {
                (Some(Cap::Buf(b)), Some(r)) => match b.copy(d[0] as u8 & b.rights) {
                    Some(c) => r.send(Message::new(tag!("buf")), [Some(Cap::Buf(b)), Some(Cap::Buf(c))]),
                    None => r.send(Message::with(tag!("error"), [Error::BadCap.code() as u64]), [Some(Cap::Buf(b)), None]),
                },
                (_, r) => answer(r, Err(Error::BadCap)),
            };
        }
        if env.msg.tag == tag!("free") {
            // `#free` with a buffer: drop the capability; the frames go
            // back when the last one has gone.
            let res = match env.caps[0].take() {
                Some(Cap::Buf(_)) => ok(),
                _ => Err(Error::BadCap),
            };
            return answer(reply, res);
        }
        let res = match (env.msg.tag, dom) {
            (t, _) if t == tag!("sync") => ok(),
            // `#stats`: kernel heap bytes in use, frames in use, frames in
            // all, live buffers, bytes of envelope nodes in the per-hart
            // pools (to check that load leaves nothing behind).
            (t, _) if t == tag!("stats") => {
                let (used, frames) = crate::mem::frame::stats();
                let live = crate::buf::LIVE.load(core::sync::atomic::Ordering::Relaxed);
                // Envelope nodes stay in their hart's pool for reuse once
                // allocated; report them apart from the rest of the heap.
                let node = core::mem::size_of::<lockfree::mailbox::Node<crate::actor::Envelope>>();
                let pooled = crate::sched::pools().iter().map(|p| p.created() * node).sum::<usize>() as u64;
                let m = Message::with(tag!("stats"), [crate::mem::heap_used() as u64, used as u64, frames as u64, live, pooled]);
                Ok((m, None))
            }
            // Actor slots and domains in use (SSH design, step 8: logins
            // must leave both where they were).
            (t, _) if t == tag!("counts") => {
                let domains = crate::domain::LIVE.load(core::sync::atomic::Ordering::Relaxed);
                Ok((Message::with(tag!("counts"), [crate::actor::live() as u64, domains]), None))
            }
            (t, Some(dom)) if t == tag!("pages") => match dom.space.table.lock().next_user_page(d[0] as usize) {
                Some((va, flags)) => Ok((Message::with(tag!("page"), [va as u64, flags]), None)),
                None => Ok((Message::new(tag!("empty")), None)),
            },
            (t, Some(dom)) if t == tag!("bufstats") => Ok((
                Message::with(
                    tag!("bufstats"),
                    [
                        dom.buf_owned.load(core::sync::atomic::Ordering::Relaxed),
                        dom.buf_mapped.load(core::sync::atomic::Ordering::Relaxed),
                    ],
                ),
                None,
            )),
            (t, Some(dom)) if t == tag!("alloc_buf") => match crate::buf::Buffer::new(&dom, d[0] as usize) {
                Some(b) => {
                    let m = Message::with(tag!("buf"), [b.va as u64, b.pages() as u64]);
                    Ok((m, Some(Cap::Buf(crate::buf::BufCap::new(b, rights::WRITE)))))
                }
                None => Err(Error::Full),
            },
            // Grow each hart's handler stack to d[0] KiB (SSH design,
            // step 5: ML-KEM needs more than the default 16 KiB). Pages
            // count against the domain's budget like `#alloc`'s.
            (t, Some(dom)) if t == tag!("stack") => {
                let want = d[0] as usize * 1024;
                if want % PAGE_SIZE != 0 || want > abi::layout::STACK_MAX {
                    Err(Error::BadAddr)
                } else {
                    let more = want.saturating_sub(dom.stack_size()) / PAGE_SIZE;
                    if !dom.charge_pages((more * crate::sched::harts().len()) as u64) {
                        Err(Error::Full)
                    } else {
                        dom.grow_stack(want).map_err(|_| Error::Full).and_then(|_| ok())
                    }
                }
            }
            (t, Some(dom)) if t == tag!("alloc") => {
                let flags = page_flags(d[2]);
                if va % PAGE_SIZE != 0 || flags == 0 {
                    Err(Error::BadAddr)
                } else if !dom.charge_pages(d[1]) {
                    Err(Error::Full)
                } else {
                    (0..d[1] as usize)
                        .try_for_each(|i| dom.alloc_page(va + i * PAGE_SIZE, flags))
                        .map_err(|_| Error::BadAddr)
                        .and_then(|_| ok())
                }
            }
            (t, Some(dom)) if t == tag!("load") => {
                let data = env.payload.as_deref().unwrap_or(&[]);
                dom.write_user(va, data).and_then(|_| ok())
            }
            (t, Some(dom)) if t == tag!("phys") => match env.caps[1] {
                Some(Cap::Dma(_)) => match dom.space.table.lock().translate(va) {
                    Some((pa, _)) => Ok((Message::with(tag!("phys"), [pa as u64]), None)),
                    None => Err(Error::BadAddr),
                },
                _ => Err(Error::BadCap),
            },
            (t, Some(dom)) if t == tag!("map_mmio") => match env.caps[1] {
                Some(Cap::Mmio { base, len }) if va % PAGE_SIZE == 0 => (0..len.div_ceil(PAGE_SIZE))
                    .try_for_each(|i| dom.map_phys(va + i * PAGE_SIZE, base + i * PAGE_SIZE, PTE_R | PTE_W))
                    .map_err(|_| Error::BadAddr)
                    // The register capability comes back with `#ok`, so a
                    // supervisor can map the device again for a restarted
                    // driver (direction 11).
                    .map(|_| (Message::new(tag!("ok")), Some(Cap::Mmio { base, len }))),
                _ => Err(Error::BadCap),
            },
            _ => Err(Error::BadCap),
        };
        if let Err(e) = &res {
            if reply.is_none() {
                crate::kprintln!("memory: request {:#x} failed: {:?}", env.msg.tag, e);
            }
        }
        answer(reply, res);
    }
}
