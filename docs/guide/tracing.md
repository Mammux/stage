# Tracing

The kernel can record every message send as an event: who sent what to
whom, which message caused it, and which request a reply answers. From
that you get the causal chain behind any answer, across actors, domains,
harts and device interrupts.

## From the shell

```
stage> trace on
stage> run hello
stage> trace off
stage> trace dump
```

`trace dump` prints every hart's log on the console once the console
has written everything else. Boot with `trace=on` to record from the
start. Logs grow in 4,096-event chunks, so a long run keeps every event.
`trace filter dD.aI` records only events where that actor is the sender,
target or reply target (`-dD.aI` removes it; `trace filter clear` clears
the filter). Actor numbers are the `dD.aI` labels in dumps and
`[dD.aI]` debug lines.

## Live, in a window

In the terminal window (`cargo xtask run --gui`), `run monitor &` opens
the system monitor: each hart's load, the busiest domains with their
mailboxes, CPU, budgets and what each program was granted by its
manifest, and the messages per second between domains,
counted from the same rings once a second. It turns recording on if it
is off. Its capability to the trace service only reads: it cannot stop,
dump or clear the trace.

## As graphs

`cargo xtask trace` boots the shell with tracing on, types `run hello`
(or `--input "..."`), dumps the trace and writes:

* `target/trace.dot`: Graphviz, a cluster per hart, cause edges solid,
  answer edges dashed and the final chain in red;
* `target/trace-chain.dot`: just that chain;
* `target/trace.json`: for [Perfetto](https://ui.perfetto.dev).

It also prints the chain that ends at the last reply:

```
interrupt -> console (d2.a9) #notify(bits 0x1)
console (d2.a9) -> shell (d3.a10) #byte('\r')
shell (d3.a10) -> root (d1.a7) #run(0), reply to shell (d3.a10)
root (d1.a7) -> fs (d5.a12) #open(0), reply to root (d1.a7)
fs (d5.a12) -> root (d1.a7) #file(0)
root (d1.a7) -> fs (d5.a12) #read(0), reply to root (d1.a7)
fs (d5.a12) -> blk (d4.a11) #read(1), reply to root (d1.a7)
blk (d4.a11) -> root (d1.a7) #done(0)
...                                 (more 2 KiB reads)
root (d1.a7) -> spawn #domain(0), reply to root (d1.a7)
spawn -> root (d1.a7) #domain(0)
root (d1.a7) -> spawn #actor(1048576), reply to root (d1.a7)
spawn -> root (d1.a7) #actor(0)
root (d1.a7) -> hello (d6.a13) #start(0), reply to shell (d3.a10)
hello (d6.a13) -> shell (d3.a10) #exited(0)
```

`dD.aI` names domain D and actor I. Tag names are recovered from the
sources, and user actors are named from their log lines.

How the trace is recorded is in [subsystems/trace.md](../subsystems/trace.md).
