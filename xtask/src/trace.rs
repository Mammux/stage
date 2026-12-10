//! Reading the kernel event trace (milestone 8).
//!
//! The kernel prints `TRACE seq cause sender target reply tag answers data0`
//! lines (hex) on `#dump`, plus `TRACE NAME who name` for its own actors.
//! User actors are named from their debug output: a line `[dD.aI] name: ...`
//! names actor I of domain D. Tags are hashes; their names are recovered by
//! hashing every `tag!("...")` in the sources.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

pub const IRQ: u64 = u64::MAX;

#[derive(Clone, Copy, Debug)]
pub struct Event {
    pub seq: u64,
    pub cause: u64,
    pub sender: u64,
    pub target: u64,
    pub reply: u64,
    pub tag: u64,
    pub answers: u64,
    pub data0: u64,
}

pub struct Trace {
    pub events: Vec<Event>,
    names: HashMap<u64, String>,
    tags: HashMap<u64, String>,
}

/// Every `tag!("name")` under the given source directories, by hash.
fn tag_names(root: &Path) -> HashMap<u64, String> {
    let mut tags = HashMap::new();
    let mut stack: Vec<_> = ["kernel/src", "user"].iter().map(|d| root.join(d)).collect();
    while let Some(p) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&p) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                if !path.ends_with("target") {
                    stack.push(path);
                }
            } else if path.extension().is_some_and(|x| x == "rs") {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                for part in text.split("tag!(\"").skip(1) {
                    if let Some(name) = part.split('"').next() {
                        tags.insert(abi::tag_of(name), name.to_string());
                    }
                }
            }
        }
    }
    tags
}

fn hex(s: &str) -> Option<u64> {
    u64::from_str_radix(s, 16).ok()
}

pub fn parse(out: &str, root: &Path) -> Trace {
    let mut events = Vec::new();
    let mut names = HashMap::new();
    for line in out.lines() {
        let line = line.trim_end_matches('\r');
        // `[hN] TRACE ...` from the kernel.
        if let Some(rest) = line.split_once("] TRACE ").map(|(_, r)| r) {
            let f: Vec<&str> = rest.split_whitespace().collect();
            if f.first() == Some(&"NAME") && f.len() >= 3 {
                if let Some(w) = hex(f[1]) {
                    names.insert(w, f[2].to_string());
                }
            } else if f.len() == 8 {
                let v: Vec<u64> = f.iter().filter_map(|x| hex(x)).collect();
                if v.len() == 8 {
                    events.push(Event {
                        seq: v[0],
                        cause: v[1],
                        sender: v[2],
                        target: v[3],
                        reply: v[4],
                        tag: v[5],
                        answers: v[6],
                        data0: v[7],
                    });
                }
            }
            continue;
        }
        // `[hN] [dD.aI] name: ...` from a user actor.
        if let Some(i) = line.find("] [d") {
            let rest = &line[i + 4..];
            if let Some((id, msg)) = rest.split_once("] ") {
                if let (Some((d, a)), Some((name, _))) = (id.split_once(".a"), msg.split_once(": ")) {
                    if let (Ok(d), Ok(a)) = (d.parse::<u64>(), a.parse::<u64>()) {
                        if !name.contains(' ') {
                            names.entry((d << 32) | a).or_insert_with(|| name.to_string());
                        }
                    }
                }
            }
        }
    }
    Trace { events, names, tags: tag_names(root) }
}

impl Trace {
    pub fn who(&self, w: u64) -> String {
        if w == IRQ {
            return "interrupt".into();
        }
        let (d, a) = (w >> 32, w & 0xffff_ffff);
        match self.names.get(&w) {
            Some(n) if d == 0 => n.clone(),
            Some(n) => format!("{n} (d{d}.a{a})"),
            None if d == 0 => format!("kernel a{a}"),
            None => format!("d{d}.a{a}"),
        }
    }

    pub fn tag(&self, t: u64) -> String {
        self.tags.get(&t).cloned().unwrap_or_else(|| format!("{t:x}"))
    }

    /// One line: `sender -> target #tag(data0)`.
    pub fn describe(&self, e: &Event) -> String {
        let tag = self.tag(e.tag);
        let arg = match tag.as_str() {
            "byte" => match e.data0 as u8 {
                b'\r' => "'\\r'".to_string(),
                b if b.is_ascii_graphic() || b == b' ' => format!("'{}'", b as char),
                b => format!("{b}"),
            },
            "notify" => format!("bits {:#x}", e.data0),
            _ => format!("{}", e.data0),
        };
        let reply = if e.reply != 0 { format!(", reply to {}", self.who(e.reply)) } else { String::new() };
        format!("{} -> {} #{}({}){}", self.who(e.sender), self.who(e.target), tag, arg, reply)
    }

    fn index(&self) -> HashMap<u64, usize> {
        self.events.iter().enumerate().map(|(i, e)| (e.seq, i)).collect()
    }

    /// The causal chain that ends at event `end`, oldest first. Each step
    /// goes to the request a reply answers if it is one (so a reply that
    /// comes back after a device interrupt stays tied to its request), and
    /// otherwise to the message whose handler made the send.
    pub fn chain(&self, end: usize) -> Vec<usize> {
        let idx = self.index();
        let mut out = vec![end];
        let mut e = self.events[end];
        while out.len() < 10_000 {
            let prev = [e.answers, e.cause].into_iter().filter(|&s| s != 0).find_map(|s| idx.get(&s).copied());
            match prev {
                Some(p) => {
                    out.push(p);
                    e = self.events[p];
                }
                None => break,
            }
        }
        out.reverse();
        out
    }

    /// The last event with tag `name`.
    pub fn last(&self, name: &str) -> Option<usize> {
        let t = abi::tag_of(name);
        self.events.iter().rposition(|e| e.tag == t)
    }

    /// Graphviz: one node per event, `cause` edges solid, `answers` edges
    /// dashed, the events of `highlight` in red. Grouped by hart.
    pub fn dot(&self, highlight: &[usize]) -> String {
        let idx = self.index();
        let mut s = String::from("digraph trace {\n  rankdir=TB;\n  node [shape=box, fontname=\"monospace\", fontsize=10];\n");
        let mut harts: Vec<u64> = self.events.iter().map(|e| e.seq >> 56).collect();
        harts.sort();
        harts.dedup();
        for h in harts {
            let _ = writeln!(s, "  subgraph cluster_h{h} {{ label=\"hart {h}\";");
            for (i, e) in self.events.iter().enumerate().filter(|(_, e)| e.seq >> 56 == h) {
                let color = if highlight.contains(&i) { ", color=red, penwidth=2" } else { "" };
                let _ = writeln!(s, "    e{i} [label=\"{}\"{color}];", self.describe(e).replace('\\', "\\\\").replace('"', "\\\""));
            }
            s.push_str("  }\n");
        }
        for (i, e) in self.events.iter().enumerate() {
            if let Some(&c) = idx.get(&e.cause) {
                let _ = writeln!(s, "  e{c} -> e{i};");
            }
            if let Some(&c) = idx.get(&e.answers) {
                let _ = writeln!(s, "  e{c} -> e{i} [style=dashed, label=\"answers\"];");
            }
        }
        s.push_str("}\n");
        s
    }

    /// Graphviz of just the events in `chain`, with the hart of each.
    pub fn chain_dot(&self, chain: &[usize]) -> String {
        let mut s = String::from("digraph chain {\n  rankdir=TB;\n  node [shape=box, fontname=\"monospace\", fontsize=10];\n");
        for (k, &i) in chain.iter().enumerate() {
            let e = &self.events[i];
            let label = format!("h{}: {}", e.seq >> 56, self.describe(e)).replace('\\', "\\\\").replace('"', "\\\"");
            let _ = writeln!(s, "  e{i} [label=\"{label}\"];");
            if k > 0 {
                let p = chain[k - 1];
                let style = if e.answers == self.events[p].seq { " [style=dashed, label=\"answers\"]" } else { "" };
                let _ = writeln!(s, "  e{p} -> e{i}{style};");
            }
        }
        s.push_str("}\n");
        s
    }

    /// Chrome/Perfetto trace JSON: one track per hart, events ordered by
    /// their per-hart counter (there is no global clock), and flow arrows
    /// for the causal edges.
    pub fn perfetto(&self) -> String {
        let idx = self.index();
        let mut parts = Vec::new();
        let ts = |e: &Event| (e.seq & 0x00ff_ffff_ffff_ffff) as f64;
        for (i, e) in self.events.iter().enumerate() {
            let name = self.describe(e).replace('\\', "\\\\").replace('"', "\\\"");
            parts.push(format!(
                "{{\"name\":\"{name}\",\"ph\":\"X\",\"ts\":{},\"dur\":0.5,\"pid\":1,\"tid\":{},\"args\":{{\"seq\":\"{:x}\"}}}}",
                ts(e),
                e.seq >> 56,
                e.seq
            ));
            for (k, c) in [e.cause, e.answers].into_iter().enumerate() {
                if let Some(&p) = idx.get(&c) {
                    let src = self.events[p];
                    let id = i * 2 + k;
                    parts.push(format!("{{\"name\":\"cause\",\"cat\":\"flow\",\"ph\":\"s\",\"id\":{id},\"ts\":{},\"pid\":1,\"tid\":{}}}", ts(&src), src.seq >> 56));
                    parts.push(format!(
                        "{{\"name\":\"cause\",\"cat\":\"flow\",\"ph\":\"f\",\"bp\":\"e\",\"id\":{id},\"ts\":{},\"pid\":1,\"tid\":{}}}",
                        ts(e),
                        e.seq >> 56
                    ));
                }
            }
        }
        format!("{{\"traceEvents\":[\n{}\n]}}\n", parts.join(",\n"))
    }
}

/// The milestone 8 check: the chain that ends with the reply of `run hello`
/// (`#exited` to the shell) starts at a UART interrupt delivered to the
/// console driver and passes through a disk read. Returns the chain as text.
pub fn check_run_chain(t: &Trace) -> Result<String, String> {
    let end = t.last("exited").ok_or("no #exited event in the trace")?;
    let chain = t.chain(end);
    let first = t.events[chain[0]];
    let text: Vec<String> = chain.iter().map(|&i| format!("  {}", t.describe(&t.events[i]))).collect();
    let text = text.join("\n");
    if first.sender != IRQ || !t.who(first.target).starts_with("console") {
        return Err(format!("the chain does not start at the UART interrupt:\n{text}"));
    }
    let disk = chain.iter().any(|&i| {
        let e = t.events[i];
        t.tag(e.tag) == "read" && t.who(e.target).starts_with("blk")
    });
    if !disk {
        return Err(format!("the chain has no disk read:\n{text}"));
    }
    if !t.who(t.events[end].target).starts_with("shell") {
        return Err(format!("the chain does not end at the shell:\n{text}"));
    }
    Ok(text)
}
