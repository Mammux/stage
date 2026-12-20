//! The widget gallery: every widget of the GUI toolkit (`user/ui`) in
//! one window, and the toolkit's demo.
//!
//! Run it from the terminal window's shell: `run gallery &` (`run
//! gallery lists &` draws through a list window, as on another
//! instance). The window holds
//!
//! * a text field for a name and a Greet button (Enter in the field
//!   greets too): the label under them says `Hello, NAME!`;
//! * two check boxes: Shout puts the greeting in capitals, Sparkle puts
//!   stars around it;
//! * a slider from 0 to 100, its value beside it, and a progress bar
//!   that follows it;
//! * a list of fruits, and an area the app draws itself: the colour of
//!   the fruit picked, its name, and a dot wherever it was clicked;
//! * a status line that counts the seconds the window has been open
//!   (ticks), and a Quit button.
//!
//! It prints what happens on the kernel console for `demo=ui`:
//! `gallery: window at X,Y, W x H`, `gallery: hello, NAME`, `gallery:
//! shout on`, `gallery: level N`, `gallery: picked NAME`, `gallery: dot at
//! X,Y` and `gallery: quit` (or `gallery: closed`).
#![no_std]
#![no_main]

use core::fmt::Write;

use ui::{rgb, Action, App, Args, Ctx, Draw, Id, Ui, What};

const FRUITS: &str = "Apple\nBanana\nCherry\nDate\nElderberry\nFig\nGrape\nHoneydew\nKiwi\nLemon";
const COLOURS: [u32; 10] = [
    rgb(200, 40, 40),
    rgb(240, 210, 60),
    rgb(150, 20, 50),
    rgb(120, 80, 40),
    rgb(70, 40, 110),
    rgb(140, 90, 120),
    rgb(90, 140, 60),
    rgb(190, 230, 150),
    rgb(130, 160, 60),
    rgb(250, 240, 100),
];
/// Dots the area remembers.
const DOTS: usize = 16;

struct Gallery {
    name: Id,
    greet: Id,
    greeting: Id,
    shout: Id,
    sparkle: Id,
    level: Id,
    level_text: Id,
    bar: Id,
    fruits: Id,
    swatch: Id,
    status: Id,
    quit: Id,
    seconds: u64,
    dots: [(i32, i32); DOTS],
    ndots: usize,
}

/// A short string on the stack.
struct Text {
    buf: [u8; 96],
    len: usize,
}

impl Text {
    fn new() -> Text {
        Text { buf: [0; 96], len: 0 }
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl Write for Text {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for c in s.chars() {
            let n = c.len_utf8();
            if self.len + n > self.buf.len() {
                break;
            }
            c.encode_utf8(&mut self.buf[self.len..]);
            self.len += n;
        }
        Ok(())
    }
}

impl Gallery {
    /// Say hello to the name in the field, as the check boxes say.
    fn greet(&mut self, ui: &mut Ui) {
        let name = ui.text(self.name);
        let name = if name.is_empty() { "whoever you are" } else { name };
        rt::println!("gallery: hello, {}", name);
        let mut t = Text::new();
        let star = if ui.checked(self.sparkle) { "* " } else { "" };
        let _ = write!(t, "{star}Hello, ");
        if ui.checked(self.shout) {
            for c in name.chars() {
                let _ = write!(t, "{}", c.to_uppercase());
            }
        } else {
            let _ = write!(t, "{name}");
        }
        let _ = write!(t, "!{}", if star.is_empty() { "" } else { " *" });
        ui.set_text(self.greeting, t.as_str());
    }

    fn level(&mut self, ui: &mut Ui, v: i32) {
        let mut t = Text::new();
        let _ = write!(t, "{v}");
        ui.set_text(self.level_text, t.as_str());
        ui.set_value(self.bar, v);
    }

    fn status(&mut self, ui: &mut Ui) {
        let mut t = Text::new();
        let _ = write!(t, "Open for {} s", self.seconds);
        ui.set_text(self.status, t.as_str());
    }
}

impl App for Gallery {
    fn build(&mut self, ui: &mut Ui, ctx: &mut Ctx, _args: &Args) {
        ctx.set_title("Widget gallery");
        let top = Id::ROOT;
        ui.label(top, "Every widget of the toolkit. Tab moves between them.");

        let row = ui.row(top);
        ui.label(row, "Name");
        self.name = ui.field(row, "", 24, 20);
        ui.grow(self.name, 1);
        self.greet = ui.button(row, "Greet");
        self.greeting = ui.label_room(top, "Type a name and press Greet.", 48);

        ui.separator(top);
        let row = ui.row(top);
        self.shout = ui.checkbox(row, "Shout", false);
        self.sparkle = ui.checkbox(row, "Sparkle", false);

        let row = ui.row(top);
        ui.label(row, "Level");
        self.level = ui.slider(row, 40, 100);
        ui.grow(self.level, 1);
        self.level_text = ui.label_room(row, "40", 3);
        self.bar = ui.progress(top, 40, 100);

        ui.separator(top);
        let row = ui.row(top);
        ui.grow(row, 1);
        self.fruits = ui.list(row, FRUITS, 7, FRUITS.len());
        self.swatch = ui.area(row, 200, 0);
        ui.grow(self.swatch, 1);

        let row = ui.row(top);
        self.status = ui.label_room(row, "Open for 0 s", 24);
        ui.spacer(row);
        self.quit = ui.button(row, "Quit");

        ui.set_focus(self.name);
        ctx.every(1000);
    }

    fn opened(&mut self, ui: &mut Ui, ctx: &mut Ctx, at: (i32, i32)) {
        let (w, h) = ui.size();
        rt::println!("gallery: window at {},{}, {} x {}{}", at.0, at.1, w, h, if ctx.lists() { " (a list window)" } else { "" });
    }

    fn action(&mut self, ui: &mut Ui, ctx: &mut Ctx, a: Action) {
        match a.what {
            What::Click if a.id == self.greet => self.greet(ui),
            What::Submit if a.id == self.name => self.greet(ui),
            What::Click if a.id == self.quit => {
                rt::println!("gallery: quit");
                ctx.exit(0);
            }
            What::Toggle(on) => {
                let which = if a.id == self.shout { "shout" } else { "sparkle" };
                rt::println!("gallery: {} {}", which, if on { "on" } else { "off" });
                if ui.text(self.greeting).starts_with("Type") {
                    return;
                }
                self.greet(ui);
            }
            What::Change(v) if a.id == self.level => {
                rt::println!("gallery: level {}", v);
                self.level(ui, v);
            }
            What::Select(i) if a.id == self.fruits => {
                rt::println!("gallery: picked {}", ui.item(self.fruits, i));
                self.ndots = 0;
                ui.dirty(self.swatch);
            }
            What::Pointer { x, y, buttons } if a.id == self.swatch && buttons & 1 != 0 && self.ndots < DOTS => {
                rt::println!("gallery: dot at {},{}", x, y);
                self.dots[self.ndots] = (x, y);
                self.ndots += 1;
                ui.dirty(self.swatch);
            }
            _ => {}
        }
    }

    fn tick(&mut self, ui: &mut Ui, _ctx: &mut Ctx) {
        self.seconds += 1;
        self.status(ui);
    }

    fn close(&mut self, _ui: &mut Ui, ctx: &mut Ctx) {
        rt::println!("gallery: closed");
        ctx.exit(0);
    }

    fn area<D: Draw>(&mut self, ui: &Ui, _id: Id, d: &mut D) {
        let b = d.bounds();
        let picked = ui.selected(self.fruits);
        let colour = picked.map_or(ui::theme::WELL, |i| COLOURS[i % COLOURS.len()]);
        d.fill(b, colour);
        d.frame(b, 1, ui::theme::WELL_EDGE);
        let name = picked.map_or("Pick a fruit", |i| ui.item(self.fruits, i));
        d.text(8, 8, name.as_bytes(), rgb(255, 255, 255), Some(rgb(0, 0, 0)));
        for &(x, y) in &self.dots[..self.ndots] {
            d.disc(x * ui::rt::gfx::SUB, y * ui::rt::gfx::SUB, 4 * ui::rt::gfx::SUB, rgb(255, 255, 255));
        }
    }
}

ui::app!(
    "gallery",
    Gallery = Gallery {
        name: Id::NONE,
        greet: Id::NONE,
        greeting: Id::NONE,
        shout: Id::NONE,
        sparkle: Id::NONE,
        level: Id::NONE,
        level_text: Id::NONE,
        bar: Id::NONE,
        fruits: Id::NONE,
        swatch: Id::NONE,
        status: Id::NONE,
        quit: Id::NONE,
        seconds: 0,
        dots: [(0, 0); DOTS],
        ndots: 0,
    },
    nodes: 40,
    text: 512
);
