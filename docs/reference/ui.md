# The GUI toolkit (`ui`)

`user/ui` (crate `stage-ui`, used as `ui`) gives a graphical program a
widget tree and a host that does everything else a window needs. How it
works inside is in [subsystems/gui.md](../subsystems/gui.md#the-toolkit-userui);
how to write a program with it is in
[the guide](../guide/writing-programs.md#a-graphical-program). The
widget gallery (`user/gallery`, `run gallery &` in the terminal window)
shows every widget.

## A program

```rust
#![no_std]
#![no_main]

use ui::{Action, App, Args, Ctx, Id, Ui, What};

struct Hello { button: Id, label: Id }

impl App for Hello {
    fn build(&mut self, ui: &mut Ui, ctx: &mut Ctx, _args: &Args) {
        ctx.set_title("Hello");
        self.label = ui.label_room(Id::ROOT, "Not clicked yet", 24);
        self.button = ui.button(Id::ROOT, "Click me");
    }
    fn action(&mut self, ui: &mut Ui, _ctx: &mut Ctx, a: Action) {
        if a.id == self.button && a.what == What::Click {
            ui.set_text(self.label, "Clicked");
        }
    }
}

ui::app!("hello", Hello = Hello { button: Id::NONE, label: Id::NONE }, nodes: 8, text: 64);
```

`ui::app!(NAME, TYPE = INIT, nodes: N, text: T)` makes the statics (the
app, room for `N` widgets and `T` bytes of their text, the host, a draw
list queue, the executor), the handler, the entry point and a manifest
asking for `window`; `manifest: (window, observe)` replaces the last.
`NAME` is the program's name in its messages.

## `App`

| Method | When |
|---|---|
| `build(ui, ctx, args)` | once, at `#start`: make the widgets; `args` are the program's arguments |
| `action(ui, ctx, a)` | a widget did something ([`Action`](#actions)) |
| `opened(ui, ctx, (x, y))` | the window's first frame is on screen (again after a compositor restart) |
| `tick(ui, ctx)` | every `ctx.every(ms)` milliseconds, once asked for |
| `close(ui, ctx)` | the close box was clicked; the default exits with code 0 |
| `area(ui, id, d)` | draw area `id` on `d` (any `rt::gfx::Draw`), which is exactly the area: fill it first |

`Ctx`: `set_title(s)`, `exit(code)` (after the call returns), `every(ms)`
(0 stops the ticks), `lists()` (the window is a list window), `gui` (the
capabilities from the root actor, `rt::program::Gui`) and `timebase`.

## Widgets

Every builder takes the parent container and returns an `Id`
(`Id::NONE` once the tree is full; `Ui::overflowed` says so). `Id::ROOT`
is the window's column, padded 8 pixels.

| Builder | Widget | Value (`value`, `set_value`) |
|---|---|---|
| `column(p)`, `row(p)` | containers: children top to bottom, left to right, 6 pixels apart, no padding | |
| `label(p, text)`, `label_room(p, text, cap)` | text; `\n` breaks lines. `set_text` keeps its size: `label_room` leaves room for `cap` bytes and that many characters' width | |
| `button(p, text)` | clicks: `What::Click` | |
| `checkbox(p, text, on)` | ticks: `What::Toggle(on)` | 0 or 1 (`checked`) |
| `field(p, text, cap, cols)` | a line of text, up to `cap` bytes, `cols` characters wide: `What::Edit`, Enter `What::Submit` | the cursor, a byte offset |
| `slider(p, value, max)` | 0 to `max` with a knob: `What::Change(v)` | the value |
| `progress(p, value, max)` | a bar | the value |
| `list(p, items, rows, cap)` | lines (`items` split at `\n`) to pick from, `rows` shown: `What::Select(i)`, Enter `What::Submit` | the selected line or -1 (`selected`, `item`, `items`) |
| `area(p, w, h)` | pixels the app draws (`App::area`): `What::Pointer { x, y, buttons }`, `What::Key { code, modifiers, ch }` | |
| `spacer(p)` | takes the spare room along its parent | |
| `separator(p)` | a line across a column or down a row | |

Shaping: `grow(id, weight)` (a share of the spare room along the parent;
spacers have 1), `stretch(id, across, down)` (fill a column's width, a
row's height; fields, sliders and progress bars stretch across, lists,
areas and containers both ways), `min_size(id, w, h)`, `spacing(id, gap,
pad)` and `pad(id, pad)` for containers, `show(id, bool)`, `enable(id,
bool)` (greyed out, no input), `colour(id, Some(c))` for text.

State: `text`, `set_text` (cut at a character to the widget's room;
false if cut), `value`, `set_value`, `set_max`, `focused`, `set_focus`,
`rect` (where layout put it), `dirty(id)` (draw it again: after an
area's content changed), `invalidate`, `relayout`.

## Actions

`Action { id, what }`, from `Ui::pointer` and `Ui::key` (the host calls
them):

| Input | Does |
|---|---|
| left button down | the keyboard to the widget under it (if it takes keys); a field's cursor to the click; a slider to the click; a list's line picked |
| button up on the same button or check box | `Click`, `Toggle` |
| drag | a slider follows; an area gets `Pointer` |
| Tab, Shift+Tab | the keyboard to the next or previous button, check box, field, slider, list or area |
| Enter, Space | click a button, tick a check box |
| arrows, Home, End, Page Up, Page Down | move a slider (a twentieth of its range a step) or a list's selection |
| characters, Backspace, Delete, Left, Right, Home, End, Enter | edit a field (UTF-8, the layout and dead keys from `rt::keymap`) |

## The host (`ui::host`)

| Item | What it does |
|---|---|
| `handle(d, get)` | the handler's work: set-up (`Gui::take`), `#start`, events; `app!` calls it |
| `Host` | the window (surface or list window), the frame on screen, event credit, the `Ctx` |
| `finish(get, code)` | close the window, drop every capability, answer `#exited(code)`, exit |
| `EVENTS`, `REDRAW` | the event capability's badge; the notification bit that wakes drawing |
| `Exec` | `Executor<4, 96>`: the host's tasks (drawing, reopening, ticks) |

Colours are in `ui::theme` (`WINDOW`, `TEXT`, `ACCENT`, `WELL`, ...),
sizes in `ui::metrics`, key codes in `ui::key`.
