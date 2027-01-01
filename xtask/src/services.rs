//! Host checks for the traditional small services (`demo=net services`):
//! discard, daytime, qotd, chargen, time and finger over TCP and UDP.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream, UdpSocket};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const QOTD: &str = "Fortune favors the bold.";

fn tcp(port: u16) -> Result<TcpStream, String> {
    let addr = format!("127.0.0.1:{port}");
    let s = TcpStream::connect_timeout(&addr.parse().map_err(|_| format!("bad address {addr}"))?, Duration::from_secs(10))
        .map_err(|e| format!("connect {addr}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(Duration::from_secs(10))).map_err(|e| e.to_string())?;
    Ok(s)
}

fn read_text(mut s: TcpStream) -> Result<String, String> {
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).map_err(|e| format!("read: {e}"))?;
    String::from_utf8(buf).map_err(|_| "answer is not UTF-8".into())
}

fn daytime_ok(line: &str) -> bool {
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() != 5 || f[0].len() != 3 || f[1].len() != 3 {
        return false;
    }
    let (Ok(day), Ok(hms), Ok(year)) = (f[2].parse::<u32>(), f[3].split(':').map(|x| x.parse::<u32>()).collect::<Result<Vec<_>, _>>(), f[4].parse::<u32>()) else {
        return false;
    };
    hms.len() == 3 && (1..=31).contains(&day) && hms[0] < 24 && hms[1] < 60 && hms[2] < 60 && (2020..=2100).contains(&year)
}

fn plausible_time(secs: u32) -> bool {
    let unix = secs as i64 - 2_208_988_800;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    unix > 1_700_000_000 && (now == 0 || (unix - now).abs() < 2 * 86_400)
}

fn chargen_ok(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.contains(&b'\n') && bytes.iter().all(|b| *b == b'\n' || (33..=126).contains(b))
}

fn tcp_daytime(port: u16) -> Result<String, String> {
    let text = read_text(tcp(port)?)?;
    let line = text.trim_end_matches(['\r', '\n']);
    if daytime_ok(line) {
        Ok(format!("{:?}", line))
    } else {
        Err(format!("unexpected {:?}", line))
    }
}

fn tcp_qotd(port: u16) -> Result<String, String> {
    let text = read_text(tcp(port)?)?;
    let line = text.trim_end_matches(['\r', '\n']);
    if line == QOTD {
        Ok(format!("{:?}", line))
    } else {
        Err(format!("unexpected {:?}", line))
    }
}

fn tcp_chargen(port: u16) -> Result<String, String> {
    let mut s = tcp(port)?;
    let mut buf = [0u8; 1024];
    s.read_exact(&mut buf).map_err(|e| format!("read: {e}"))?;
    if chargen_ok(&buf) {
        Ok(format!("{} bytes of printable rows", buf.len()))
    } else {
        Err("stream is not printable character rows".into())
    }
}

fn tcp_time(port: u16) -> Result<String, String> {
    let mut s = tcp(port)?;
    let mut buf = [0u8; 4];
    s.read_exact(&mut buf).map_err(|e| format!("read: {e}"))?;
    let secs = u32::from_be_bytes(buf);
    if plausible_time(secs) {
        Ok(format!("{} seconds since 1900", secs))
    } else {
        Err(format!("implausible time {}", secs))
    }
}

fn finger_query(port: u16, query: &str) -> Result<String, String> {
    let mut s = tcp(port)?;
    write!(s, "{}\r\n", query).map_err(|e| format!("write: {e}"))?;
    s.shutdown(Shutdown::Write).map_err(|e| format!("shutdown: {e}"))?;
    read_text(s)
}

fn udp_socket() -> Result<UdpSocket, String> {
    let s = UdpSocket::bind("127.0.0.1:0").map_err(|e| format!("bind: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
    Ok(s)
}

fn udp_exchange(port: u16, payload: &[u8]) -> Result<Vec<u8>, String> {
    let s = udp_socket()?;
    s.send_to(payload, ("127.0.0.1", port)).map_err(|e| format!("send: {e}"))?;
    let mut buf = [0u8; 600];
    let (n, _) = s.recv_from(&mut buf).map_err(|e| format!("receive: {e}"))?;
    Ok(buf[..n].to_vec())
}

fn check(out: &mut String, failed: &mut bool, what: &str, res: Result<String, String>) {
    match res {
        Ok(msg) => out.push_str(&format!("host: services: {what}: {msg}\n")),
        Err(e) => {
            *failed = true;
            out.push_str(&format!("host: services: {what}: {e} FAILED\n"));
        }
    }
}

pub fn services_check(base: u16, type_: &mut dyn FnMut(&[u8])) -> String {
    let mut out = String::from("\n");
    let mut failed = false;

    // Port 7 is the existing `echod`; check it beside the small services.
    check(
        &mut out,
        &mut failed,
        "tcp echo",
        (|| -> Result<String, String> {
            let mut s = tcp(base)?;
            let msg = b"hello echo\n";
            s.write_all(msg).map_err(|e| format!("write: {e}"))?;
            let mut back = [0u8; 11];
            s.read_exact(&mut back).map_err(|e| format!("read: {e}"))?;
            if &back == msg {
                Ok("echoed 11 bytes".into())
            } else {
                Err("echoed bytes differ".into())
            }
        })(),
    );
    check(
        &mut out,
        &mut failed,
        "udp echo",
        (|| -> Result<String, String> {
            let msg = b"hello udp echo";
            let back = udp_exchange(base, msg)?;
            if back == msg {
                Ok("echoed 14 bytes".into())
            } else {
                Err(format!("got {} bytes", back.len()))
            }
        })(),
    );
    check(
        &mut out,
        &mut failed,
        "tcp discard",
        (|| -> Result<String, String> {
            let mut s = tcp(crate::discard_port(base))?;
            s.write_all(b"discarded bytes\n").map_err(|e| format!("write: {e}"))?;
            s.shutdown(Shutdown::Write).map_err(|e| format!("shutdown: {e}"))?;
            let n = read_text(s)?.len();
            if n == 0 {
                Ok("drained 16 bytes and closed".into())
            } else {
                Err(format!("returned {n} bytes"))
            }
        })(),
    );
    check(&mut out, &mut failed, "tcp daytime", tcp_daytime(crate::daytime_port(base)));
    check(&mut out, &mut failed, "tcp qotd", tcp_qotd(crate::qotd_port(base)));
    check(&mut out, &mut failed, "tcp chargen", tcp_chargen(crate::chargen_port(base)));
    check(&mut out, &mut failed, "tcp time", tcp_time(crate::time_port(base)));
    check(
        &mut out,
        &mut failed,
        "tcp finger root",
        finger_query(crate::finger_port(base), "root").and_then(|r| {
            if r.contains("Login: root") && r.contains("Stage actor microkernel") {
                Ok("root's profile".into())
            } else {
                Err(format!("unexpected {:?}", r))
            }
        }),
    );
    check(
        &mut out,
        &mut failed,
        "tcp finger list",
        finger_query(crate::finger_port(base), "").and_then(|r| {
            if r.contains("root") && r.contains("user") && r.contains("admin") {
                Ok("root, user and admin".into())
            } else {
                Err(format!("unexpected {:?}", r))
            }
        }),
    );
    check(
        &mut out,
        &mut failed,
        "tcp finger unknown",
        finger_query(crate::finger_port(base), "nobody").and_then(|r| {
            if r.contains("no such user") {
                Ok("no such user".into())
            } else {
                Err(format!("unexpected {:?}", r))
            }
        }),
    );

    check(
        &mut out,
        &mut failed,
        "udp discard",
        (|| -> Result<String, String> {
            let s = udp_socket()?;
            s.set_read_timeout(Some(Duration::from_millis(500))).map_err(|e| e.to_string())?;
            s.send_to(b"discard me", ("127.0.0.1", crate::discard_port(base))).map_err(|e| format!("send: {e}"))?;
            let mut buf = [0u8; 32];
            match s.recv_from(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => Ok("no reply".into()),
                Ok((n, _)) => Err(format!("got {n} bytes back")),
                Err(e) => Err(format!("receive: {e}")),
            }
        })(),
    );
    check(
        &mut out,
        &mut failed,
        "udp daytime",
        udp_exchange(crate::daytime_port(base), b"?").and_then(|b| {
            let s = String::from_utf8_lossy(&b).trim().to_string();
            if daytime_ok(&s) {
                Ok(format!("{:?}", s))
            } else {
                Err(format!("unexpected {:?}", s))
            }
        }),
    );
    check(
        &mut out,
        &mut failed,
        "udp qotd",
        udp_exchange(crate::qotd_port(base), b"?").and_then(|b| {
            let s = String::from_utf8_lossy(&b).trim().to_string();
            if s == QOTD {
                Ok(format!("{:?}", s))
            } else {
                Err(format!("unexpected {:?}", s))
            }
        }),
    );
    check(
        &mut out,
        &mut failed,
        "udp chargen",
        udp_exchange(crate::chargen_port(base), b"?").and_then(|b| {
            if chargen_ok(&b) && b.len() <= 512 {
                Ok(format!("{} bytes of printable rows", b.len()))
            } else {
                Err(format!("unexpected {} byte datagram", b.len()))
            }
        }),
    );
    check(
        &mut out,
        &mut failed,
        "udp time",
        udp_exchange(crate::time_port(base), b"?").and_then(|b| {
            if b.len() != 4 {
                return Err(format!("got {} bytes", b.len()));
            }
            let secs = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
            if plausible_time(secs) {
                Ok(format!("{} seconds since 1900", secs))
            } else {
                Err(format!("implausible time {}", secs))
            }
        }),
    );

    // Crash and restart the service, then use it again: root's supervisor
    // loads a fresh inetd and the stack gives it the dead listeners' ports.
    type_(b"crash inetd\n");
    std::thread::sleep(Duration::from_millis(300));
    let mut back = false;
    for _ in 0..50 {
        if finger_query(crate::finger_port(base), "root").is_ok_and(|r| r.contains("Login: root")) {
            back = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    check(
        &mut out,
        &mut failed,
        "after crash inetd",
        if back { Ok("the service is back".into()) } else { Err("no answer after restart".into()) },
    );

    // Exercise the `ping` disk program after the host checks have stopped
    // making connections: the guest's console output shares the serial line
    // with the services' logs, and concurrent writes can split its lines.
    std::thread::sleep(Duration::from_millis(300));
    type_(b"run ping 10.0.2.2 2\n");
    std::thread::sleep(Duration::from_millis(1000));

    if failed {
        out.push_str("host: services: some checks FAILED\n");
    } else {
        out.push_str("host: services: all checks passed\n");
    }
    out
}
