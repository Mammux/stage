//! SSH keys made at build time (SSH design, step 5).
//!
//! In `target/ssh/`, each made once and kept, so fingerprints stay the same
//! across builds and nothing secret is committed:
//!
//! - `host_ed25519.seed`: the host key's 32-byte private seed. It goes into
//!   the kernel as `secrets.img`, which the kernel copies into one page of
//!   the root domain; the root actor hands it to `sshkeys` and wipes it.
//! - `ssh_host_ed25519_key.pub` and `known_hosts`, for clients on the host.
//! - `id_test_admin`, `id_test_user` (and `.pub`): OpenSSH private keys for
//!   `cargo xtask test`, with profile admin and user.
//! - `authorized_keys`: the test keys, plus the lines of `$STAGE_SSH_KEYS`
//!   (a file of public keys) or else `~/.ssh/id_ed25519.pub`. It goes on
//!   the disk image as `authorized_keys`.

use std::fs;
use std::path::Path;

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(data: &[u8]) -> String {
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

fn string(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(&(s.len() as u32).to_be_bytes());
    out.extend_from_slice(s);
}

fn random(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    // The operating system's generator, wherever the build runs (Linux,
    // macOS, Windows): getrandom picks the right call.
    getrandom::fill(&mut b).expect("random bytes for an SSH key");
    b
}

fn write_private(path: &Path, data: &[u8]) {
    fs::write(path, data).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// A 32-byte seed kept in `dir/name.seed`, made once.
fn seed(dir: &Path, name: &str) -> [u8; 32] {
    let path = dir.join(format!("{name}.seed"));
    if let Ok(s) = fs::read(&path) {
        if let Ok(s) = <[u8; 32]>::try_from(s.as_slice()) {
            return s;
        }
    }
    let s: [u8; 32] = random(32).try_into().unwrap();
    write_private(&path, &s);
    s
}

/// The SSH wire form of an Ed25519 public key.
pub fn blob(public: &[u8; 32]) -> Vec<u8> {
    let mut b = Vec::new();
    string(&mut b, b"ssh-ed25519");
    string(&mut b, public);
    b
}

fn public_line(public: &[u8; 32], comment: &str) -> String {
    format!("ssh-ed25519 {} {comment}", base64(&blob(public)))
}

/// An unencrypted OpenSSH private key file ("openssh-key-v1").
fn openssh_private(seed: &[u8; 32], comment: &str) -> String {
    let public = sshcrypto::ed25519::public(seed);
    let mut k = b"openssh-key-v1\0".to_vec();
    string(&mut k, b"none");
    string(&mut k, b"none");
    string(&mut k, b"");
    k.extend_from_slice(&1u32.to_be_bytes());
    string(&mut k, &blob(&public));
    let mut p = Vec::new();
    let check = random(4);
    p.extend_from_slice(&check);
    p.extend_from_slice(&check);
    string(&mut p, b"ssh-ed25519");
    string(&mut p, &public);
    let mut both = seed.to_vec();
    both.extend_from_slice(&public);
    string(&mut p, &both);
    string(&mut p, comment.as_bytes());
    let mut pad = 1u8;
    while p.len() % 8 != 0 {
        p.push(pad);
        pad += 1;
    }
    string(&mut k, &p);
    let b = base64(&k);
    let mut s = String::from("-----BEGIN OPENSSH PRIVATE KEY-----\n");
    for line in b.as_bytes().chunks(70) {
        s.push_str(std::str::from_utf8(line).unwrap());
        s.push('\n');
    }
    s.push_str("-----END OPENSSH PRIVATE KEY-----\n");
    s
}

/// Make or reuse the keys; returns the host seed, `authorized_keys` and
/// the `accounts` file.
pub fn make(target: &Path) -> ([u8; 32], Vec<u8>, Vec<u8>) {
    println!("cargo:rerun-if-env-changed=STAGE_SSH_KEYS");
    let dir = target.join("ssh");
    fs::create_dir_all(&dir).unwrap();
    let host = seed(&dir, "host_ed25519");
    let host_pub = sshcrypto::ed25519::public(&host);
    fs::write(dir.join("ssh_host_ed25519_key.pub"), public_line(&host_pub, "stage-host") + "\n").unwrap();
    // QEMU forwards the guest's port to 127.0.0.1; xtask passes the port.
    fs::write(dir.join("known_hosts"), format!("[127.0.0.1]:* {}\n", public_line(&host_pub, "stage-host"))).unwrap();

    let mut auth = String::from("# Public keys allowed to log in to Stage. Option: stage-profile=admin|user (default user).\n");
    let mut accounts = String::from("# Stage accounts: NAME ROLE PUBLIC_KEY_HEX (role: user|admin).\n");
    for (name, profile) in [("test_admin", "admin"), ("test_user", "user")] {
        let s = seed(&dir, name);
        let file = dir.join(format!("id_{name}"));
        if !file.exists() {
            write_private(&file, openssh_private(&s, &format!("stage-{name}")).as_bytes());
        }
        let public = sshcrypto::ed25519::public(&s);
        let line = public_line(&public, &format!("stage-{name}"));
        fs::write(dir.join(format!("id_{name}.pub")), line.clone() + "\n").unwrap();
        auth.push_str(&format!("stage-profile={profile} {line}\n"));
        let account = match name {
            "test_admin" => "admin",
            _ => "alice",
        };
        let hex: String = public.iter().map(|b| format!("{b:02x}")).collect();
        accounts.push_str(&format!("{account} {profile} {hex}\n"));
    }
    // A key that is not allowed in, for the refusal test.
    let s = seed(&dir, "test_stranger");
    let file = dir.join("id_test_stranger");
    if !file.exists() {
        write_private(&file, openssh_private(&s, "stage-test_stranger").as_bytes());
    }
    let own = std::env::var("STAGE_SSH_KEYS").ok().map(Into::into).or_else(|| std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).ok().map(|h| Path::new(&h).join(".ssh").join("id_ed25519.pub")));
    if let Some(path) = own {
        println!("cargo:rerun-if-changed={}", path.display());
        if let Ok(text) = fs::read_to_string(&path) {
            for l in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
                // Your own keys log in as admin unless they say otherwise.
                if !l.starts_with("stage-profile=") {
                    auth.push_str("stage-profile=admin ");
                }
                auth.push_str(l);
                auth.push('\n');
            }
        }
    }
    fs::write(dir.join("authorized_keys"), &auth).unwrap();
    fs::write(dir.join("accounts"), &accounts).unwrap();
    (host, auth.into_bytes(), accounts.into_bytes())
}

/// Names that get a link host key at every build; `STAGE_LINK_NAMES`
/// (comma-separated, which xtask sets for `name=`) adds more.
const LINK_NAMES: &[&str] = &["alpha", "beta", "gamma", "delta"];

/// Link host keys (named links, step 3), in `target/link/`: `NAME.seed`
/// for each name, made once and kept, `ca/ca.seed` for the build's CA, and
/// `untrusted/mallory.seed`, a key no instance trusts, for the refusal
/// test. Returns `peers` for the disk: a `ca HEX` line followed by
/// `NAME HEX sig=HEX run cpu_ms=10000 pages=1024 kmem=262144` (the Ed25519
/// public key, CA certificate and policy) for every seed in
/// `target/link/`, so every instance from this build trusts the others and
/// may run default-budget programs. xtask passes an instance its seed as
/// `linkkey=HEX` at boot.
pub fn make_link(target: &Path) -> Vec<u8> {
    println!("cargo:rerun-if-env-changed=STAGE_LINK_NAMES");
    let dir = target.join("link");
    fs::create_dir_all(dir.join("untrusted")).unwrap();
    let extra = std::env::var("STAGE_LINK_NAMES").unwrap_or_default();
    let ok = |n: &str| !n.is_empty() && n.len() <= 16 && n.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-');
    for name in LINK_NAMES.iter().copied().chain(extra.split(',').map(str::trim).filter(|n| ok(n))) {
        seed(&dir, name);
    }
    seed(&dir.join("untrusted"), "mallory");
    let ca_dir = dir.join("ca");
    fs::create_dir_all(&ca_dir).unwrap();
    let ca_seed = seed(&ca_dir, "ca");
    let ca_public = sshcrypto::ed25519::public(&ca_seed);
    let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".seed").map(String::from))
        .filter(|n| ok(n))
        .collect();
    names.sort();
    let mut peers = format!(
        "# Instances this one links with: CA public key, then name, Ed25519 public key (hex), CA cert, and policy.\n# Policy: run|no-run cpu_ms=N pages=N kmem=N (defaults: run 10000 1024 262144).\nca {}\n",
        hex(&ca_public)
    );
    for name in names {
        let public = sshcrypto::ed25519::public(&seed(&dir, &name));
        let cert = sshcrypto::link::certify(&ca_seed, name.as_bytes(), &public);
        peers.push_str(&format!(
            "{name} {} sig={} run cpu_ms=10000 pages=1024 kmem=262144\n",
            hex(&public),
            hex(&cert)
        ));
    }
    peers.into_bytes()
}
