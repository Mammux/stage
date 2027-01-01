//! `demo=checkpoint`: freeze a domain, copy all its mapped user pages into
//! a buffer, destroy it, load the same ELF into a fresh domain, write the
//! pages back before `#start`, and continue `migrant`'s state.
use rt::abi::{tag, CapSlot, Message, NO_CAP, PAYLOAD_MAX};
use rt::domain::{DomainOpts, Memory, Spawn};
use rt::fs::Fs;
use rt::program::Request as Program;
use rt::println;

const STACK_BASE: u64 = rt::abi::layout::STACK_BASE as u64;
const SNAP_PAGES: u64 = 32;
const BUF_MAX: usize = 128 * 1024;

async fn read_elf() -> Result<usize, &'static str> {
    let fs = Fs(crate::boot::disk_fs());
    let f = fs.open(b"migrant").await.map_err(|_| "no migrant")?;
    if f.size as usize > BUF_MAX {
        return Err("migrant too large");
    }
    let out = unsafe { core::slice::from_raw_parts_mut(crate::run::BUF_VA as *mut u8, BUF_MAX) };
    let mut at = 0usize;
    while at < f.size as usize {
        let n = fs.read(f, at as u64, &mut out[at..]).await.map_err(|_| "read migrant")?;
        if n == 0 {
            return Err("read migrant");
        }
        at += n;
    }
    Ok(at)
}

async fn load_actor() -> Result<(CapSlot, CapSlot), &'static str> {
    let size = read_elf().await?;
    let elf = unsafe { core::slice::from_raw_parts(crate::run::BUF_VA as *const u8, size) };
    crate::boot::load_elf_with(elf, "migrant", DomainOpts::default()).await.map_err(|_| "load migrant")
}

async fn ask_value(actor: CapSlot, tag: u64, n: u64) -> Result<u64, &'static str> {
    let d = rt::exec::call(actor, &Message::with(tag, [n])).await.map_err(|_| "ask migrant")?;
    (d.tag == tag!("value")).then_some(d.data[0]).ok_or("no value")
}

async fn start(actor: CapSlot, args: &[u8]) -> Result<(), &'static str> {
    let console = crate::boot::console_client();
    let start = Program::Start { console, timebase: crate::boot::b().timebase, args }.encode();
    rt::send_buf(actor, NO_CAP, &start.message, start.payload).map_err(|_| "start migrant")?;
    Ok(())
}

async fn capture(dom: CapSlot, snap: u64, pages: &mut u64) -> Result<(), &'static str> {
    let mem = Memory(crate::boot::MEMORY);
    let mut after = 0u64;
    let mut at = 0usize;
    loop {
        let Some((va, _flags)) = mem.next_page(dom, after).await.map_err(|_| "pages")? else { break };
        after = va;
        if va >= STACK_BASE {
            break;
        }
        if at + 4096 > SNAP_PAGES as usize * 4096 {
            return Err("snapshot full");
        }
        let mut chunk = [0u8; PAYLOAD_MAX];
        for off in [0usize, PAYLOAD_MAX] {
            let n = mem.read(dom, va + off as u64, &mut chunk).await.map_err(|_| "read memory")?;
            let dst = unsafe { core::slice::from_raw_parts_mut((snap as usize + at + off) as *mut u8, n) };
            dst.copy_from_slice(&chunk[..n]);
        }
        at += 4096;
        *pages += 1;
    }
    Ok(())
}

async fn restore(dom: CapSlot, snap: u64, pages: u64) -> Result<(), &'static str> {
    let mem = Memory(crate::boot::MEMORY);
    let mut after = 0u64;
    let mut at = 0usize;
    let mut n = 0u64;
    loop {
        let Some((va, _flags)) = mem.next_page(dom, after).await.map_err(|_| "pages")? else { break };
        after = va;
        if va >= STACK_BASE {
            break;
        }
        if n >= pages || at + 4096 > pages as usize * 4096 {
            return Err("page count changed");
        }
        for off in [0usize, PAYLOAD_MAX] {
            let mut chunk = [0u8; PAYLOAD_MAX];
            let src = unsafe { core::slice::from_raw_parts((snap as usize + at + off) as *const u8, PAYLOAD_MAX) };
            chunk.copy_from_slice(src);
            mem.load(dom, va + off as u64, &chunk).await.map_err(|_| "write memory")?;
        }
        at += 4096;
        n += 1;
    }
    if n != pages {
        return Err("page count changed");
    }
    Ok(())
}

pub async fn test() {
    let result: Result<(), &'static str> = async {
        let spawn = Spawn(crate::boot::SPAWN);
        let mem = Memory(crate::boot::MEMORY);
        let (dom1, actor1) = load_actor().await?;
        start(actor1, b"fresh").await?;
        if ask_value(actor1, tag!("bump"), 5).await? != 5 {
            return Err("fresh bump");
        }
        spawn.quiesce(dom1).await.map_err(|_| "quiesce")?;
        let (snap_cap, snap_va) = mem.alloc_buf(crate::boot::ROOT_DOMAIN, SNAP_PAGES).await.map_err(|_| "alloc snapshot")?;
        let mut pages = 0u64;
        if let Err(e) = capture(dom1, snap_va, &mut pages).await {
            let _ = mem.free(snap_cap).await;
            return Err(e);
        }
        spawn.kill(dom1).await.map_err(|_| "kill source")?;
        let _ = rt::drop_cap(dom1);
        let _ = rt::drop_cap(actor1);
        let (dom2, actor2) = load_actor().await?;
        if let Err(e) = restore(dom2, snap_va, pages).await {
            let _ = mem.free(snap_cap).await;
            let _ = spawn.kill(dom2).await;
            return Err(e);
        }
        let _ = mem.free(snap_cap).await;
        start(actor2, b"restored").await?;
        let kept = ask_value(actor2, tag!("report"), 0).await?;
        let next = ask_value(actor2, tag!("bump"), 3).await?;
        spawn.kill(dom2).await.map_err(|_| "kill restored")?;
        let _ = rt::drop_cap(dom2);
        let _ = rt::drop_cap(actor2);
        println!("migrant: restored pages {pages}, counter {kept} -> {next}");
        if kept != 5 || next != 8 {
            return Err("restored counter");
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => println!("RESULT checkpoint: restored domain memory and continued state: true"),
        Err(e) => println!("RESULT checkpoint: failed ({e}): false"),
    }
    let _ = rt::send_buf(crate::boot::b().shell, NO_CAP, &Message::new(tag!("bytes")), b"exit\r");
}


