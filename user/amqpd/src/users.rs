//! Who may log in: the `users` file in amqpd's data directory, one
//! `NAME PASSWORD` a line (`#` starts a comment). With no file, only
//! `guest`/`guest`.
//!
//! The main actor reads it once, before it starts the connection
//! actors; they only read it after that.

use rt::fs::{Fs, FsError};

/// Most bytes of the file kept.
const MAX: usize = 2048;

static mut USERS: [u8; MAX] = [0; MAX];
static mut LEN: usize = 0;
static mut LOADED: bool = false;

fn text() -> &'static [u8] {
    // SAFETY: written only by `load`, before any reader runs.
    unsafe { &(&*core::ptr::addr_of!(USERS))[..LEN] }
}

/// Read the file, if there is one: how many users it names.
pub async fn load(data: Fs) -> Result<usize, FsError> {
    let file = match data.open(b"users").await {
        Ok(f) => f,
        Err(FsError::NotFound) => return Ok(0),
        Err(e) => return Err(e),
    };
    // SAFETY: as above; nobody reads it yet.
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(USERS) };
    let mut n = 0;
    while (n as u64) < file.size && n < MAX {
        let got = data.read(file, n as u64, &mut buf[n..]).await?;
        if got == 0 {
            break;
        }
        n += got;
    }
    // SAFETY: as above.
    unsafe {
        LEN = n;
        LOADED = true;
    }
    Ok(entries().count())
}

fn entries() -> impl Iterator<Item = (&'static [u8], &'static [u8])> {
    text().split(|&b| b == b'\n').filter_map(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.first() == Some(&b'#') {
            return None;
        }
        let mut words = line.split(|&b| b == b' ').filter(|w| !w.is_empty());
        Some((words.next()?, words.next()?))
    })
}

/// May `user` log in with `pass`?
pub fn check(user: &[u8], pass: &[u8]) -> bool {
    // SAFETY: as above.
    if !unsafe { LOADED } {
        return user == b"guest" && pass == b"guest";
    }
    entries().any(|(u, p)| u == user && p == pass)
}
