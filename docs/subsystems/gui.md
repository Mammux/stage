# The GUI: GPU, compositor and windows

For contributors working on `user/gpu`, the compositor and the GUI parts
of `rt` (`rt::gpu`, `rt::gfx`). The design, with the choices behind it,
is the GUI design document (see
[history/design-docs.md](../history/design-docs.md)). How to see the
screen is in [guide/getting-started.md](../guide/getting-started.md).

No kernel code is involved beyond finding the devices: the kernel looks
for a virtio GPU (device ID 16) and up to two virtio input devices
(ID 18) and hands their registers and IRQ lines to the root actor, after
the disk's, the network card's and the entropy device's. The `#boot`
message's `devices` word says which are there (`abi::boot`).

## The GPU driver (`user/gpu`)

A user-mode virtio-gpu driver for 2D resources only, set up by the root
actor like the other drivers (`#start`, `#grant`, `#init`).

* **Memory.** Twelve DMA pages hold the control queue and the cursor
  queue (16 descriptors each), two command slots with their answers, the
  cursor command and up to 2,048 backing entries. Four more hold the
  64 × 64 cursor image. The framebuffer is a buffer capability
  (`#alloc_buf`), so it is at most 2,048 pages
  (`abi::layout::BUF_MAX_PAGES`): 1280 × 1024 at 32 bits needs 1,280.
* **Set-up.** `#phys` gives the physical address of every page. The
  driver takes the size the boot asked for (`screen=WxH`, which root
  passes in `#init`; `cargo xtask run --gui` sets 1280x1024), else asks
  the device for the display mode (`GET_DISPLAY_INFO`; 1280 × 1024 if it
  reports none). QEMU's GTK window reports a size of its own, 640 × 480
  before the guest sets a mode, so `--gui` names one, and xtask opens GTK
  with `zoom-to-fit=off` so the window grows to the screen. It creates resource 1 in `B8G8R8X8`,
  attaches the framebuffer's pages as its backing (physically contiguous
  runs merged into one entry), sets it as scanout 0 and flushes it.
  Resource 2 is the cursor, an arrow drawn by the driver.
* **Requests** (`stage_protocols::gpu`, client `rt::gpu::Gpu`). `#mode`
  answers with the size, the stride and a writable second capability to
  the framebuffer (`#share(WRITE)`). `#flush(x, y, w, h)` puts two
  commands on the control queue, `TRANSFER_TO_HOST_2D` and
  `RESOURCE_FLUSH`, waits for the interrupt and answers `#ok`; a second
  `#flush` while one runs gets `#error(Full)`, as does a second `#mode`
  while one runs, but a `#mode` runs alongside a `#flush` (the root
  actor's tests ask for the mode while the compositor flushes). `#cursor(x, y, visible)`
  goes on the cursor queue with no answer: `UPDATE_CURSOR` when the
  cursor appears or disappears, and at most every 100 ms while it moves,
  `MOVE_CURSOR` otherwise. The repeats matter: QEMU's GTK window forgets
  the image after a grab and release (Ctrl+Alt+G) or a change of console
  and shows no pointer until the guest sends it again.
* **Tasks.** `#init`, `#mode` and `#flush` each run as an `rt::exec`
  task; a task waiting for the device waits for notification bit 0.

## The compositor (`user/compositor`)

Windows are capabilities. The compositor is one domain whose actors are
pinned to hart 0, so they never run at the same time and share the scene
(windows, stacking order, damage) without locks.

* **The core** is the compositor's first actor and also the display
  actor. The root actor registers a label (`#label(id[, remote])`, the
  name as payload, accepted only through its unbadged capability) and
  gives each program it starts a SEND capability to the core badged
  `1 << 63 | id` (`gui::display_for`). A remote label (a program on a
  linked instance, `gui::display_for_peer`) marks its windows for
  `rt::bridge::Push` event delivery.
* **`#window`** brings the app's read-only surface buffer and its event
  capability. The core checks that the buffer holds the frames, spawns a
  window actor (state = the window's number), mints a SEND-only
  capability to it badged with the number, drops its own, and answers
  `#window(id, x, y)`. Windows open down and to the right of the last.
* **`#listwindow`** (remote windows, below) opens a window whose layers
  the compositor allocates itself and draws from `#draw` commands.
* **A window actor** takes `#present`, `#move`, `#raise`, `#title`,
  `#ack` and, for a list window, `#draw`. When the app drops its window capability or its domain dies,
  the window actor gets `#unreferenced`: it drops the surface, the event
  capability and any unanswered present, damages the window's area and
  ends. No close protocol is needed.
* **Composition.** Requests add screen rectangles to the damage (one
  bounding rectangle) and send the core one `#compose`. The core latches
  the frame each pending `#present` named, redraws the damage back to
  front 96 rows per handler run (`#band` to itself), asks the GPU driver
  to `#flush` it, and then answers the presents it latched: the answer
  is the frame callback. Presents that arrive meanwhile wait for the
  next composition. The core never waits for an app; it draws each
  window's last presented frame. For the tests, `#sync` (the root
  actor's unbadged capability, one waiter at a time) is answered once
  nothing is left to draw, render or flush, so the framebuffer can be
  read.
* **Decorations.** Every window gets a 2-pixel border and a 20-pixel
  title bar, focused or not, with a close box. The title is the label,
  in its own colour, then the app's `#title`: an app cannot make its
  window look like another app's.

The colours are in `rt::display::theme`, which the tests compare pixels
with.

## Input (`user/input`)

One virtio-input driver per device, each in its own domain: QEMU's
keyboard and tablet. `#init` reads the device's name and, if it has
absolute axes (a pointer), their range from the configuration space, and
fills the event queue with 64 eight-byte buffers. Evdev events become
`#key(code, down)` (keys other than mouse buttons) and, at each
`EV_SYN`, one `#pointer(x, y, buttons)` with both axes scaled to
0..65536 (`stage_protocols::input`).

**Credit.** A driver may have 64 events unacknowledged; the compositor
returns credit with `#ack(16)`. Out of credit, the driver leaves key
events in the device's queue and folds pointer motion into the next
`#pointer`.

**In the compositor.** The root actor gives the compositor a capability
to each driver (`#input(k)`, for credit) and each driver a capability to
the compositor badged `INPUT | k`. Keys go to the focused window with
the shift, control, alt and AltGr (right Alt) state and, in bits 8 to
15 of the modifiers, the keyboard layout, which the root actor sends
the compositor as `#keymap` from the `keymap=` boot argument (`us`, the
default, or `no`). The pointer moves the GPU's cursor
plane, which needs no composition. A left click raises and focuses the
window under it; on the close box it sends `#close`, on the title bar it
starts a drag, in the surface it sends the click and keeps the pointer
for that window until the buttons are released. A click on the desktop
takes the focus away, and focus changes send `#focus(on)`.

**Event credit for apps.** An app may have 32 events outstanding and
returns credit with `#ack`. Without credit its key events are dropped
and counted (`#stats`), and its pointer motion waits as one event for
the next credit.

## Apps (`rt::display`, `user/winapp`)

`Surface::new` allocates a buffer of one or more frames in the app's
domain and shares it read-only; `Display::window` opens a window;
`Window::present(frame, damage)` returns once the frame is on screen,
when the other frame may be drawn. `Display::list_window` opens a list
window instead (below). `rt::keymap::Keys` turns key events into
characters in the layout they carry: US, or Norwegian with æøå, AltGr
symbols (`@ £ $ € { [ ] } µ`) and dead keys (`´`, `` ` ``, `¨`, `^` and `~` add an accent
to the next letter, or type themselves before Space or a letter that
takes none). `rt::display::ascii` is the old US-only map. `winapp` is the demos' app: a window of one
colour with its name, a line of the text typed into it and a mark where
it was last clicked.

## The terminal (`user/term`)

A window of up to 80 × 24 character cells running a shell. `term` is a
program on the disk, run like the clock (below): `run term &` in a
terminal opens another (`run term COLS ROWS &` for a smaller grid). At
boot (`gui=on`, `demo=term`) the root actor loads it from the disk
itself (`run::load_file`), asks the GPU driver for the mode and passes
as many cells as fit as its arguments (a `screen=` smaller than 80 × 24 cells
of 6 × 13 gets fewer), and keeps its
actor for `#screen`. Before it opens its window the terminal asks the
display for the screen's size (`#size`) and takes fewer cells than it
was asked for if the window would not fit: the compositor answers a
`#window` larger than the screen with `#error(BadAddr)`, which a bare
`run term` on a 640 × 480 screen used to get with the 8 × 16 font.

Besides what every graphical program gets, `setup_app` sends a
program whose manifest asks for `shells` (the terminal)
`#shells` (`program::Setup::Shells`): a root capability for asking for
shells, badged `ROOT_SHELLS`, and the program's own domain with SPAWN.
The terminal opens its window, then asks `#shell` with a capability to
itself (unbadged, GRANT) and that domain. The root actor
(`gui::shell_for`) loads a shell into a domain under the terminal's
(killing the terminal's domain ends its shell too), mints the
terminal's capability as the shell's `console`, `tty` and `report`
(badges `TERMINAL_TTY` and `TERMINAL_BYE`), wires it as a desktop shell
(`sessions::profile_shell`) and answers `#shell` with the shell.

* **Output.** `#write` text from the shell, and from programs it runs
  (they get the `tty`), goes into the grid, a character a cell: UTF-8
  text (a malformed sequence shows as U+FFFD, a character the font
  lacks as `?`), carriage return, newline (which also returns to the
  first column), backspace and tab. Basic ANSI CSI sequences move and
  position the cursor (`A` `B` `C` `D` `E` `F` `G` `H` `f`), erase the
  display or line (`J` `K`) and save or restore (`s` `u`). SGR (`m`)
  sets a cell's foreground and background (the 16 ANSI colours, 256
  colours and 24-bit `38;5;n`/`38;2;r;g;b`), bold, dim, underline and
  reverse. Private modes show or hide the cursor (`?25h`/`?25l`) and
  switch to and from the alternate screen (`?1049h`/`?1049l`, also `?47`
  and `?1047`), saving and restoring the main grid and cursor. The grid
  scrolls at the bottom, keeping 200 lines scrolled off the top (the
  alternate screen keeps no history): PageUp/PageDown move the view by
  a page, Up/Down by a line, and Ctrl+Home/End go to the top or bottom;
  typing returns to the live grid, whose cursor is hidden while the
  view is scrolled back. `#flush` is answered at once.
* **Drawing.** The surface has two frames, and each keeps a mask of the
  rows changed since it was last drawn, so a present redraws only those
  rows (all of them after a scroll). A redraw groups equal-styled cells
  into runs, filling their backgrounds and underlines before drawing
  their text; the cursor is a block, outlined while the window has no
  focus and omitted while hidden.
* **Input.** Keys become characters in the compositor's layout
  (`rt::keymap::Keys`), sent to the shell as UTF-8 in `#bytes`. The
  shell's line editor keeps UTF-8 and deletes a whole character on
  Backspace. The close box types `exit`; when the shell reports
  `#done`, the terminal shows `[shell exited]`, and the close box then
  closes the window and the program exits with code 0.
* **`#screen`** (unbadged, from its starter) answers the grid as UTF-8
  text, one line per row (as many whole rows as fit a payload), with `data[0]` set once the shell has exited.

`cargo xtask run --gui` opens one terminal at boot.

## The editor (`user/editor`)

The disk program `run editor FILE &` asks for `window` and `data` in its
manifest. It edits UTF-8 in a bounded buffer and reads and commits files
through its capability for `data/editor`. A save snapshots the buffer
before its asynchronous writes, so edits made while saving remain dirty.
The window uses two surface frames, or draw-list layers for a remote
display. It redraws in bands, watches for compositor restarts, returns
input credit, and asks for confirmation before discarding changes. The
commands are in [the shell guide](../guide/shell.md#the-editor).

## Graphical programs from the terminal (`user/clock`)

The terminal's shell holds a root capability badged `ROOT_DESKTOP`
(`sessions::profile_shell`); otherwise it has the `user` profile. When
the root actor's `run` sees that badge and the program's manifest asks
for `window`, it gives the program what a window needs before `#start` (`gui::setup_app`, the `program::Setup`
table): `#display` with a display capability labelled with the
program's name and the memory actor, `#own` with the program's own
domain (MAP, GRANT) and actor (SEND, GRANT), and `#clock` with the timer
and the Unix time at timer tick 0. `rt::program::Gui` collects them. A
label is looked up by name first, and one that was not revoked is reused
(another SEND-only forward capability to its caretaker, minted from one
the root actor keeps with GRANT, made by `rt::caretaker::caretaker_giving`;
the revoke capability is badged, and a badged capability cannot be
minted with another badge), so running a program again does not use up the
compositor's 16 labels. The program's domain is under the shell's, so it
ends with the terminal. The console shell and remote sessions give no
display.

`run NAME &` keeps the prompt: the shell runs the ask on a second
executor and prints `run: NAME exited with code N` when the program
answers.

**The clock** is a 220 × 248 window: a dial and a digital readout, with
the date as its title. Its surface has three frames; frame 2 holds the
dial (rim, face, minute and hour marks, numerals), drawn once, 32 rows
per handler run. Every second it copies the dial into the frame not on
screen, draws the hands and the readout, and presents the union of the
hands' old and new rectangles and the readout; then it sleeps until just
after the next whole second. The hour hand moves each minute, the minute
hand every 5 seconds, the second hand ticks. A frame takes about 1 ms
under TCG. The close box closes the window, drops every capability the
domain holds (they outlive the actor otherwise, and the window with
them), answers `#exited(0)` and exits. A window closed under it (a
compositor restart) is reopened with `rt::display::reopen`.

The clock draws through `rt::gfx::Draw` (below), so one set of drawing
routines serves a surface and a list window. It opens a surface window
when the display takes the surface, and a list window of three layers
(the same frames) when the display refuses it with `BadCap`, as a
bridge proxy does, or when it runs as `clock lists`. A list window's
dial goes out a band at a time (`flush`), and is drawn again into a new
window after a compositor restart.

**The system monitor** (`user/monitor`, `run monitor &`) is an 800 ×
424 window that shows, once a second, what the harts and domains are
doing. Besides the set-up every graphical program gets, `gui::setup`
sends the program called `monitor` (read from this instance's disk, so
not `run beta:monitor`) `#observe` with a capability to the kernel's
trace service badged `abi::snapshot::OBSERVER`, through which only
`#snapshot` works ([subsystems/trace.md](trace.md)). Each second it
asks for a snapshot, in as many parts as the domains need, and draws:

* a header (harts, domains, actors, whether the trace records) and, per
  hart, its share of the last second spent in user handlers with a graph
  of the last 32 seconds;
* the 14 busiest domains: name (the file name the root actor loaded,
  `kernel` for the kernel's actors), actors, messages waiting in their
  mailboxes (amber; red once one mailbox holds 32), share of a hart over
  the last second, what is left of a CPU budget (blue, red when
  suspended; `-` for none), pages mapped, and what the root actor
  granted it (the snapshot's `grants`): `console` and its manifest's
  grants for a program run from the disk (`console window observe` for
  the monitor itself, `console data dir` for `notes`, `console net` for
  `nc`), a dim `-` for the services root started itself;
* up to eight flows: messages per second from one domain to another, from
  the trace rings. The snapshot turns recording on (`monitor notrace`
  does not).

Shares are worked out from the differences between two snapshots, so
the first frame shows none. The monitor draws through `Draw` like the
clock: a surface window of two frames, or a list window of two layers
(`monitor lists`, or a display on another instance: `beta:run monitor &`
shows beta's harts and domains, beta's budgets for a peer's program
included). A list window's frame goes out as three draw lists, one per
section, about 5 KB in all. `monitor check` also asks the trace service
to `#stop` through its capability and logs that it was refused.

**Time.** The root actor reads QEMU `virt`'s Goldfish real-time clock
once at boot (`user/root/src/wall.rs`, see [boot.md](boot.md)); the
wall clock is then that epoch plus the timer (`rt::calendar::now_ns`).
`cargo xtask run --gui` starts the RTC at the host's local time
(`-rtc base=localtime`).

## The toolkit (`user/ui`)

The GUI design gives each app actor one widget tree. `ui::Ui` holds it
without a heap: nodes in a static array and their text in a static byte
pool, both sized by the app (`ui::app!`). A node has a kind (column,
row, label, button, check box, field, slider, progress bar, list, area,
spacer, separator), links to its parent, first and last child and next
sibling, the rectangle layout gave it, and a few words of state (a
check box's tick, a slider's value, a list's selection and first line
shown, a field's cursor and first character shown). Children are added
after their parents, so array order is a valid drawing order: parents
before children, later siblings over earlier ones. The API is in
[reference/ui.md](../reference/ui.md).

**Layout** is two passes. `measure` works bottom up: text widgets ask
for their text in 6 × 13 cells plus padding, fields and lists for a
width in characters, sliders and progress bars for 160 pixels, columns
and rows for their children plus gaps (6 pixels) and padding (8 around
the root). `arrange` works top down: a container gives each child what
it asked for along its direction, shares the spare room by `grow`
weights, and stretches a child across if it stretches that way (a row
centres those that do not). The window opens at the size the root asks
for, within the screen.

**Input.** `pointer` finds the deepest node under the pointer. A press
gives a focusable widget the keyboard and acts at once on fields
(cursor), sliders (value) and lists (selection); a release over the
same button or check box clicks or toggles it; dragging moves a slider;
areas get every pointer event over them or while pressed in them. `key`
handles Tab and Shift+Tab (focus in tree order) and gives the rest to
the focused widget. Fields edit UTF-8 in place in the pool, through
`rt::keymap::Keys`, so the layout and dead keys work as in the terminal.
Each input that changes something returns an `Action` for the app.

**Damage and drawing.** A change marks the node's rectangle dirty; up
to four rectangles are kept apart, and a fifth is merged into the one it
grows least. `paint` draws every node that meets a rectangle, clipped
to it through `Draw::view`, in array order; areas are drawn whole (the
app's `area` gets a view of exactly the area). Drawing goes through
`rt::gfx::Draw`, so the same code fills a surface's pixels or records a
list window's commands.

**The host** (`ui::host`) runs three tasks on an `Executor<4, 96>`.
`run` opens the window: a two-frame surface window, or a two-layer list
window when the display refuses the surface (a bridge proxy refuses
buffer capabilities) or the program was run with `lists`. Then it draws
whenever it is woken (`Executor::notify(REDRAW)` from the handler, after
an event left damage): into the frame not on screen it draws the new
damage and the previous present's damage, which that frame lacks, then
presents the union. One drawing runs at a time; a caller that finds one
running returns, and the running one looks for damage again after each
present. A list window's commands go out every 12 nodes, so its 8 KiB
queue never overflows. `watch` waits on `Window::watch`: when the window
closes without the app ending (a compositor restart), it opens it again
(`rt::display::reopen`, or a new list window) and draws the whole tree,
which a list window needs because its layers died with the compositor.
`ticker`, started when the app calls `ctx.every(ms)`, calls `App::tick`
and draws. Events return credit with `#ack(8)` every eight. `finish`
closes the window, drops every capability (they belong to the domain)
and answers `#exited`.

**The gallery** (`user/gallery`, `run gallery &`) is a 328 × 327 window
with one of every widget: a name field and Greet button (Shout and
Sparkle check boxes change the greeting), a slider with its value and a
progress bar that follows it, a fruit list and an area painted the
picked fruit's colour with a dot where it is clicked, a status line that
counts seconds (ticks), and Quit.

## Capability features (step 5)

### Display capabilities behind caretakers; revoking a display

The display capability the root actor gives a program is the forward
capability of a caretaker (`rt::caretaker`) in the root domain, in front
of a compositor capability badged with the program's label
(`gui::display_for`). The root actor keeps the revoke capability and the
label's name.

`gui::revoke_display(label)` takes the display away from a running app:
it revokes the caretaker (the app can no longer reach the compositor)
and sends the compositor `#revoke(label)` through its unbadged
capability. The compositor closes every window of that label and refuses
the label from then on, even through a capability minted directly to it.

Two details make that safe. A window slot has a generation, bumped when
its window closes, and each window actor carries the generation it was
made for: an app still holding a closed window's capability gets
`#error(Dead)` and can never reach the slot's next window. And an app
can `#watch` its window: the compositor keeps that continuation until
the window closes for any reason and then drops it, so the app hears
`#broken` (`Window::watch`). `winapp` and `term` watch their windows and
try `rt::display::reopen`; for a revoked display that fails with `Dead`
at once.

### Restarting the compositor

The compositor runs under a supervisor of its own in the root actor
(`gui::guisup`, at most three restarts in ten seconds). Starting one
(`start_comp_child`) also connects everything the last one had: it
registers every label again by name, keeps revoked labels revoked, gives
each input driver a new `#sink` (which resets its credit) and the
compositor `#input(k)`, and points every display caretaker at the new
compositor with its label's badge (`#retarget`).

Apps notice through their `#watch`: the old compositor's domain, window
actors included, is gone, so the continuation breaks. They call
`rt::display::reopen`, which shares their surface again and asks their
unchanged display capability for a window, retrying every 50 ms (the
caretaker answers `#error(Dead)` until it is retargeted). The surface is
theirs, so the new window shows the app's last frame. The compositor
takes `#crash` from the root actor's capability, for the test.

### Embedding a plugin from another domain

An app can show a plugin, an actor in another domain, in a rectangle of
its window (`winapp`'s `#plug`). The app allocates a buffer for the
rectangle, gives the plugin a writable copy and a capability back
(`display::Embed`: `#plugin(width, height, stride)`), and monitors it
through the spawn actor. The plugin draws and sends `#damage`; the app
copies the buffer into its surface, presents, and answers the damage
once the frame is on screen, so the plugin gets the same frame callback
an app gets from the compositor.

The plugin holds no display capability and reaches no memory of the
app's but that buffer. When it goes down for any reason, the monitor
answers `#down` and the app draws a grey placeholder in the rectangle;
the rest of its window, and the compositor, never notice.

## List windows and remote windows

The design is the Claude Doc "Stage remote windows: graphical apps over
the link" (see [history/design-docs.md](../history/design-docs.md)): a
retained display list, as the GUI design planned for remote windows. A
list window takes drawing commands instead of a buffer capability, so
nothing in its protocol needs to be local, and its display and window
capabilities work through bridge proxies like any other.

* **Draw lists** (`stage-protocols::drawlist`). A `#draw` carries up to
  2 KiB of commands: `Target` (layer and view), `Fill`, `Shade`,
  `Frame`, `Line`, `Text`, `Disc`, `Capsule` and `Blit` (from another
  layer), an opcode byte and little-endian fields each. A message starts
  on the whole of layer 0, so each stands alone.
* **The compositor's side.** `#listwindow(w, h, layers)` allocates the
  layers in the compositor's domain (root grants it the memory actor and
  MAP on its domain with `#memory`): at most 1,024 pages a window and 2
  list windows per label, so a peer cannot use up the compositor's
  memory. A `#draw` is copied into the window's 2 KiB slot (one at a
  time; a second gets `Full`) and replayed by the core with
  `rt::gfx::render`, about 24 K pixels per handler run (`#render` to
  itself); a command bigger than that is drawn in bands of rows, each on
  a view of those rows with the command moved up to meet it, which gives
  the same pixels. The `#draw` is answered when it is drawn, a malformed
  list with `#error(BadAddr)`. `#present(layer, damage)` then shows a
  layer as it shows a surface's frame.
* **The app's side.** `ListWindow::pen(k)` is a `Pen` for layer `k`:
  it implements `Draw` by recording commands into a `Queue` (8 KiB in
  four 2 KiB chunks, kept in a static by the app) and returns the damage
  the `Canvas` call would (`rt::gfx::cmd_damage`, from the same box
  functions `Canvas` uses). `flush` sends the chunks as `#draw` asks one
  after another; `present` flushes, then presents. A queue that
  overflows makes the next flush fail with `Full`.
* **Over a link.** The terminal's shell sends `#runon("beta clock")`;
  because it comes through `ROOT_DESKTOP`, root asks for a display
  labelled `beta:clock` (`gui::display_for_peer`, with GRANT) and sends
  it with the `#run` in caps[1]. Beta's root gives the program `#display`
  (that proxy and beta's memory actor), `#own` and `#clock`
  (`gui::give_display`) before its relay sends `#start`
  ([link.md](link.md)). The clock's surface is refused by the proxy, so
  it opens a list window; the event capability crosses the other way.
  Draws, presents and window calls are asks through the bridge, so the
  frame callback carries backpressure across the link. The compositor
  queues events for a remote window inside its 32-event credit and sends
  them through `rt::bridge::Push`; it flushes a barrier when the queue
  empties, so an event is not lost to a full bridge transmit queue.
  When the link goes, beta kills the program, and alpha's bridge drops
  the window capability, so the compositor closes the window.
* **The terminal over a link.** `beta:run term &` works the same way:
  the terminal's surface is refused, so it opens a list window of two
  layers (its two frames) and draws its rows through the same `Draw`
  code. Beta's root badges its `#shells` capability `ROOT_GUEST_SHELLS`,
  so the shell it loads under the terminal (inside the link's guest
  domain, with its budgets, killed when the link goes) has the `user`
  profile of a session: beta's disk read-only, and no display for the
  programs it runs. A session of a greeting, `ls` and `exit` is about
  2.8 KB of commands.

## Drawing (`rt::gfx`)

A `Canvas` is a pointer, a size and a stride over 32-bit pixels
(`0x00RRGGBB`). It fills, outlines and shades rectangles, draws lines,
blits from another canvas, makes sub-canvases (`view`) and draws text
in 6 × 13 cells (`CHAR_W`, `CHAR_H`) from Cozette, an MIT-licensed
bitmap font (`rt::font`, which carries its licence): ASCII and 423 more
glyphs (Latin-1, Greek, Cyrillic, typographic punctuation, €, arrows,
box drawing, blocks, check marks), found by binary search. Text is
UTF-8, a character a cell (`rt::utf8`); draw lists split long text
between characters, and window titles and labels are cut on a
character boundary. `cargo xtask font cozette.bdf` regenerates
`rt::font` from Cozette's BDF file (`xtask/src/font.rs` lists the code
points it takes).
Every call clips and returns the rectangle it changed, which is what a
client flushes or presents.

`Draw` is the trait over a `Canvas` and a list window's `Pen`, so
drawing code can serve both; `render` replays one draw-list command
onto a canvas and `cmd_damage` gives the damage it makes without
drawing.

`disc` and `capsule` (a line with round ends) are antialiased, with
coordinates in 256ths of a pixel (`SUB`) and integer arithmetic only
(user programs have no floating point): a pixel is covered by how far
its centre is inside the edge, within half a pixel, and blended over
what is there. A square root is taken only on the edge. `sin_half_deg`
and `cos_half_deg` read a table at every half degree.

## Testing

`cargo xtask test` gives the GUI demos a virtio-gpu (1280 × 1024), a
virtio keyboard and a virtio tablet, no window, and a QMP socket
(`target/qmp-<port>.sock`). The host side of each check (`xtask/src/gui.rs`)
takes screendumps through QMP and compares pixels. A screendump does not
show the cursor plane.

* `demo=gpu`: the root actor draws four coloured quadrants and a black
  square into the framebuffer and flushes it; the host checks five
  pixels. This boot starts no compositor.
* `demo=windows`: two `winapp`s open overlapping windows. The root actor
  reads the framebuffer (its own `#mode` share) and checks colours,
  stacking, focus, labels and border; it kills the second app's domain
  and waits for its window to go. The host checks the final screen.
* `demo=input`: one `winapp`. The host clicks in it, types `hi` and
  Enter and drags it by the title bar through QMP, then checks that it
  moved, that the mark and the text are drawn and that the app printed
  what it received.
* `demo=term`: one terminal, loaded from the disk, on a 480 × 360
  screen, too small for 80 × 24 cells (the root actor gives it 75 × 24).
  The host types `ls`, `run hello`, `run spew ansi` (ANSI clear, cursor
  and erase sequences, SGR colours and styles, the alternate screen
  leaving the main screen intact, and PageUp/PageDown through the
  scrollback; it checks the coloured pixels and text too),
  `run term 40 12 &` (a second terminal: it types `exit` into that one
  and clicks its close box), `run term &` (a third, which must shrink to
  75 × 24 to fit; closed the same way) and
  `exit` into it through
  QMP and reads each answer back off the screendump,
  matching every 6 × 13 cell against the guest's font
  (`xtask/src/gui.rs` includes `user/rt/src/font.rs`). The root actor
  then checks the grid through `#screen` and ends the boot.
* `demo=winrevoke`: two `winapp`s; the root actor revokes the second
  one's display and checks (in the framebuffer and the compositor's
  `#stats`) that its window is gone, that it still runs but cannot open
  another, that the compositor refuses its label outright, and that the
  first app keeps its window and the focus.
* `demo=winrestart`: two `winapp`s; the root actor makes the compositor
  fault and checks that the supervisor restarts it, that both apps open
  their windows again and are on screen with their labels, that the
  input drivers are wired to the new compositor, and that revoking a
  display still works afterwards.
* `demo=embed`: one `winapp` embeds a `plugin` in a 160 × 100
  rectangle. The root actor checks that the plugin's pixels fill exactly
  that rectangle, kills the plugin's domain, and checks that a
  placeholder replaces it while the rest of the window and the window
  itself stay.
* `demo=clock`: a terminal, and the RTC started at 10:08:00
  (`xtask::gui::CLOCK_BASE`). The host types `run clock &` (`&` with
  shift) and reads the clock's readout off the screendump with the
  terminal's font, checks that it is the RTC's time, that the three
  hands point where it says (sampled along their angles), the rim, that
  the hands' edges blend into the face, and that a second later the
  readout and second hand have moved; it keeps that screendump as
  `target/clock.ppm`. Then it clicks the close box and reads
  `run: clock exited with code 0` in the terminal. It runs the clock a
  second time, finds its window 48, 40 further on and closes it too. The
  root actor follows
  the window count through `#stats` and the grid through `#screen`, then
  has the console shell `run clock`, which has no display. The second
  run is `run clock lists &`, a list window, whose readout and rim the
  host checks too.
* `demo=ui`: a terminal. The host types `run gallery &` and finds the
  gallery's widgets by their text anywhere in its window
  (`xtask::gui::find_text`, the terminal's font at every pixel offset).
  The name field has the keyboard: it types `stage` and Enter and reads
  `Hello, stage!`; clicks Shout (`Hello, STAGE!`, the box filled); clicks
  three quarters along the slider (its value label reads 65 to 85) and
  presses End (100, and the progress bar green to its end); clicks
  Cherry in the list (the line marked, the area in Cherry's colour with
  its name) and the area (a white dot there); Shift+Tab back to the list
  and Down (Date); waits for the status line to count two more seconds
  (ticks), and clicks Quit. It runs `run gallery lists &`, greets `lists`
  there and clicks the close box. A third `run gallery lists &` greets
  `again`; the root actor then makes the compositor fault, and checks
  that the supervisor restarts it, that the terminal and the gallery
  open their windows again, and that the gallery draws its list window
  anew (its window colour back on the framebuffer). The root actor
  follows the windows through `#stats` and the terminal's `exited with
  code 0` lines through `#screen`. Screendumps are kept as
  `target/gallery.ppm` and `target/gallery-lists.ppm`.
* `demo=drawlist`: one `winapp` draws a test scene (every command, a
  blit from a second frame, a view, shapes big enough to be drawn in
  bands) into its surface and into a list window beside it (`#scene`).
  The root actor waits for the second list window to close and for
  `#sync`, then compares the two windows on the framebuffer pixel by
  pixel, and checks that a malformed list, a `#draw` to a surface window
  and a label's third list window are refused.
* `demo=rwindow`: two QEMUs. Beta listens with a plain shell; alpha has
  the display, links to beta at boot and opens a terminal. The host
  types `beta:run clock &` into alpha's terminal and checks the window:
  its `beta:clock` label, the dial, rim and hands drawn by alpha's
  compositor, the time moving. Its close box ends the clock on beta and
  alpha's shell reports `exited with code 0`. Then `beta:run term 40 12
  &`: the host checks its `beta:term` label and beta's shell's prompt,
  types `ls` and `exit` into it and clicks its close box. A second
  clock's window closes when the host kills beta's QEMU. Alpha's root follows the
  windows through `#stats`.
