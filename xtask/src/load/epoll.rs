//! The load generator itself: one `epoll` loop (Linux only).

use super::*;
use std::io::{self, Read, Write};
use std::net::{SocketAddrV4, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::time::Instant;

#[derive(PartialEq)]
enum State {
    Idle,
    Connecting,
    Sending,
    Receiving,
    /// Finished its first exchange, waiting for the others.
    AtBarrier,
    /// Sent FIN, waiting for the guest's.
    Closing,
    Done,
    Failed,
}

struct Conn {
    stream: Option<TcpStream>,
    state: State,
    /// Exchanges finished.
    done: usize,
    out: Vec<u8>,
    sent: usize,
    inbuf: Vec<u8>,
    /// Expected echo, or the length of an HTTP response once its header is in.
    want: Option<usize>,
    started: Instant,
    progress: Instant,
    answered: bool,
}

const EPOLLIN: u32 = libc::EPOLLIN as u32;
const EPOLLOUT: u32 = libc::EPOLLOUT as u32;

struct Poll(i32);

impl Poll {
    fn new() -> io::Result<Poll> {
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Poll(fd))
    }
    fn ctl(&self, op: i32, fd: i32, events: u32, token: usize) {
        let mut ev = libc::epoll_event { events, u64: token as u64 };
        unsafe { libc::epoll_ctl(self.0, op, fd, &mut ev) };
    }
    fn wait(&self, evs: &mut [libc::epoll_event], ms: i32) -> usize {
        let n = unsafe { libc::epoll_wait(self.0, evs.as_mut_ptr(), evs.len() as i32, ms) };
        n.max(0) as usize
    }
}

impl Drop for Poll {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

/// Raise this process's open-file limit to its hard limit; children (QEMU)
/// inherit it. Each forwarded connection is a socket in both.
pub fn raise_fd_limit() {
    unsafe {
        let mut r = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut r) == 0 && r.rlim_cur < r.rlim_max {
            r.rlim_cur = r.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &r);
        }
    }
}

/// A non-blocking connect that is under way.
fn start_connect(addr: SocketAddrV4) -> io::Result<TcpStream> {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let one: libc::c_int = 1;
        libc::setsockopt(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, &one as *const _ as *const libc::c_void, 4);
        let sa = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: addr.port().to_be(),
            sin_addr: libc::in_addr { s_addr: u32::from(*addr.ip()).to_be() },
            sin_zero: [0; 8],
        };
        let r = libc::connect(fd, &sa as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_in>() as u32);
        let stream = TcpStream::from_raw_fd(fd);
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINPROGRESS) {
                return Err(e);
            }
        }
        Ok(stream)
    }
}

fn request(spec: &Spec, conn: usize, n: usize) -> Vec<u8> {
    match &spec.exchange {
        Exchange::Echo { size } => {
            // Different bytes for every connection and exchange, so a
            // mixed-up answer is caught.
            let seed = (conn * 7919 + n * 104_729) as u64;
            (0..*size).map(|i| b'!' + ((seed + i as u64 * 31) % 90) as u8).collect()
        }
        Exchange::Http { path, .. } => format!("GET {path} HTTP/1.1\r\nHost: stage\r\n\r\n").into_bytes(),
    }
}

/// How many bytes the whole answer has, once enough of it is in.
fn answer_len(spec: &Spec, inbuf: &[u8], out: &[u8]) -> Result<Option<usize>, String> {
    match &spec.exchange {
        Exchange::Echo { .. } => Ok(Some(out.len())),
        Exchange::Http { .. } => {
            let Some(end) = inbuf.windows(4).position(|w| w == b"\r\n\r\n") else {
                return Ok(None);
            };
            let head = String::from_utf8_lossy(&inbuf[..end]);
            if !head.starts_with("HTTP/1.1 200") {
                return Err(format!("status {:?}", head.lines().next().unwrap_or("")));
            }
            let len = head
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>()))
                .ok_or("no Content-Length")?
                .map_err(|_| "bad Content-Length")?;
            Ok(Some(end + 4 + len))
        }
    }
}

fn check_answer(spec: &Spec, inbuf: &[u8], out: &[u8]) -> Result<(), String> {
    match &spec.exchange {
        Exchange::Echo { .. } if inbuf != out => Err("echo came back changed".into()),
        Exchange::Http { body: Some(b), .. } if !inbuf.ends_with(b) => Err("wrong body".into()),
        _ => Ok(()),
    }
}

pub fn run(spec: &Spec) -> Report {
    let poll = Poll::new().expect("epoll");
    let now = Instant::now();
    let mut conns: Vec<Conn> = (0..spec.conns)
        .map(|_| Conn {
            stream: None,
            state: State::Idle,
            done: 0,
            out: Vec::new(),
            sent: 0,
            inbuf: Vec::new(),
            want: None,
            started: now,
            progress: now,
            answered: false,
        })
        .collect();
    let mut report = Report { conns: spec.conns, ..Default::default() };
    let t0 = Instant::now();
    let mut next = 0; // next connection to start
    let mut connecting = 0;
    let mut open = 0; // answered and not yet finished
    let mut finished = 0; // Done or Failed
    let mut at_barrier = 0;
    let mut evs = vec![libc::epoll_event { events: 0, u64: 0 }; 1024];

    let fail = |c: &mut Conn, why: String, report: &mut Report, poll: &Poll| {
        if let Some(s) = c.stream.take() {
            poll.ctl(libc::EPOLL_CTL_DEL, s.as_raw_fd(), 0, 0);
        }
        c.state = State::Failed;
        *report.failures.entry(why).or_default() += 1;
    };

    while finished < spec.conns {
        // Start connections, a bounded number at a time.
        while next < spec.conns && connecting < spec.parallel {
            let c = &mut conns[next];
            c.started = Instant::now();
            c.progress = c.started;
            match start_connect(spec.addr) {
                Ok(s) => {
                    poll.ctl(libc::EPOLL_CTL_ADD, s.as_raw_fd(), EPOLLOUT, next);
                    c.stream = Some(s);
                    c.state = State::Connecting;
                    connecting += 1;
                }
                Err(e) => {
                    fail(c, format!("connect: {e}"), &mut report, &poll);
                    finished += 1;
                }
            }
            next += 1;
        }
        // Everyone (still alive) is at the barrier: release them.
        if spec.barrier && at_barrier > 0 && next == spec.conns && connecting == 0 && at_barrier + finished == spec.conns {
            for (i, c) in conns.iter_mut().enumerate() {
                if c.state == State::AtBarrier {
                    c.state = State::Sending;
                    c.progress = Instant::now();
                    c.out = request(spec, i, c.done);
                    c.sent = 0;
                    c.inbuf.clear();
                    c.want = None;
                    c.started = Instant::now();
                    poll.ctl(libc::EPOLL_CTL_MOD, c.stream.as_ref().unwrap().as_raw_fd(), EPOLLOUT, i);
                }
            }
            at_barrier = 0;
        }
        let n = poll.wait(&mut evs, 50);
        for ev in &evs[..n] {
            let i = ev.u64 as usize;
            let c = &mut conns[i];
            let Some(stream) = c.stream.as_mut() else { continue };
            let fd = stream.as_raw_fd();
            if c.state == State::Connecting {
                if let Ok(Some(e)) = stream.take_error() {
                    connecting -= 1;
                    fail(c, format!("connect: {e}"), &mut report, &poll);
                    finished += 1;
                    continue;
                }
                c.state = State::Sending;
                c.out = request(spec, i, 0);
                c.sent = 0;
                c.started = Instant::now();
            }
            c.progress = Instant::now();
            let mut why = None;
            if c.state == State::Sending {
                match stream.write(&c.out[c.sent..]) {
                    Ok(k) => c.sent += k,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => why = Some(format!("write: {e}")),
                }
                if c.sent == c.out.len() {
                    c.state = State::Receiving;
                    poll.ctl(libc::EPOLL_CTL_MOD, fd, EPOLLIN, i);
                }
            }
            // Echo answers can start before the request is all out.
            if why.is_none() && matches!(c.state, State::Receiving | State::Sending | State::Closing) {
                let mut buf = [0u8; 16384];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => {
                            if c.state == State::Closing {
                                c.state = State::Done;
                            } else {
                                why = Some("closed by the guest".into());
                            }
                            break;
                        }
                        Ok(k) if c.state == State::Closing => {
                            let _ = k;
                            why = Some("data after close".into());
                            break;
                        }
                        Ok(k) => c.inbuf.extend_from_slice(&buf[..k]),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            why = Some(format!("read: {e}"));
                            break;
                        }
                    }
                }
                if why.is_none() && c.state != State::Done && c.state != State::Closing {
                    if c.want.is_none() {
                        match answer_len(spec, &c.inbuf, &c.out) {
                            Ok(w) => c.want = w,
                            Err(e) => why = Some(e),
                        }
                    }
                    if let Some(w) = c.want {
                        if c.inbuf.len() > w {
                            why = Some("answer too long".into());
                        } else if c.inbuf.len() == w && c.sent == c.out.len() {
                            if let Err(e) = check_answer(spec, &c.inbuf, &c.out) {
                                why = Some(e);
                            } else {
                                report.exchanges += 1;
                                report.latencies_us.push(c.started.elapsed().as_micros() as u64);
                                if !c.answered {
                                    connecting -= 1;
                                    c.answered = true;
                                    report.answered += 1;
                                    open += 1;
                                    report.peak_open = report.peak_open.max(open);
                                }
                                c.done += 1;
                                c.inbuf.clear();
                                c.want = None;
                                if c.done == spec.requests {
                                    let _ = stream.shutdown(std::net::Shutdown::Write);
                                    c.state = State::Closing;
                                    poll.ctl(libc::EPOLL_CTL_MOD, fd, EPOLLIN, i);
                                } else if spec.barrier && c.done == 1 {
                                    c.state = State::AtBarrier;
                                    at_barrier += 1;
                                    poll.ctl(libc::EPOLL_CTL_MOD, fd, 0, i);
                                } else {
                                    c.out = request(spec, i, c.done);
                                    c.sent = 0;
                                    c.started = Instant::now();
                                    c.state = State::Sending;
                                    poll.ctl(libc::EPOLL_CTL_MOD, fd, EPOLLOUT, i);
                                }
                            }
                        }
                    }
                }
            }
            if let Some(w) = why {
                if c.answered {
                    open -= 1;
                } else {
                    connecting -= 1;
                }
                fail(c, w, &mut report, &poll);
                finished += 1;
            } else if c.state == State::Done {
                if let Some(s) = c.stream.take() {
                    poll.ctl(libc::EPOLL_CTL_DEL, s.as_raw_fd(), 0, 0);
                }
                report.completed += 1;
                open -= 1;
                finished += 1;
            }
        }
        // Stalled connections fail; so does everything past the deadline.
        let late = t0.elapsed() > spec.deadline;
        for c in conns.iter_mut() {
            let waiting = matches!(c.state, State::Connecting | State::Sending | State::Receiving | State::Closing);
            if waiting && (late || c.progress.elapsed() > spec.stall) {
                let what = match c.state {
                    State::Connecting => "no connection",
                    State::Closing => "no close from the guest",
                    _ if c.answered => "stalled",
                    _ => "never answered",
                };
                if c.answered {
                    open -= 1;
                } else {
                    connecting -= 1;
                }
                fail(c, format!("{what} within {} s", spec.stall.as_secs()), &mut report, &poll);
                finished += 1;
            }
            if late && c.state == State::Idle {
                c.state = State::Failed;
                *report.failures.entry("not started before the deadline".into()).or_default() += 1;
                finished += 1;
            }
        }
        if late {
            next = spec.conns;
        }
    }
    report.elapsed = t0.elapsed();
    report.latencies_us.sort_unstable();
    report
}
