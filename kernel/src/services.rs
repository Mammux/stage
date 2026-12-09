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
//! range of the MMIO cap in caps[1]; `#sync` just replies, to tell a sender
//! that everything it sent before has been done.
//!
//! Every request with a continuation gets `#ok`, the requested reply, or
//! `#error(code)`.

use abi::{prot, rights, tag, Error, Message};

use crate::actor::{self, Ctx, Envelope};
use crate::cap::{Cap, ReplyCap};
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
        let res = match env.msg.tag {
            t if t == tag!("domain") => match Domain::new() {
                Ok(dom) => Ok((Message::new(tag!("domain")), Some(Cap::Domain(dom)))),
                Err(_) => Err(Error::Full),
            },
            t if t == tag!("actor") => match env.caps[0].take() {
                Some(Cap::Domain(dom)) => {
                    let id = user::spawn(&dom, d[0] as usize, d[1] as usize);
                    let cap = Cap::Actor { id, rights: rights::SEND | rights::GRANT | rights::KILL, badge: 0 };
                    Ok((Message::new(tag!("actor")), Some(cap)))
                }
                _ => Err(Error::BadCap),
            },
            t if t == tag!("stop") => match env.caps[0] {
                Some(Cap::Actor { id, rights: r, .. }) if r & rights::KILL != 0 => {
                    actor::kill(id, abi::down::STOPPED);
                    ok()
                }
                _ => Err(Error::BadCap),
            },
            t if t == tag!("monitor") => match (&env.caps[0], reply) {
                (Some(Cap::Actor { id, .. }), Some(k)) => {
                    actor::monitor(*id, k);
                    return;
                }
                (_, k) => return answer(k, Err(Error::BadCap)),
            },
            _ => Err(Error::BadCap),
        };
        answer(reply, res);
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
            Some(Cap::Domain(dom)) => Some(dom.clone()),
            _ => None,
        };
        let va = d[0] as usize;
        let res = match (env.msg.tag, dom) {
            (t, _) if t == tag!("sync") => ok(),
            (t, Some(dom)) if t == tag!("alloc") => {
                let flags = page_flags(d[2]);
                if va % PAGE_SIZE != 0 || flags == 0 {
                    Err(Error::BadAddr)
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
            (t, Some(dom)) if t == tag!("map_mmio") => match env.caps[1] {
                Some(Cap::Mmio { base, len }) if va % PAGE_SIZE == 0 => (0..len.div_ceil(PAGE_SIZE))
                    .try_for_each(|i| dom.map_phys(va + i * PAGE_SIZE, base + i * PAGE_SIZE, PTE_R | PTE_W))
                    .map_err(|_| Error::BadAddr)
                    .and_then(|_| ok()),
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
