# Design documents

Stage's design lives in Claude Docs outside this repository. The design
document is the specification: what Stage should be and why. The docs in
this repository describe what is built. When the two differ, the
difference is either a bug or a recorded decision (see
[milestones](milestones.md)).

| Document | Role | Status |
|---|---|---|
| [Actor OS on RISC-V — Rust design document](https://claude.ai/artifact/CNvKymqLpnhQCXRiTGpkAV) | The specification: goals, data structures, send path, system calls, protocols, milestones, "Beyond milestone 8" | Living; carries status notes for what is built |
| [Stage design review](https://claude.ai/artifact/61V6nRs1YCm9xao66AWTbg) | Changes A to F, after design doc revision 15 | All adopted 2026-12-09 and folded into the design doc ([log](design-review-1.md)) |
| [Stage design review 2: after milestone 8](https://claude.ai/artifact/23UUGQNnECCZcEp6oSgGCV) | Changes G to M, of the code at 0b4300e | Recommended changes adopted 2026-12-10, built in PRs 11 and 12 ([log](design-review-2.md)) |
| [Stage web server for thousands of connections](https://claude.ai/artifact/QZ8U6n9D8DibnQYhjdDqZ8) | Direction 9b: sharded stack, socket rings, httpd | Adopted 2026-12-10, built in PR 17 ([log](web-server-steps.md)) |
| [Stage SSH server design](https://claude.ai/artifact/2G3Y8Dxm51jRkCoT5KRPqZ) | Telnet and SSH, session shells, profiles | Built in PR 19 ([log](ssh-steps.md)) |
| [Typed protocols plan](https://claude.ai/artifact/KiZgtf7iqrgsLEqTmf54JR) | `messages!` tables, typed clients, `rt::exec::call` | Built in PRs 25 and 26 |
| [Stage networked messages: bridges and proxies](https://claude.ai/artifact/VQh5aNm8KZtYBGJ9aSdtsk) | Messages between instances: a bridge per TCP link, proxies, registry, credit | Recommended option chosen 2026-12-13; built in PR 29 |
| [Stage: running programs across linked instances](https://claude.ai/artifact/67BXb9SnkHDJfwYgmkeTgS) | `run beta:hello` (remote load) and `beta:run hello` (remote run): runners, console relay, budgets, link loss | Recommended options chosen 2026-12-15 |
| [Stage GUI: compositor, surfaces and windows](https://claude.ai/artifact/5yxmaeiPtk5ozoA2EKFcPC) | virtio-gpu and input drivers, compositor, windows as capabilities, `rt::gfx` | Adopted 2026-12-13; steps 1 to 4 built in PR 30, step 5 in PR 31 |
| [Stage remote windows: graphical apps over the link](https://claude.ai/artifact/97QqSAdb5BTtRHEMckxQzk) | `beta:run clock` showing on alpha: list windows drawn from draw lists, the `Draw` trait, a display passed with a remote run | Display lists chosen over pixel forwarding 2026-12-16 |
| [Stage AMQP server design](https://claude.ai/artifact/S752ttTkYEryjTbRjpyhmH) | `amqpd`, an AMQP 0-9-1 broker: actors, the shared message store, flow control, the `listen(PORT)` grant, Stage-native clients | `listen(PORT)` chosen over a root-started service and native clients added 2026-12-21; built in seven steps ([subsystems/amqp.md](../subsystems/amqp.md) lists where the build differs) |

The links open for people the documents are shared with. Everything a
contributor needs to work on the code is in this repository.
