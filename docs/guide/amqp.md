# The AMQP broker

`amqpd` is a small AMQP 0-9-1 broker: exchanges, queues and
acknowledgements for clients on the host and for Stage programs.
Durable exchanges, queues, bindings and persistent messages survive a
broker restart in `data/amqpd/state`; everything else is in memory. How
it works inside is in [subsystems/amqp.md](../subsystems/amqp.md); what
it leaves out is in [TODO.md](../../TODO.md#amqp).

## Starting it

In the shell:

```
stage> run amqpd &
amqpd: listening on tcp port 5672
```

Its manifest grants it `listen 5672` and `provide amqp`, as root's log
line `root: run amqpd: grants console workers timer data listen 5672
provide amqp` says. Without a users file it lets `guest` in with
password `guest`. To set users, write `data/amqpd/users`, one
`NAME PASSWORD` a line (`#` starts a comment), and start it again:

```
stage> write data/amqpd/users alice secret
stage> run amqpd &
amqpd: 1 user(s) in data/amqpd/users
```

## Connecting a client from the host

`cargo xtask run` forwards host port 5560 to the guest's 5672 (the base
port plus 5, see [networking](networking.md)). Any AMQP 0-9-1 client
works; with Python's `pika`:

```python
import pika
c = pika.BlockingConnection(pika.ConnectionParameters("127.0.0.1", 5560))
ch = c.channel()
ch.queue_declare("hello")
ch.basic_publish("", "hello", b"hi from the host")
method, props, body = ch.basic_get("hello", auto_ack=True)
print(body)
```

What it supports: `direct`, `fanout` and `topic` exchanges; exclusive,
auto-delete and server-named queues; durable exchanges, queues and
bindings and persistent messages (delivery mode 2); `basic.qos` (a
message count), `consume`, `get`, `ack`, `nack`, `reject`, `recover`;
`mandatory` (a message no queue takes comes back with 312); publisher
confirms; heartbeats. Bodies of up to 64 KiB. Sixteen clients at once; a
seventeenth is closed at once.

## Durability

A durable exchange, queue or binding and a persistent message routed to
a durable queue are saved to `data/amqpd/state`. Declare with
`durable=True` and publish with delivery mode 2, for example with
`pika`:

```python
ch.exchange_declare("jobs", "topic", durable=True)
ch.queue_declare("work", durable=True)
ch.queue_bind("work", "jobs", "a.#")
ch.basic_publish("jobs", "a.b", b"hi", properties=pika.BasicProperties(delivery_mode=2))
```

A durable queue cannot be exclusive or auto-delete (`PRECONDITION_FAILED`
/ 406). Non-durable objects and non-persistent messages, even in a
durable queue, are lost on a restart. A persistent message taken but not
acknowledged comes back queued and marked redelivered. A confirmation (or
other answer) that depends on a durable change arrives after the snapshot
containing it has been committed; `ack` and `nack` are one-way and start
a snapshot in the background. Damaged state is reported and starts the
broker empty.

## Using it from a program

A disk program whose manifest asks for `service("amqp")` gets a session
of the running broker. Root asks `amqpd` for it when it starts the
program; if `amqpd` is not running, the program does not start:

```
stage> run amqpcat get q
run: service amqp not running
```

`user/amqpcat` is the example:

```
stage> run amqpcat pub jobs 3 hello      # declare jobs, publish "hello" 3 times
amqpcat: published 3 message(s) of 5 bytes to jobs (3 queued)
stage> run amqpcat get jobs              # take one
amqpcat: 5 bytes, 2 left: hello
stage> run amqpcat sub jobs 2            # consume 2, acknowledging each
amqpcat: consuming from jobs
amqpcat: 2 message(s), 10 bytes, sum 1064, 0 redelivered
```

`run amqpcat pub QUEUE N #SIZE` publishes bodies of SIZE bytes, and
`run amqpcat sub QUEUE N crash` crashes after N messages without
acknowledging them, so the broker gives them to the next consumer.

In code, `caps.amqp()` gives an `rt::amqp::Amqp`, whose requests are
`async`; messages wait in an `rt::amqp::Inbox` until a task takes them:

```rust
static mut INBOX: rt::amqp::Inbox<{ rt::amqp::INBOX }> = rt::amqp::Inbox::new();

// In the handler, before caps.take(d):
if inbox().take(d) { exec().notify(NEWS); return; }

// In a task:
let amqp = caps().amqp().unwrap();
inbox().attach(&amqp);
amqp.declare_queue(b"jobs", rt::amqp::QUEUE_DURABLE).await?;
amqp.publish_persistent(b"", b"jobs", b"hello", false).await?;   // answered once committed
amqp.consume(b"jobs", 16, false).await?;              // at most 16 unacknowledged
loop {
    let Some(m) = inbox().next(&mut buf) else { rt::exec::notified(NEWS).await; continue };
    // buf[..m.length] is the body
    amqp.ack(m.tag, false);
}
```

A session is one channel. When the program ends, or calls
`amqp.bye().await`, its unacknowledged messages go back to their queues.
`declare_exchange_durable` and `publish_persistent` are the durable
variants; `QUEUE_DURABLE` is the queue flag. The reference is
[reference/rt.md](../reference/rt.md#the-amqp-broker-rtamqp).
