//! Links the kernel with linker.ld and embeds the user image.
//!
//! The user crates (../user, a separate workspace) are built for
//! riscv64imac-unknown-none-elf with a nested cargo into OUT_DIR, and the
//! root actor's ELF is flattened into `root.img`: the bytes of every
//! loadable segment placed at `vaddr - IMAGE_BASE`. The kernel copies that
//! into a domain at IMAGE_BASE and zero-fills up to the header's `end` (the
//! bss). The other programs stay ELF files and are packed into
//! `archive.img`, which the kernel maps into the root domain; the root
//! actor's own loader starts them.

#[path = "build_keys.rs"]
mod keys;

use std::path::PathBuf;
use std::process::Command;
use std::{env, fs};

const USER_TARGET: &str = "riscv64imac-unknown-none-elf";
const IMAGE_BASE: u64 = 0x1_0000;

fn main() {
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rustc-link-arg-bins=-T{}/linker.ld", dir.display());
    println!("cargo:rerun-if-changed=linker.ld");
    println!("cargo:rerun-if-changed=build_keys.rs");

    let user = dir.join("../user");
    for p in ["Cargo.toml", "Cargo.lock", "prog.ld", "rt", "protocols", "root", "console", "shell", "blk", "fs", "hello", "spew", "primes", "pprimes", "notes", "nc", "ping", "burn", "net", "tcpip", "echod", "inetd", "httpd", "rng", "entropy", "sshkeys", "cryptobench", "telnetd", "sshd", "bridge", "gpu", "input", "compositor", "winapp", "term", "plugin", "clock", "monitor", "editor", "lisp", "ui", "gallery", "amqpd", "amqpcat", "checksum", "users"] {
        println!("cargo:rerun-if-changed={}", user.join(p).display());
    }
    println!("cargo:rerun-if-changed={}", dir.join("../sockring/src").display());
    println!("cargo:rerun-if-changed={}", dir.join("../www").display());
    println!("cargo:rerun-if-changed={}", dir.join("../abi/src").display());
    println!("cargo:rerun-if-changed={}", dir.join("../sshcrypto/src").display());
    println!("cargo:rerun-if-changed={}", dir.join("../amqp/src").display());

    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let target_dir = out.join("user-target");
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(&user)
        .args(["build", "--release"])
        .args(USER_CRATES.iter().flat_map(|c| ["-p", c]))
        .args(["--target", USER_TARGET, "--target-dir"])
        .arg(&target_dir);
    // Don't let the outer build's settings leak into the user build.
    for (k, _) in env::vars() {
        if (k.starts_with("CARGO_") && k != "CARGO_HOME") || k == "RUSTFLAGS" || k == "RUSTC_WORKSPACE_WRAPPER" {
            cmd.env_remove(k);
        }
    }
    let status = cmd.status().expect("running cargo for the user crates");
    assert!(status.success(), "building the user crates failed");

    let bin = target_dir.join(USER_TARGET).join("release");
    let elf = fs::read(bin.join("root")).expect("user ELF");
    fs::write(out.join("root.img"), flatten(&elf)).unwrap();

    let programs: Vec<(&str, Vec<u8>)> = PROGRAMS.iter().map(|&p| (p, fs::read(bin.join(p)).expect("program ELF"))).collect();
    fs::write(out.join("archive.img"), archive(&programs, 8)).unwrap();

    // The disk image (milestone 7; writable since direction 13). It goes
    // next to the kernel builds, where xtask and the cargo runner pass it
    // to QEMU.
    let mut files: Vec<(&str, Vec<u8>)> = DISK_PROGRAMS.iter().map(|&p| (p, fs::read(bin.join(p)).expect("program ELF"))).collect();
    files.push(("readme", README.to_vec()));
    // The web server's files (direction 9b), in the directory `www`.
    let mut www: Vec<(String, Vec<u8>)> = fs::read_dir(dir.join("../www"))
        .map(|d| d.flatten().filter(|e| e.path().is_file()).map(|e| (format!("www/{}", e.file_name().to_string_lossy()), fs::read(e.path()).unwrap())).collect())
        .unwrap_or_default();
    // Web server step 6: a 1 MiB file to serve by reference, made here so
    // the repository need not hold it (xtask's raw-large test builds the
    // same bytes to check against).
    www.push(("www/large.txt".into(), large_file()));
    www.sort();
    for (name, _) in &www {
        assert!(abi::disk::valid_path(name.as_bytes()), "{name}: not a valid disk path (names of 1 to 32 bytes, no spaces)");
    }
    files.extend(www.iter().map(|(n, b)| (n.as_str(), b.clone())));
    // SSH design, step 5: the host key goes to the kernel, never to the
    // disk; the public keys allowed to log in go to the disk.
    let (host_seed, authorized, accounts) = keys::make(&dir.join("../target"));
    fs::write(out.join("secrets.img"), host_seed).unwrap();
    files.push(("authorized_keys", authorized));
    files.push(("accounts", accounts));
    // Named links, step 3: the instances this build's instances trust.
    files.push(("peers", keys::make_link(&dir.join("../target"))));
    let disk = dir.join("../target/disk.img");
    fs::create_dir_all(disk.parent().unwrap()).unwrap();
    // Direction 13: the writable file system's format (`abi::disk`), on a
    // 16 MiB image so there is room to write.
    let mut img = vec![0u8; abi::disk::IMAGE_SECTORS as usize * abi::disk::SECTOR];
    let list: Vec<(&[u8], &[u8])> = files.iter().map(|(n, d)| (n.as_bytes(), d.as_slice())).collect();
    assert!(abi::disk::format(&mut img, &list), "the disk files do not fit the disk image");
    fs::write(disk, img).unwrap();
}

const USER_CRATES: &[&str] = &["stage-root", "stage-console", "stage-shell", "stage-blk", "stage-fs", "stage-hello", "stage-net", "stage-tcpip", "stage-echod", "stage-inetd", "stage-httpd", "stage-rng", "stage-entropy", "stage-sshkeys", "stage-cryptobench", "stage-telnetd", "stage-sshd", "stage-bridge", "stage-spew", "stage-primes", "stage-pprimes", "stage-notes", "stage-nc", "stage-ping", "stage-burn", "stage-gpu", "stage-input", "stage-compositor", "stage-winapp", "stage-term", "stage-plugin", "stage-clock", "stage-monitor", "stage-editor", "stage-gallery", "stage-amqpd", "stage-amqpcat", "stage-checksum", "stage-migrant", "stage-users"];
/// Programs packed into the initial archive.
const PROGRAMS: &[&str] = &["console", "shell", "blk", "fs", "net", "tcpip", "echod", "inetd", "httpd", "rng", "entropy", "sshkeys", "cryptobench", "telnetd", "sshd", "bridge", "gpu", "input", "compositor", "winapp", "plugin", "users"];
/// Programs on the disk image.
const DISK_PROGRAMS: &[&str] = &["hello", "spew", "primes", "pprimes", "notes", "nc", "ping", "burn", "clock", "term", "monitor", "editor", "gallery", "amqpd", "amqpcat", "checksum", "migrant"];
const README: &[u8] = b"Stage disk image: programs the shell can start with `run <name>`.\n";

/// The layout of `abi::ArchiveHeader` and `abi::ArchiveEntry`, with each
/// file starting at a multiple of `align`.
fn archive(files: &[(&str, Vec<u8>)], align: usize) -> Vec<u8> {
    let mut a = Vec::new();
    a.extend_from_slice(b"STAGEARC");
    a.extend_from_slice(&(files.len() as u64).to_le_bytes());
    let mut offset = (16 + 32 * files.len()).next_multiple_of(align);
    for (name, data) in files {
        let mut n = [0u8; 16];
        n[..name.len()].copy_from_slice(name.as_bytes());
        a.extend_from_slice(&n);
        a.extend_from_slice(&(offset as u64).to_le_bytes());
        a.extend_from_slice(&(data.len() as u64).to_le_bytes());
        offset += data.len().next_multiple_of(align);
    }
    a.resize(a.len().next_multiple_of(align), 0);
    for (_, data) in files {
        a.extend_from_slice(data);
        a.resize(a.len().next_multiple_of(align), 0);
    }
    a
}

fn u16_at(b: &[u8], o: usize) -> u64 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap()) as u64
}
fn u32_at(b: &[u8], o: usize) -> u64 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Lay out the PT_LOAD segments of a 64-bit little-endian ELF as one flat
/// image starting at IMAGE_BASE.
fn flatten(elf: &[u8]) -> Vec<u8> {
    assert_eq!(&elf[..4], b"\x7fELF", "not an ELF file");
    assert_eq!(elf[4], 2, "not a 64-bit ELF");
    let (phoff, phentsize, phnum) = (u64_at(elf, 0x20), u16_at(elf, 0x36), u16_at(elf, 0x38));
    let mut img = Vec::new();
    for i in 0..phnum {
        let ph = (phoff + i * phentsize) as usize;
        if u32_at(elf, ph) != 1 {
            continue; // not PT_LOAD
        }
        let (off, vaddr, filesz) = (u64_at(elf, ph + 8), u64_at(elf, ph + 16), u64_at(elf, ph + 32));
        assert!(vaddr >= IMAGE_BASE, "segment below IMAGE_BASE");
        let start = (vaddr - IMAGE_BASE) as usize;
        let end = start + filesz as usize;
        if img.len() < end {
            img.resize(end, 0);
        }
        img[start..end].copy_from_slice(&elf[off as usize..(off + filesz) as usize]);
    }
    assert_eq!(&img[..8], b"STAGEIMG", "user image does not start with its header");
    img
}

/// `www/large.txt`: 16,384 lines of 64 bytes, each its line number.
fn large_file() -> Vec<u8> {
    (0..16384).flat_map(|k| format!("{k:063}\n").into_bytes()).collect()
}
