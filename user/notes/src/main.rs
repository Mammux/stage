//! `run notes [add TEXT | www]`: a note book that keeps its notes in its
//! own directory, to show capability manifests.
//!
//! Its manifest asks for `data` (a read-write directory of its own,
//! `data/notes` on the disk) and `dir("www")` (a read-only view of the
//! web server's files). The root actor grants exactly that before
//! `#start`, and [`Caps`] collects it: the program holds no capability
//! to the rest of the disk, so it cannot read or change anything else.
//!
//! - `run notes` prints the notes.
//! - `run notes add TEXT` adds a line.
//! - `run notes www` lists the read-only directory and shows that
//!   writing there is refused.
#![no_std]
#![no_main]

use core::fmt::Write;

use rt::abi::Delivery;
use rt::exec::Executor;
use rt::fs::{Fs, FsError};
use rt::program::{Caps, Started};

const FILE: &[u8] = b"notes.txt";
/// Bytes of notes kept: one read, one write.
const MAX: usize = 2048;

static mut CAPS: Caps = Caps::new();
static mut EXEC: Executor<1, 256> = Executor::new();
static mut BUF: [u8; MAX] = [0; MAX];

fn caps() -> &'static mut Caps {
    // SAFETY: one actor, one delivery at a time.
    unsafe { &mut *core::ptr::addr_of_mut!(CAPS) }
}

fn exec() -> &'static mut Executor<1, 256> {
    // SAFETY: as above.
    unsafe { &mut *core::ptr::addr_of_mut!(EXEC) }
}

fn buf() -> &'static mut [u8; MAX] {
    // SAFETY: only the one task uses it.
    unsafe { &mut *core::ptr::addr_of_mut!(BUF) }
}

/// The notes so far (empty if there is no file yet): their length in `buf`.
async fn load(data: Fs) -> Result<usize, FsError> {
    let file = match data.open(FILE).await {
        Ok(f) => f,
        Err(FsError::NotFound) => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut n = 0;
    while (n as u64) < file.size && n < MAX {
        let got = data.read(file, n as u64, &mut buf()[n..]).await?;
        if got == 0 {
            break;
        }
        n += got;
    }
    Ok(n)
}

async fn main(start: Started) -> u64 {
    let mut console = start.console;
    let caps = *caps();
    let args = start.args;
    let mut words = args.words();
    let r: Result<(), FsError> = async {
        match words.next() {
            None => {
                let data = caps.data().ok_or(FsError::NotPermitted)?;
                let n = load(data).await?;
                if n == 0 {
                    let _ = write!(console, "no notes yet: run notes add TEXT\r\n");
                }
                for line in buf()[..n].split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                    let _ = write!(console, "- {}\r\n", core::str::from_utf8(line).unwrap_or("?"));
                }
            }
            Some("add") => {
                let data = caps.data().ok_or(FsError::NotPermitted)?;
                let text = args.as_str().trim_start().strip_prefix("add").unwrap_or("").trim();
                let mut n = load(data).await?;
                let line = text.as_bytes();
                if n + line.len() + 1 > MAX {
                    let _ = write!(console, "notes: full\r\n");
                    return Ok(());
                }
                buf()[n..n + line.len()].copy_from_slice(line);
                buf()[n + line.len()] = b'\n';
                n += line.len() + 1;
                let mut w = data.create(FILE).await?;
                w.write(&buf()[..n]).await?;
                w.commit().await?;
                let _ = write!(console, "noted ({} bytes in data/notes/notes.txt)\r\n", n);
            }
            Some("www") => {
                let www = caps.dir(0).ok_or(FsError::NotPermitted)?;
                let l = www.list(buf()).await?;
                let _ = write!(console, "www (read-only): {} entries\r\n", l.count);
                // Writing through a read-only directory is refused.
                match www.create(b"mine.txt").await {
                    Err(FsError::NotPermitted) => {
                        let _ = write!(console, "writing to www: not permitted\r\n");
                    }
                    Ok(w) => {
                        w.abort();
                        let _ = write!(console, "writing to www: allowed?!\r\n");
                    }
                    Err(e) => {
                        let _ = write!(console, "writing to www: {:?}\r\n", e);
                    }
                }
            }
            Some(_) => {
                let _ = write!(console, "usage: run notes [add TEXT | www]\r\n");
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = r {
        let _ = write!(console, "notes: {:?}\r\n", e);
        return 2;
    }
    0
}

fn notes(_state: usize, d: &'static Delivery) {
    if exec().deliver(d) || caps().take(d) {
        return;
    }
    let Some(Ok(start)) = Started::from(d).map(Started::keep) else { return };
    let _ = exec().spawn(async move {
        let code = main(start).await;
        let _ = start.console.flush().await;
        let _ = start.exit(code);
    });
}

// Its own directory, and a read-only view of the web server's files.
rt::manifest!(data, dir("www"));
rt::entry!(_start, notes);
