//! Root's side of user sessions: a per-session root capability that lets a
//! shell's `#run` use the session's filesystem namespace, without changing
//! the two-capability `#run` message.

use rt::abi::{rights, tag, CapSlot, Delivery, Error, Message, NO_CAP};

use crate::boot::{b, CLIENT, MAX_USER_SESSIONS, ROOT_SERVER, SELF};

/// The badge prefix of a root capability handed to a user session's shell:
/// `SESSION_BASE | admin << 4 | sid`.
pub const SESSION_BASE: u64 = CLIENT | 0x400;
pub const SESSION_ADMIN: u64 = 0x10;
const SESSION_MASK: u64 = !0x1f;

pub fn is_session_badge(badge: u64) -> bool {
    badge & SESSION_MASK == SESSION_BASE
}

pub fn session_sid(badge: u64) -> Option<usize> {
    is_session_badge(badge).then_some((badge & 0x7) as usize)
}

pub fn session_admin(badge: u64) -> bool {
    is_session_badge(badge) && badge & SESSION_ADMIN != 0
}

/// The namespace capability of the session named by `badge`, if any.
pub fn session_fs(badge: u64) -> Option<CapSlot> {
    let sid = session_sid(badge)?;
    let c = b().session_fs.get(sid).copied().unwrap_or(NO_CAP);
    (c != NO_CAP).then_some(c)
}

fn fail(reply: CapSlot, e: Error) {
    if reply != NO_CAP {
        let _ = rt::send(reply, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
    }
}

/// `#newsession(admin)` from the SSH server: caps[0] is the session's
/// namespace capability. Root keeps it and answers `#session(sid)` with a
/// root capability badged for that session. `#endsession(sid)` drops the
/// namespace capability again.
pub fn deliver(d: &Delivery) -> bool {
    if d.is_request() && d.tag == tag!("newsession") && d.badge == ROOT_SERVER {
        let admin = d.data[0] != 0;
        let Some(sid) = (0..MAX_USER_SESSIONS).find(|&i| b().session_fs[i] == NO_CAP) else {
            fail(d.reply, Error::Full);
            return true;
        };
        let Ok(ns) = rt::keep(d.caps[0]) else {
            fail(d.reply, Error::BadCap);
            return true;
        };
        b().session_fs[sid] = ns;
        let badge = SESSION_BASE | if admin { SESSION_ADMIN } else { 0 } | sid as u64;
        let Ok(cap) = rt::mint(SELF, badge, rights::SEND) else {
            let _ = rt::drop_cap(ns);
            b().session_fs[sid] = NO_CAP;
            fail(d.reply, Error::Full);
            return true;
        };
        let mut m = Message::with(tag!("session"), [sid as u64]);
        m.caps[0] = cap;
        if rt::send(d.reply, NO_CAP, &m).is_err() {
            let _ = rt::drop_cap(cap);
            let _ = rt::drop_cap(ns);
            b().session_fs[sid] = NO_CAP;
        }
        return true;
    }
    if d.is_request() && d.tag == tag!("endsession") && d.badge == ROOT_SERVER {
        let sid = d.data[0] as usize;
        if sid < MAX_USER_SESSIONS && b().session_fs[sid] != NO_CAP {
            let c = core::mem::replace(&mut b().session_fs[sid], NO_CAP);
            let _ = rt::drop_cap(c);
        }
        if d.reply != NO_CAP {
            let _ = rt::send(d.reply, NO_CAP, &Message::new(tag!("ok")));
        }
        return true;
    }
    false
}
