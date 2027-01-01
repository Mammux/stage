//! The users service (`user/users`): accounts, session namespaces, and
//! delegated home directories across links.
//!
//! Root starts it with named capabilities: `names` (a name-server lookup),
//! `fs` (the disk, writable), `spawn` and its own `domain`. It reads
//! `accounts` (`NAME ROLE 64-hex-public-key`), then serves:
//!
//! - `#keys(principal)` for the SSH server: local accounts come from the
//!   table; `name@peer` is looked up through `users@peer` in the name
//!   server (the linked instance's offered users capability).
//! - `#open(principal)`: creates a namespace actor and returns its session
//!   id and namespace capability. Local accounts get `home/NAME` (persistent)
//!   as `/home`; a remote principal gets a delegated home when its home
//!   instance allows it, otherwise a transient local `/home` directory for
//!   the session. Every session gets `/system` (read-only disk), `/data`,
//!   `/tmp` and `/www` (read-only).
//! - `#delegate(peer)` and `#undelegate(peer)` from a local session's
//!   badged users capability. The home capability is placed behind a
//!   caretaker, so revoking a delegation cuts off every peer copy at once.
//! - `#home(name)` from a linked peer's badged capability: returns a copy
//!   of the caretaker's forward capability when that peer has a delegation.
//! - `#end(sid)`: stops the namespace actor, drops its mounts and removes
//!   its transient scratch tree.
//!
//! Namespace actors speak the file-system protocol; their root routes each
//! path's first component to a mount. File opens are translated so `#read`
//! can route by the mount id in the high 32 bits of the file index.

#![no_std]
#![no_main]

use rt::abi::{kind, rights, tag, CapSlot, Delivery, Error, Message, NO_CAP, PAYLOAD_MAX, REPLY_NEW};
use rt::caretaker::Caretaker;
use rt::domain::SpawnRequest;
use rt::exec::{ask_buf, Executor};
use rt::fs::{Fs, FsError};
use rt::names::Names;
use rt::println;
use rt::protocols::users::{self, Request as UReq, Response as UResp};

const MAX_ACCOUNTS: usize = 8;
const MAX_KEYS: usize = users::MAX_KEYS;
const MAX_NS: usize = 8;
const MAX_MOUNTS: usize = 8;
const MAX_PENDING: usize = 2;
const MAX_DELEGATIONS: usize = 8;
const MAX_JOBS: usize = 8;
const NAME_MAX: usize = 16;
const PATH_BUF: usize = 64;

#[derive(Clone, Copy)]
struct Account {
    used: bool,
    name: [u8; NAME_MAX],
    len: u8,
    role: u8,
    keys: [[u8; 32]; MAX_KEYS],
    nkeys: u8,
}
const NO_ACCOUNT: Account = Account { used: false, name: [0; NAME_MAX], len: 0, role: 0, keys: [[0; 32]; MAX_KEYS], nkeys: 0 };

#[derive(Clone, Copy)]
struct Session {
    used: bool,
    actor: CapSlot,
    scratch_used: bool,
    scratch: [u8; 32],
    scratch_len: u8,
}
const NO_SESSION: Session = Session { used: false, actor: NO_CAP, scratch_used: false, scratch: [0; 32], scratch_len: 0 };

#[derive(Clone, Copy)]
struct Delegation {
    used: bool,
    account: u8,
    peer: [u8; NAME_MAX],
    peer_len: u8,
    peer_tag: u64,
    forward: CapSlot,
    revoke: CapSlot,
}
const NO_DELEGATION: Delegation = Delegation { used: false, account: 255, peer: [0; NAME_MAX], peer_len: 0, peer_tag: 0, forward: NO_CAP, revoke: NO_CAP };

#[derive(Clone, Copy)]
struct Mount {
    used: bool,
    name: [u8; 12],
    len: u8,
    fs: CapSlot,
    writable: bool,
    hide_private: bool,
}
const NO_MOUNT: Mount = Mount { used: false, name: [0; 12], len: 0, fs: NO_CAP, writable: false, hide_private: false };

#[derive(Clone, Copy)]
struct PendingOpen {
    badge: u64,
    client: CapSlot,
    mount: u8,
}
const NO_PENDING: PendingOpen = PendingOpen { badge: 0, client: NO_CAP, mount: 0 };

#[derive(Clone, Copy)]
struct Namespace {
    used: bool,
    mounts: [Mount; MAX_MOUNTS],
    nmounts: usize,
    pending: [PendingOpen; MAX_PENDING],
}
const NO_NS: Namespace = Namespace { used: false, mounts: [NO_MOUNT; MAX_MOUNTS], nmounts: 0, pending: [NO_PENDING; MAX_PENDING] };

const JOB_LOAD: u8 = 1;
const JOB_KEYS_REMOTE: u8 = 2;
const JOB_OPEN: u8 = 3;
const JOB_END: u8 = 4;
const JOB_DELEGATE: u8 = 5;
const JOB_UNDELEGATE: u8 = 6;

#[derive(Clone, Copy)]
struct Job {
    used: bool,
    kind: u8,
    reply: CapSlot,
    a: u64,
    b: u64,
    len: usize,
    buf: [u8; users::PRINCIPAL_MAX],
}
const NO_JOB: Job = Job { used: false, kind: 0, reply: NO_CAP, a: 0, b: 0, len: 0, buf: [0; users::PRINCIPAL_MAX] };

struct Users {
    names: CapSlot,
    fs: CapSlot,
    sysfs: CapSlot,
    spawn: CapSlot,
    domain: CapSlot,
    accounts: [Account; MAX_ACCOUNTS],
    naccounts: usize,
    sessions: [Session; MAX_NS],
    delegations: [Delegation; MAX_DELEGATIONS],
    jobs: [Job; MAX_JOBS],
    started: bool,
    exec: Executor<MAX_JOBS, 1024>,
}

static mut USERS: Users = Users {
    names: NO_CAP,
    fs: NO_CAP,
    sysfs: NO_CAP,
    spawn: NO_CAP,
    domain: NO_CAP,
    accounts: [NO_ACCOUNT; MAX_ACCOUNTS],
    naccounts: 0,
    sessions: [NO_SESSION; MAX_NS],
    delegations: [NO_DELEGATION; MAX_DELEGATIONS],
    jobs: [NO_JOB; MAX_JOBS],
    started: false,
    exec: Executor::new(),
};

static mut NSS: [Namespace; MAX_NS] = [NO_NS; MAX_NS];
static mut NS_NAMES: Names<12> = Names::new();
static mut ACCT_TEXT: [u8; 2048] = [0; 2048];
static mut DELEG_CARE: [Caretaker; MAX_DELEGATIONS] = [const { Caretaker::new() }; MAX_DELEGATIONS];

fn users() -> &'static mut Users {
    unsafe { &mut *core::ptr::addr_of_mut!(USERS) }
}

fn names() -> &'static mut Names<12> {
    unsafe { &mut *core::ptr::addr_of_mut!(NS_NAMES) }
}

fn cap(name: u64) -> CapSlot {
    names().get(name)
}

fn ns_at(i: usize) -> &'static mut Namespace {
    unsafe { &mut (*core::ptr::addr_of_mut!(NSS))[i] }
}

fn fail(reply: CapSlot, e: Error) {
    if reply != NO_CAP {
        let _ = rt::send(reply, NO_CAP, &Message::with(tag!("error"), [e.code() as u64]));
    }
}

fn ok(reply: CapSlot) {
    if reply != NO_CAP {
        let _ = rt::respond(reply, UResp::Ok);
    }
}

fn fs_err(_: FsError) -> Error {
    Error::BadCap
}

/// Start an async job; `reply` must already be kept.
fn start_job(kind: u8, reply: CapSlot, a: u64, b: u64, data: &[u8]) {
    let u = users();
    let Some(i) = u.jobs.iter().position(|j| !j.used) else {
        fail(reply, Error::Full);
        return;
    };
    let n = data.len().min(users::PRINCIPAL_MAX);
    let mut j = NO_JOB;
    j.used = true;
    j.kind = kind;
    j.reply = reply;
    j.a = a;
    j.b = b;
    j.len = n;
    j.buf[..n].copy_from_slice(&data[..n]);
    u.jobs[i] = j;
    if u.exec.spawn(run_job(i)).is_err() {
        u.jobs[i] = NO_JOB;
        fail(reply, Error::Full);
    }
}

async fn run_job(i: usize) {
    let j = users().jobs[i];
    match j.kind {
        JOB_LOAD => job_load().await,
        JOB_KEYS_REMOTE => job_keys_remote(j).await,
        JOB_OPEN => job_open(j).await,
        JOB_END => job_end(j).await,
        JOB_DELEGATE => job_delegate(j).await,
        JOB_UNDELEGATE => job_undelegate(j).await,
        _ => {}
    }
    users().jobs[i].used = false;
}

fn find_account(name: &[u8]) -> Option<usize> {
    let u = users();
    u.accounts.iter().position(|a| a.used && &a.name[..a.len as usize] == name)
}

fn find_delegation(account: usize, peer: &[u8]) -> Option<usize> {
    let u = users();
    u.delegations.iter().position(|d| d.used && d.account as usize == account && &d.peer[..d.peer_len as usize] == peer)
}

fn push_bytes(buf: &mut [u8], len: &mut usize, b: &[u8]) -> bool {
    if *len + b.len() > buf.len() {
        return false;
    }
    buf[*len..*len + b.len()].copy_from_slice(b);
    *len += b.len();
    true
}

fn push_u64(buf: &mut [u8], len: &mut usize, mut v: u64) -> bool {
    let mut d = [0u8; 20];
    let mut n = 0;
    loop {
        d[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if *len + n > buf.len() {
        return false;
    }
    for k in 0..n {
        buf[*len + k] = d[n - 1 - k];
    }
    *len += n;
    true
}

async fn mkdir_exists(fs: Fs, path: &[u8]) -> Result<(), Error> {
    match fs.mkdir(path).await {
        Ok(()) | Err(FsError::Exists) => Ok(()),
        Err(e) => Err(fs_err(e)),
    }
}

/// Make `home`, `home/NAME`, `home/NAME/data` for account index `idx`.
async fn ensure_home(idx: usize) -> Result<(), Error> {
    let u = users();
    let a = u.accounts[idx];
    let fs = Fs(u.fs);
    let mut path = [0u8; PATH_BUF];
    let mut n = 0;
    push_bytes(&mut path, &mut n, b"home");
    mkdir_exists(fs, &path[..n]).await?;
    push_bytes(&mut path, &mut n, b"/");
    push_bytes(&mut path, &mut n, &a.name[..a.len as usize]);
    mkdir_exists(fs, &path[..n]).await?;
    push_bytes(&mut path, &mut n, b"/data");
    mkdir_exists(fs, &path[..n]).await?;
    Ok(())
}

fn home_path(idx: usize, out: &mut [u8; PATH_BUF]) -> usize {
    let u = users();
    let a = u.accounts[idx];
    let mut n = 0;
    push_bytes(out, &mut n, b"home/");
    push_bytes(out, &mut n, &a.name[..a.len as usize]);
    n
}

fn data_path(idx: usize, out: &mut [u8; PATH_BUF]) -> usize {
    let mut n = home_path(idx, out);
    push_bytes(out, &mut n, b"/data");
    n
}

async fn job_load() {
    let u = users();
    let k = u.jobs.iter().find(|j| j.used && j.kind == JOB_LOAD).map_or(NO_CAP, |j| j.reply);
    let fs = Fs(u.fs);
    let text = unsafe { &mut *core::ptr::addr_of_mut!(ACCT_TEXT) };
    let mut naccounts = 0usize;
    let mut words = [NO_ACCOUNT; MAX_ACCOUNTS];
    if fs.0 != NO_CAP {
        if let Ok(file) = fs.open(b"accounts").await {
            let len = (file.size as usize).min(text.len());
            let mut off = 0;
            while off < len {
                match fs.read(file, off as u64, &mut text[off..len]).await {
                    Ok(n) if n > 0 => off += n,
                    _ => break,
                }
            }
            for line in text[..off].split(|&b| b == b'\n') {
                let line = if line.last() == Some(&b'\r') { &line[..line.len() - 1] } else { line };
                let mut it = line.split(|&b| b == b' ' || b == b'\t').filter(|w| !w.is_empty());
                let Some(name) = it.next() else { continue };
                if name.is_empty()
                    || name[0] == b'#'
                    || naccounts == MAX_ACCOUNTS
                    || name.len() > NAME_MAX
                    || !rt::abi::disk::valid_name(name)
                    || name.contains(&b'@')
                    || words[..naccounts].iter().any(|a| a.used && &a.name[..a.len as usize] == name)
                {
                    continue;
                }
                let (Some(role), Some(hex)) = (it.next(), it.next()) else { continue };
                if hex.len() != 64 {
                    continue;
                }
                let mut key = [0u8; 32];
                let mut good = true;
                for (i, pair) in hex.chunks_exact(2).enumerate() {
                    let hi = match pair[0] {
                        b'0'..=b'9' => pair[0] - b'0',
                        b'a'..=b'f' => pair[0] - b'a' + 10,
                        b'A'..=b'F' => pair[0] - b'A' + 10,
                        _ => {
                            good = false;
                            break;
                        }
                    };
                    let lo = match pair[1] {
                        b'0'..=b'9' => pair[1] - b'0',
                        b'a'..=b'f' => pair[1] - b'a' + 10,
                        b'A'..=b'F' => pair[1] - b'A' + 10,
                        _ => {
                            good = false;
                            break;
                        }
                    };
                    key[i] = hi << 4 | lo;
                }
                if !good {
                    continue;
                }
                let mut a = NO_ACCOUNT;
                a.used = true;
                a.name[..name.len()].copy_from_slice(name);
                a.len = name.len() as u8;
                a.role = if role == b"admin" { 1 } else { 0 };
                a.keys[0] = key;
                a.nkeys = 1;
                words[naccounts] = a;
                naccounts += 1;
            }
        }
    }
    let u = users();
    u.accounts = words;
    u.naccounts = naccounts;
    println!("users: {} account(s)", naccounts);
    ok(k);
}

fn reply_keys_local(reply: CapSlot, idx: usize) {
    let u = users();
    let a = u.accounts[idx];
    let n = a.nkeys as usize;
    let mut keys = [0u8; MAX_KEYS * 32];
    for i in 0..n {
        keys[i * 32..(i + 1) * 32].copy_from_slice(&a.keys[i]);
    }
    let m = UResp::Keys { role: a.role as u64, count: n as u64 }.encode().message;
    let _ = rt::send_buf(reply, NO_CAP, &m, &keys[..n * 32]);
}

fn label_users<'a>(peer: &[u8], out: &'a mut [u8; 24]) -> Option<&'a str> {
    let mut n = 0;
    push_bytes(out, &mut n, b"users@");
    push_bytes(out, &mut n, peer);
    core::str::from_utf8(&out[..n]).ok()
}

async fn job_keys_remote(j: Job) {
    let principal = &j.buf[..j.len];
    let Some(at) = principal.iter().position(|&b| b == b'@') else {
        return fail(j.reply, Error::BadCap);
    };
    let (name, peer) = (&principal[..at], &principal[at + 1..]);
    if name.is_empty() || peer.is_empty() || peer.len() > 16 {
        return fail(j.reply, Error::BadCap);
    }
    let mut label = [0u8; 24];
    let Some(label) = label_users(peer, &mut label) else { return fail(j.reply, Error::BadCap) };
    let names = users().names;
    let Ok(cap) = rt::nameserver::lookup(names, rt::abi::tag_of(label), false).await else {
        return fail(j.reply, Error::BadCap);
    };
    let req = UReq::Keys { principal: name }.encode();
    let ans = ask_buf(cap, &req.message, req.payload);
    let mut keys = [0u8; MAX_KEYS * 32];
    let mut count = 0usize;
    let mut got = false;
    let mut err = Error::BadCap;
    if let Ok(a) = ans {
        let d = a.await;
        if d.kind == kind::REPLY && d.tag == tag!("keys") {
            count = (d.data[1] as usize).min(MAX_KEYS);
            d.with_payload(|p| {
                if p.len() == count * 32 {
                    keys[..p.len()].copy_from_slice(p);
                    got = true;
                }
            });
        } else if d.tag == tag!("error") {
            err = Error::from_code(d.data[0] as i64).unwrap_or(Error::BadCap);
        }
    }
    let _ = rt::drop_cap(cap);
    if !got {
        return fail(j.reply, err);
    }
    // A remote instance's admin account is just a delegated user locally.
    let m = UResp::Keys { role: 0, count: count as u64 }.encode().message;
    let _ = rt::send_buf(j.reply, NO_CAP, &m, &keys[..count * 32]);
}

/// Mount `cap` under `name` in namespace slot `idx`.
fn add_mount(idx: usize, name: &[u8], fs_cap: CapSlot, writable: bool, hide_private: bool) {
    let ns = ns_at(idx);
    if ns.nmounts >= MAX_MOUNTS || fs_cap == NO_CAP {
        if fs_cap != NO_CAP {
            let _ = rt::drop_cap(fs_cap);
        }
        return;
    }
    let mut m = NO_MOUNT;
    m.used = true;
    let n = name.len().min(12);
    m.name[..n].copy_from_slice(&name[..n]);
    m.len = n as u8;
    m.fs = fs_cap;
    m.writable = writable;
    m.hide_private = hide_private;
    ns.mounts[ns.nmounts] = m;
    ns.nmounts += 1;
}

fn clear_namespace(idx: usize) {
    let ns = ns_at(idx);
    for k in 0..MAX_MOUNTS {
        if ns.mounts[k].used && ns.mounts[k].fs != NO_CAP {
            let _ = rt::drop_cap(ns.mounts[k].fs);
        }
        ns.mounts[k] = NO_MOUNT;
    }
    ns.nmounts = 0;
    for p in ns.pending.iter_mut() {
        if p.client != NO_CAP {
            fail(p.client, Error::Dead);
        }
        *p = NO_PENDING;
    }
    *ns = NO_NS;
}

/// Stop the session's namespace actor, then drop its mounts and remove its
/// scratch tree.
async fn stop_session(idx: usize) {
    let s = users().sessions[idx];
    if s.actor != NO_CAP {
        let _ = rt::domain::Spawn(users().spawn).stop(s.actor).await;
        let _ = rt::drop_cap(s.actor);
    }
    clear_namespace(idx);
    users().sessions[idx] = NO_SESSION;
    if s.scratch_used {
        let fs = Fs(users().fs);
        let _ = fs.remove_all(&s.scratch[..s.scratch_len as usize]).await;
    }
}

fn reserve_session() -> Option<usize> {
    let u = users();
    for i in 0..MAX_NS {
        if !u.sessions[i].used && !ns_at(i).used {
            u.sessions[i].used = true;
            u.sessions[i].actor = NO_CAP;
            ns_at(i).used = true;
            return Some(i);
        }
    }
    None
}

async fn remote_home(peer: &[u8], name: &[u8]) -> Option<CapSlot> {
    let mut label = [0u8; 24];
    let label = label_users(peer, &mut label)?;
    let names = users().names;
    let cap = rt::nameserver::lookup(names, rt::abi::tag_of(label), false).await.ok()?;
    let req = UReq::Home { name }.encode();
    let ans = ask_buf(cap, &req.message, req.payload);
    let got = match ans {
        Ok(a) => {
            let d = a.await;
            if d.kind == kind::REPLY && d.tag == tag!("home") && d.caps[0] != NO_CAP {
                rt::keep(d.caps[0]).ok()
            } else {
                None
            }
        }
        Err(_) => None,
    };
    let _ = rt::drop_cap(cap);
    got
}

async fn job_open(j: Job) {
    let principal = &j.buf[..j.len];
    if principal.is_empty() {
        return fail(j.reply, Error::BadCap);
    }
    let (at, local) = match principal.iter().position(|&b| b == b'@') {
        Some(at) => (Some(at), &principal[..at]),
        None => (None, principal),
    };
    let peer = at.map(|i| &principal[i + 1..]);
    let account = if peer.is_none() {
        match find_account(local) {
            Some(i) => i,
            None => return fail(j.reply, Error::BadCap),
        }
    } else {
        255
    };
    let Some(idx) = reserve_session() else { return fail(j.reply, Error::Full) };
    let sid = idx + 1;
    let fs = Fs(users().fs);
    if fs.0 == NO_CAP {
        clear_namespace(idx);
        users().sessions[idx] = NO_SESSION;
        return fail(j.reply, Error::Dead);
    }
    // The transient scratch root `tmp/s<SID>`.
    let mut scratch = [0u8; 32];
    let mut sn = 0;
    push_bytes(&mut scratch, &mut sn, b"tmp/s");
    push_u64(&mut scratch, &mut sn, sid as u64);
    let scratch_str = scratch;
    {
        let mut top = [0u8; 8];
        let mut n = 0;
        push_bytes(&mut top, &mut n, b"tmp");
        if let Err(e) = mkdir_exists(fs, &top[..n]).await {
            clear_namespace(idx);
            users().sessions[idx] = NO_SESSION;
            return fail(j.reply, e);
        }
        if let Err(e) = mkdir_exists(fs, &scratch_str[..sn]).await {
            clear_namespace(idx);
            users().sessions[idx] = NO_SESSION;
            return fail(j.reply, e);
        }
    }
    let mut scratch_tmp = [0u8; 48];
    let mut stn = 0;
    push_bytes(&mut scratch_tmp, &mut stn, &scratch_str[..sn]);
    push_bytes(&mut scratch_tmp, &mut stn, b"/tmp");
    if let Err(e) = mkdir_exists(fs, &scratch_tmp[..stn]).await {
        let _ = fs.remove_all(&scratch_str[..sn]).await;
        clear_namespace(idx);
        users().sessions[idx] = NO_SESSION;
        return fail(j.reply, e);
    }
    // Resolve the home directory: local account, delegated remote, or the
    // transient local fallback.
    let mut transient = false;
    let home_cap: CapSlot;
    let data_cap: CapSlot;
    if let Some(peer) = peer {
        let mut found = if peer.is_empty() || peer.len() > 16 { None } else { remote_home(peer, local).await };
        if found.is_none() {
            // No delegated home: a transient local filesystem for the session.
            transient = true;
            let mut hp = [0u8; 48];
            let mut hn = 0;
            push_bytes(&mut hp, &mut hn, &scratch_str[..sn]);
            push_bytes(&mut hp, &mut hn, b"/home");
            let _ = mkdir_exists(fs, &hp[..hn]).await;
            let mut dp = [0u8; 48];
            let mut dn = 0;
            push_bytes(&mut dp, &mut dn, &hp[..hn]);
            push_bytes(&mut dp, &mut dn, b"/data");
            let _ = mkdir_exists(fs, &dp[..dn]).await;
            let hc = fs.dir(&hp[..hn], false).await.map(|f| f.0).unwrap_or(NO_CAP);
            let dc = fs.dir(&dp[..dn], false).await.map(|f| f.0).unwrap_or(NO_CAP);
            found = if hc != NO_CAP && dc != NO_CAP { Some(hc) } else { None };
            if found.is_none() {
                if hc != NO_CAP {
                    let _ = rt::drop_cap(hc);
                }
                if dc != NO_CAP {
                    let _ = rt::drop_cap(dc);
                }
                let _ = fs.remove_all(&scratch_str[..sn]).await;
                clear_namespace(idx);
                users().sessions[idx] = NO_SESSION;
                return fail(j.reply, Error::BadCap);
            }
            home_cap = hc;
            data_cap = dc;
        } else {
            home_cap = found.unwrap();
            let f = Fs(home_cap);
            data_cap = match f.dir(b"data", false).await {
                Ok(d) => d.0,
                Err(FsError::NotFound) => {
                    let _ = f.mkdir(b"data").await;
                    match f.dir(b"data", false).await {
                        Ok(d) => d.0,
                        Err(_) => rt::mint(home_cap, 0, rights::SEND).unwrap_or(NO_CAP),
                    }
                }
                Err(_) => rt::mint(home_cap, 0, rights::SEND).unwrap_or(NO_CAP),
            };
        }
    } else {
        if let Err(e) = ensure_home(account).await {
            let _ = fs.remove_all(&scratch_str[..sn]).await;
            clear_namespace(idx);
            users().sessions[idx] = NO_SESSION;
            return fail(j.reply, e);
        }
        let mut hp = [0u8; PATH_BUF];
        let hn = home_path(account, &mut hp);
        let mut dp = [0u8; PATH_BUF];
        let dn = data_path(account, &mut dp);
        let hc = match fs.dir(&hp[..hn], false).await {
            Ok(f) => f.0,
            Err(e) => {
                let _ = fs.remove_all(&scratch_str[..sn]).await;
                clear_namespace(idx);
                users().sessions[idx] = NO_SESSION;
                return fail(j.reply, fs_err(e));
            }
        };
        let dc = match fs.dir(&dp[..dn], false).await {
            Ok(f) => f.0,
            Err(e) => {
                let _ = rt::drop_cap(hc);
                let _ = fs.remove_all(&scratch_str[..sn]).await;
                clear_namespace(idx);
                users().sessions[idx] = NO_SESSION;
                return fail(j.reply, fs_err(e));
            }
        };
        home_cap = hc;
        data_cap = dc;
    }
    let tmp_cap = match fs.dir(&scratch_tmp[..stn], false).await {
        Ok(f) => f.0,
        Err(e) => {
            if home_cap != NO_CAP {
                let _ = rt::drop_cap(home_cap);
            }
            if data_cap != NO_CAP {
                let _ = rt::drop_cap(data_cap);
            }
            let _ = fs.remove_all(&scratch_str[..sn]).await;
            clear_namespace(idx);
            users().sessions[idx] = NO_SESSION;
            return fail(j.reply, fs_err(e));
        }
    };
    // A copy of the hidden read-only disk view for this session, with its
    // own slot and the HIDE_PRIVATE badge the fs service enforces.
    let system_cap = rt::mint(users().sysfs, 0, rights::SEND).unwrap_or(NO_CAP);
    let www_cap = fs.dir(b"www", true).await.map(|f| f.0).unwrap_or(NO_CAP);
    // Build the mount table before spawning the namespace actor.
    add_mount(idx, b"system", system_cap, false, true);
    add_mount(idx, b"home", home_cap, true, false);
    add_mount(idx, b"data", data_cap, true, false);
    add_mount(idx, b"tmp", tmp_cap, true, false);
    add_mount(idx, b"www", www_cap, false, false);
    ns_at(idx).pending = [NO_PENDING; MAX_PENDING];
    let ns_ptr = ns_at(idx) as *mut Namespace as u64;
    let sp = users().spawn;
    let dom = users().domain;
    let actor = match rt::domain::Spawn(sp).actor(dom, ns_entry as *const () as u64, ns_ptr).await {
        Ok(a) => a,
        Err(e) => {
            let _ = fs.remove_all(&scratch_str[..sn]).await;
            clear_namespace(idx);
            users().sessions[idx] = NO_SESSION;
            return fail(j.reply, e);
        }
    };
    let fwd = match rt::mint(actor, 0, rights::SEND | rights::GRANT) {
        Ok(f) => f,
        Err(e) => {
            let m = SpawnRequest::Stop { actor }.encode().message;
            let _ = rt::send(users().spawn, NO_CAP, &m);
            let _ = rt::drop_cap(actor);
            let _ = fs.remove_all(&scratch_str[..sn]).await;
            clear_namespace(idx);
            users().sessions[idx] = NO_SESSION;
            return fail(j.reply, e);
        }
    };
    {
        let s = &mut users().sessions[idx];
        s.used = true;
        s.actor = actor;
        s.scratch_used = true;
        s.scratch = [0; 32];
        s.scratch[..sn].copy_from_slice(&scratch_str[..sn]);
        s.scratch_len = sn as u8;
    }
    let who = core::str::from_utf8(principal).unwrap_or("?");
    println!(
        "users: session {} for {}{}",
        sid,
        who,
        if transient { " (transient local home)" } else if peer.is_some() { " (delegated home)" } else { "" }
    );
    let m = UResp::Opened { sid: sid as u64, transient: transient as u64, ns: fwd }.encode().message;
    let sent = rt::send(j.reply, NO_CAP, &m);
    // fwd carried GRANT, so the send copied it; drop our extra slot.
    let _ = rt::drop_cap(fwd);
    if sent.is_err() {
        // The caller went away: tear the new session down.
        let _ = rt::drop_cap(j.reply);
        stop_session(idx).await;
    }
}

async fn job_end(j: Job) {
    let sid = j.a as usize;
    if sid == 0 || sid > MAX_NS {
        return ok(j.reply);
    }
    let idx = sid - 1;
    if !users().sessions[idx].used {
        return ok(j.reply);
    }
    stop_session(idx).await;
    ok(j.reply);
}

fn peer_valid(peer: &[u8]) -> bool {
    !peer.is_empty() && peer.len() <= NAME_MAX && peer.iter().all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

async fn job_delegate(j: Job) {
    let account = j.a as usize;
    let scope = j.b;
    let peer = &j.buf[..j.len];
    if account >= MAX_ACCOUNTS || !users().accounts[account].used || !peer_valid(peer) {
        return fail(j.reply, Error::BadCap);
    }
    if find_delegation(account, peer).is_some() {
        return ok(j.reply);
    }
    if let Err(e) = ensure_home(account).await {
        return fail(j.reply, e);
    }
    let Some(slot) = users().delegations.iter().position(|d| !d.used) else {
        return fail(j.reply, Error::Full);
    };
    let fs = Fs(users().fs);
    let mut hp = [0u8; PATH_BUF];
    let hn = home_path(account, &mut hp);
    let target = match fs.dir(&hp[..hn], scope != 0).await {
        Ok(f) => f.0,
        Err(e) => return fail(j.reply, fs_err(e)),
    };
    let state = unsafe { &mut DELEG_CARE[slot] as *mut Caretaker as u64 };
    let sp = users().spawn;
    let dom = users().domain;
    let rev = match rt::caretaker::caretaker_giving(sp, dom, users_care_main as *const () as u64, state as *mut _, target, rights::SEND | rights::GRANT).await {
        Ok(r) => r,
        Err(e) => {
            let _ = rt::drop_cap(target);
            return fail(j.reply, e);
        }
    };
    let mut d = NO_DELEGATION;
    d.used = true;
    d.account = account as u8;
    d.peer[..peer.len()].copy_from_slice(peer);
    d.peer_len = peer.len() as u8;
    d.peer_tag = rt::abi::tag_of(core::str::from_utf8(peer).unwrap_or("")) & users::TAG_MASK;
    d.forward = rev.forward;
    d.revoke = rev.revoke;
    users().delegations[slot] = d;
    let name = core::str::from_utf8(peer).unwrap_or("?");
    println!("users: {} delegated home to {} ({})", core::str::from_utf8(&users().accounts[account].name[..users().accounts[account].len as usize]).unwrap_or("?"), name, if scope != 0 { "read-only" } else { "read-write" });
    ok(j.reply);
}

async fn job_undelegate(j: Job) {
    let account = j.a as usize;
    let peer = &j.buf[..j.len];
    let Some(slot) = find_delegation(account, peer) else {
        return ok(j.reply);
    };
    let d = users().delegations[slot];
    users().delegations[slot] = NO_DELEGATION;
    if d.revoke != NO_CAP {
        if let Ok(a) = rt::exec::ask(d.revoke, &Message::new(tag!("revoke"))) {
            let _ = a.await;
        }
        let _ = rt::drop_cap(d.revoke);
    }
    if d.forward != NO_CAP {
        let _ = rt::drop_cap(d.forward);
    }
    let name = core::str::from_utf8(peer).unwrap_or("?");
    println!("users: delegation to {} revoked", name);
    ok(j.reply);
}

fn reply_home(reply: CapSlot, name: &[u8], peer_tag: u64) {
    let Some(account) = find_account(name) else { return fail(reply, Error::BadCap) };
    let u = users();
    let Some(slot) = u.delegations.iter().position(|d| d.used && d.account as usize == account && d.peer_tag == peer_tag) else {
        return fail(reply, Error::BadCap);
    };
    let forward = u.delegations[slot].forward;
    if forward == NO_CAP {
        return fail(reply, Error::Dead);
    }
    let Ok(copy) = rt::mint(forward, 0, rights::SEND) else { return fail(reply, Error::BadCap) };
    let m = UResp::Home { home: copy }.encode().message;
    if rt::send(reply, NO_CAP, &m).is_err() {
        let _ = rt::drop_cap(copy);
        return fail(reply, Error::Dead);
    }
}

fn account_of_badge(b: u64) -> Option<usize> {
    if !users::is_session_badge(b) {
        return None;
    }
    let tag = users::badge_tag(b);
    let u = users();
    u.accounts.iter().position(|a| {
        a.used
            && (rt::abi::tag_of(core::str::from_utf8(&a.name[..a.len as usize]).unwrap_or("")) & users::TAG_MASK) == tag
    })
}

// ---- The users actor ----------------------------------------------------

rt::caretaker_entry!(users_care_main);

fn users_actor(_state: usize, d: &'static Delivery) {
    if users().exec.deliver(d) {
        return;
    }
    if names().grant(d) {
        let (n, f, sys, s, dom) = (cap(tag!("names")), cap(tag!("fs")), cap(tag!("sysfs")), cap(tag!("spawn")), cap(tag!("domain")));
        let u = users();
        u.names = n;
        u.fs = f;
        u.sysfs = sys;
        u.spawn = s;
        u.domain = dom;
        return;
    }
    if !d.is_request() {
        return;
    }
    // The service's own start.
    if d.tag == tag!("start") && d.badge == 0 && !users().started {
        users().started = true;
        let Ok(k) = rt::keep(d.reply) else { return };
        start_job(JOB_LOAD, k, 0, 0, &[]);
        return;
    }
    let Ok(Some(i)) = UReq::decode(d, unsafe { d.payload() }) else { return };
    let badge = d.badge;
    match i {
        UReq::Keys { principal } => {
            if badge != 0 && !users::is_peer_badge(badge) {
                return fail(d.reply, Error::BadCap);
            }
            if principal.iter().any(|&b| b == b'@') {
                let Ok(k) = rt::keep(d.reply) else { return };
                start_job(JOB_KEYS_REMOTE, k, 0, 0, principal);
            } else if let Some(acct) = find_account(principal) {
                reply_keys_local(d.reply, acct);
            } else {
                fail(d.reply, Error::BadCap);
            }
        }
        UReq::Open { role, principal } => {
            if badge != 0 {
                return fail(d.reply, Error::BadCap);
            }
            let Ok(k) = rt::keep(d.reply) else { return };
            start_job(JOB_OPEN, k, role, 0, principal);
        }
        UReq::End { sid } => {
            if badge != 0 {
                return fail(d.reply, Error::BadCap);
            }
            let reply = if d.reply != NO_CAP { rt::keep(d.reply).unwrap_or(NO_CAP) } else { NO_CAP };
            start_job(JOB_END, reply, sid, 0, &[]);
        }
        UReq::Delegate { scope, peer } => {
            let Some(account) = account_of_badge(badge) else {
                return fail(d.reply, Error::BadCap);
            };
            let Ok(k) = rt::keep(d.reply) else { return };
            start_job(JOB_DELEGATE, k, account as u64, scope, peer);
        }
        UReq::Undelegate { peer } => {
            let Some(account) = account_of_badge(badge) else {
                return fail(d.reply, Error::BadCap);
            };
            let Ok(k) = rt::keep(d.reply) else { return };
            start_job(JOB_UNDELEGATE, k, account as u64, 0, peer);
        }
        UReq::Home { name } => {
            if !users::is_peer_badge(badge) {
                return fail(d.reply, Error::BadCap);
            }
            reply_home(d.reply, name, users::badge_tag(badge));
        }
    }
}

rt::entry!(_start, users_actor);

// ---- A user namespace actor --------------------------------------------

/// Whether `path` may name a private entry of the read-only system mount.
fn hidden_system(path: &[u8]) -> bool {
    let p = path.strip_prefix(b"/").unwrap_or(path);
    let first = p.split(|&b| b == b'/').next().unwrap_or(b"");
    first == b"home" || first == b"tmp" || first == b"accounts"
}

fn resolve<'a>(ns: &Namespace, path: &'a [u8]) -> Option<(usize, &'a [u8])> {
    if rt::abi::disk::components(path).is_none() {
        return None;
    }
    let p = path.strip_prefix(b"/").unwrap_or(path);
    if p.is_empty() {
        return None;
    }
    let (first, rest) = match p.iter().position(|&b| b == b'/') {
        Some(i) => (&p[..i], &p[i + 1..]),
        None => (p, &[][..]),
    };
    for i in 0..ns.nmounts {
        let m = ns.mounts[i];
        if m.used && &m.name[..m.len as usize] == first {
            if m.hide_private && hidden_system(rest) {
                return None;
            }
            return Some((i, rest));
        }
    }
    None
}

fn find_mount(ns: &Namespace, name: &[u8]) -> Option<usize> {
    (0..ns.nmounts).find(|&i| ns.mounts[i].used && &ns.mounts[i].name[..ns.mounts[i].len as usize] == name)
}

fn fs_error(reply: CapSlot, code: i64) {
    let _ = rt::send(reply, NO_CAP, &Message::with(tag!("error"), [code as u64]));
}

fn ns_main(state: usize, d: &'static Delivery) {
    let ns = unsafe { &mut *(state as *mut Namespace) };
    if d.kind == kind::REPLY || d.kind == kind::BROKEN {
        let Some(p) = ns.pending.iter().position(|p| p.client != NO_CAP && p.badge == d.badge) else { return };
        let pend = ns.pending[p];
        ns.pending[p] = NO_PENDING;
        if d.kind == kind::BROKEN {
            fail(pend.client, Error::Dead);
            return;
        }
        if d.tag == tag!("file") {
            let remote = d.data[0] & 0xffff_ffff;
            let local = (pend.mount as u64) << 32 | remote;
            let m = Message { tag: tag!("file"), data: [local, d.data[1], 0, 0, 0], caps: [NO_CAP; 2] };
            let _ = rt::send(pend.client, NO_CAP, &m);
        } else if d.tag == tag!("error") {
            let m = Message::with(tag!("error"), [d.data[0]]);
            let _ = rt::send(pend.client, NO_CAP, &m);
        } else {
            fail(pend.client, Error::BadCap);
        }
        return;
    }
    if !d.is_request() {
        return;
    }
    // SAFETY: the payload belongs to this delivery.
    let payload = unsafe { d.payload() };
    let Ok(Some(incoming)) = rt::fs::decode_request(d, payload) else { return };
    let reply = incoming.reply;

    // Root listing: synthesise the mount names.
    if let rt::fs::Request::List { skip, path } = incoming.request {
        if rt::abi::disk::components(path).is_none() {
            return fs_error(reply, rt::abi::fs::NOT_FOUND);
        }
        let p = path.strip_prefix(b"/").unwrap_or(path);
        if p.is_empty() {
            let mut out = [0u8; PAYLOAD_MAX];
            let mut n = 0usize;
            let mut count = 0u64;
            for i in 0..ns.nmounts {
                let m = ns.mounts[i];
                if !m.used {
                    continue;
                }
                count += 1;
                if count <= skip || n + 4 + m.len as usize + 4 > out.len() {
                    continue;
                }
                out[n..n + m.len as usize].copy_from_slice(&m.name[..m.len as usize]);
                n += m.len as usize;
                out[n] = b'/';
                out[n + 1] = b' ';
                out[n + 2] = b'1';
                out[n + 3] = b'\n';
                n += 4;
            }
            let msg = Message { tag: tag!("files"), data: [count, 0, 0, 0, 0], caps: [NO_CAP; 2] };
            let _ = rt::send_buf(reply, NO_CAP, &msg, &out[..n]);
            return;
        }
    }

    // Reads carry the mount id in the high 32 bits of the file index.
    if let rt::fs::Request::Read { file, offset } = incoming.request {
        let midx = (file >> 32) as usize;
        if midx >= MAX_MOUNTS || !ns.mounts[midx].used || ns.mounts[midx].fs == NO_CAP {
            return fail(reply, Error::BadCap);
        }
        let remote = file & 0xffff_ffff;
        let m = Message { tag: tag!("read"), data: [remote, offset, 0, 0, 0], caps: [NO_CAP; 2] };
        if rt::send(ns.mounts[midx].fs, reply, &m).is_err() {
            fail(reply, Error::Dead);
        }
        return;
    }

    // A path naming a mount exactly, or one below it.
    let (mount_idx, rest) = match resolve(ns, match &incoming.request {
        rt::fs::Request::Open { name } => name,
        rt::fs::Request::List { path, .. } => path,
        rt::fs::Request::Create { name } => name,
        rt::fs::Request::Remove { name, .. } => name,
        rt::fs::Request::Mkdir { path } => path,
        rt::fs::Request::Dir { path, .. } => path,
        rt::fs::Request::Rename { paths, split } => &paths[..(*split as usize).min(paths.len())],
        rt::fs::Request::Read { .. } => unreachable!(),
    }) {
        Some(x) => x,
        None => {
            // Creating a name directly in the namespace root is not
            // allowed; mkdir of an existing mount answers Exists.
            return match incoming.request {
                rt::fs::Request::Mkdir { path } => {
                    let p = path.strip_prefix(b"/").unwrap_or(path);
                    if find_mount(ns, p).is_some() {
                        fs_error(reply, rt::abi::fs::EXISTS)
                    } else {
                        fs_error(reply, Error::BadCap.code() as i64)
                    }
                }
                rt::fs::Request::List { path, .. } if path.is_empty() => unreachable!(),
                rt::fs::Request::Open { .. } | rt::fs::Request::List { .. } | rt::fs::Request::Dir { .. } => {
                    fs_error(reply, rt::abi::fs::NOT_FOUND)
                }
                _ => fs_error(reply, Error::BadCap.code() as i64),
            };
        }
    };
    let mount = ns.mounts[mount_idx];
    let target = mount.fs;
    if target == NO_CAP {
        return fs_error(reply, Error::Dead.code() as i64);
    }
    match incoming.request {
        rt::fs::Request::Read { .. } => unreachable!(),
        rt::fs::Request::Open { name: _ } => {
            if rest.is_empty() {
                return fs_error(reply, rt::abi::fs::IS_DIR);
            }
            let Some(slot) = ns.pending.iter().position(|p| p.client == NO_CAP) else {
                return fail(reply, Error::Full);
            };
            let Ok(client) = rt::keep(reply) else { return };
            let mut buf = [0u8; 256];
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            let m = Message::new(tag!("open"));
            match rt::send_buf(target, REPLY_NEW, &m, &buf[..n]) {
                Ok(badge) => ns.pending[slot] = PendingOpen { badge, client, mount: mount_idx as u8 },
                Err(e) => {
                    let _ = rt::drop_cap(client);
                    fail(reply, e);
                }
            }
        }
        rt::fs::Request::List { skip, .. } => {
            let mut buf = [0u8; 256];
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            let m = Message { tag: tag!("list"), data: [skip, 0, 0, 0, 0], caps: [NO_CAP; 2] };
            if rt::send_buf(target, reply, &m, &buf[..n]).is_err() {
                fail(reply, Error::Dead);
            }
        }
        rt::fs::Request::Dir { readonly, .. } => {
            let mut buf = [0u8; 256];
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            let ro = readonly != 0 || !mount.writable;
            let m = Message::with(tag!("dir"), [ro as u64]);
            if rt::send_buf(target, reply, &m, &buf[..n]).is_err() {
                fail(reply, Error::Dead);
            }
        }
        rt::fs::Request::Create { .. } => {
            if !mount.writable {
                return fs_error(reply, Error::BadCap.code() as i64);
            }
            if rest.is_empty() {
                return fs_error(reply, Error::BadAddr.code() as i64);
            }
            let mut buf = [0u8; 256];
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            let m = Message::new(tag!("create"));
            if rt::send_buf(target, reply, &m, &buf[..n]).is_err() {
                fail(reply, Error::Dead);
            }
        }
        rt::fs::Request::Remove { recursive, .. } => {
            if !mount.writable {
                return fs_error(reply, Error::BadCap.code() as i64);
            }
            if rest.is_empty() {
                return fs_error(reply, Error::BadCap.code() as i64);
            }
            let mut buf = [0u8; 256];
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            let m = Message::with(tag!("remove"), [recursive, 0, 0, 0, 0]);
            if rt::send_buf(target, reply, &m, &buf[..n]).is_err() {
                fail(reply, Error::Dead);
            }
        }
        rt::fs::Request::Mkdir { .. } => {
            if !mount.writable {
                return fs_error(reply, Error::BadCap.code() as i64);
            }
            if rest.is_empty() {
                return fs_error(reply, rt::abi::fs::EXISTS);
            }
            let mut buf = [0u8; 256];
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            let m = Message::new(tag!("mkdir"));
            if rt::send_buf(target, reply, &m, &buf[..n]).is_err() {
                fail(reply, Error::Dead);
            }
        }
        rt::fs::Request::Rename { split, paths } => {
            let split = (split as usize).min(paths.len());
            let (from, to) = paths.split_at(split);
            let (fm, fr) = resolve(ns, from).unwrap_or((usize::MAX, &[]));
            let (tm, tr) = resolve(ns, to).unwrap_or((usize::MAX, &[]));
            if fm == usize::MAX || fm != tm || !ns.mounts[fm].writable || fr.is_empty() || tr.is_empty() {
                return fs_error(reply, rt::abi::fs::NOT_FOUND);
            }
            let mut buf = [0u8; 256];
            let mut n = 0;
            if fr.len() + tr.len() > buf.len() {
                return fs_error(reply, Error::BadAddr.code() as i64);
            }
            buf[..fr.len()].copy_from_slice(fr);
            let new_split = fr.len();
            buf[fr.len()..fr.len() + tr.len()].copy_from_slice(tr);
            n += fr.len() + tr.len();
            let m = Message::with(tag!("rename"), [new_split as u64, 0, 0, 0, 0]);
            if rt::send_buf(target, reply, &m, &buf[..n]).is_err() {
                fail(reply, Error::Dead);
            }
        }
    }
}

rt::entry!(ns_entry, ns_main);
