//! The widget tree: nodes, their text, layout and input.
//!
//! A [`Ui`] keeps its nodes in an array and their text in a byte pool,
//! both given to it once ([`Ui::attach`]), so it needs no heap. Node 0 is
//! the root, a column filling the window. A node's children come after it
//! in the array, so painting in array order paints parents before
//! children, and a later sibling over an earlier one.

use rt::gfx::{Rect, CHAR_H, CHAR_W};
use rt::keymap::{Keys, SHIFT};

/// A widget: its index in the tree. [`Id::NONE`] when the tree was full.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Id(pub u16);

impl Id {
    pub const NONE: Id = Id(u16::MAX);
    /// The root column, which fills the window.
    pub const ROOT: Id = Id(0);

    pub const fn is_none(self) -> bool {
        self.0 == u16::MAX
    }
}

const NONE: u16 = u16::MAX;

/// What a node is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Children top to bottom.
    Column,
    /// Children left to right.
    Row,
    /// Text, one or more lines (`\n` breaks them).
    Label,
    /// Text in a box that clicks.
    Button,
    /// A box with a tick and text after it.
    Check,
    /// A line of text to type into.
    Field,
    /// A value from 0 to a maximum, dragged with a knob.
    Slider,
    /// A value from 0 to a maximum, shown as a bar.
    Progress,
    /// Lines to pick one of; they scroll.
    List,
    /// Pixels the app draws itself ([`crate::Painter::area`]).
    Area,
    /// Empty space that grows.
    Spacer,
    /// A thin line across a column or down a row.
    Separator,
}

impl Kind {
    /// Whether keys go to it once it is clicked or tabbed to.
    pub const fn focusable(self) -> bool {
        matches!(self, Kind::Button | Kind::Check | Kind::Field | Kind::Slider | Kind::List | Kind::Area)
    }

    const fn container(self) -> bool {
        matches!(self, Kind::Column | Kind::Row)
    }

    /// Stretches across a column (horizontally) and down a row
    /// (vertically) unless told otherwise.
    const fn stretch(self) -> (bool, bool) {
        match self {
            Kind::Column | Kind::Row | Kind::List | Kind::Area | Kind::Separator => (true, true),
            Kind::Field | Kind::Slider | Kind::Progress => (true, false),
            Kind::Label | Kind::Button | Kind::Check | Kind::Spacer => (false, false),
        }
    }
}

/// One node of the tree. Apps see them through [`Ui`].
#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub(crate) kind: Kind,
    parent: u16,
    first: u16,
    last: u16,
    next: u16,
    /// Where layout put it, in window pixels.
    pub(crate) rect: Rect,
    /// The size it asks for, from the last measure.
    want: (i32, i32),
    /// The least size it takes, set by the app.
    min: (i32, i32),
    /// Share of spare room along its parent's direction.
    grow: u8,
    /// Stretch across a column, down a row.
    stretch: (bool, bool),
    hidden: bool,
    pub(crate) disabled: bool,
    /// Text in the pool: offset, length and room, in bytes.
    off: u16,
    pub(crate) len: u16,
    cap: u16,
    /// Check: 0 or 1. Slider, progress: the value. List: the selected
    /// line, or -1. Field: the cursor, a byte offset.
    pub(crate) value: i32,
    /// Slider, progress: the largest value. Field, list: width in
    /// characters it asks for. List: lines it asks for (`rows`).
    pub(crate) max: i32,
    pub(crate) rows: i32,
    /// List: the first line shown. Field: the first character shown.
    pub(crate) scroll: i32,
    /// Containers: pixels between children, and around them.
    gap: i16,
    pad: i16,
    /// Text colour, if not the theme's.
    pub(crate) colour: Option<u32>,
}

impl Node {
    pub const EMPTY: Node = Node {
        kind: Kind::Spacer,
        parent: NONE,
        first: NONE,
        last: NONE,
        next: NONE,
        rect: Rect::EMPTY,
        want: (0, 0),
        min: (0, 0),
        grow: 0,
        stretch: (false, false),
        hidden: false,
        disabled: false,
        off: 0,
        len: 0,
        cap: 0,
        value: 0,
        max: 0,
        rows: 0,
        scroll: 0,
        gap: 0,
        pad: 0,
        colour: None,
    };
}

/// Sizes the widgets use, in pixels.
pub mod metrics {
    use super::{CHAR_H, CHAR_W};
    /// Space between a container's children, and around them.
    pub const GAP: i16 = 6;
    pub const PAD: i16 = 8;
    /// Space inside a button around its text.
    pub const BUTTON_PAD_X: i32 = 12;
    pub const BUTTON_PAD_Y: i32 = 5;
    /// Space inside a field around its text.
    pub const FIELD_PAD: i32 = 5;
    /// A check box's side, and the space after it.
    pub const BOX: i32 = 13;
    pub const BOX_GAP: i32 = 6;
    /// A list's line height.
    pub const ROW: i32 = CHAR_H + 4;
    /// A slider's or progress bar's least width, and their heights.
    pub const BAR_W: i32 = 160;
    pub const SLIDER_H: i32 = CHAR_H + 8;
    pub const PROGRESS_H: i32 = 14;
    /// A slider's knob.
    pub const KNOB_W: i32 = 10;
    /// Rows above and below a label's text.
    pub const LABEL_PAD_Y: i32 = 2;
    /// Character width, for apps sizing things in characters.
    pub const CHAR: i32 = CHAR_W;
}
use metrics::*;

/// What an input did, for the app ([`Ui::pointer`], [`Ui::key`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Action {
    pub id: Id,
    pub what: What,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    /// A button was clicked, or Enter or Space pressed on it.
    Click,
    /// A check box changed to this.
    Toggle(bool),
    /// A slider moved to this value.
    Change(i32),
    /// A field's text changed.
    Edit,
    /// Enter in a field, or in a list (on its selected line).
    Submit,
    /// A list's selected line changed to this.
    Select(usize),
    /// The pointer in an area (in its own pixels), with the buttons held.
    Pointer { x: i32, y: i32, buttons: u64 },
    /// A key went down in a focused area: its code, the modifiers and
    /// the character it typed, if one.
    Key { code: u64, modifiers: u64, ch: Option<char> },
}

/// Linux evdev key codes the widgets use.
pub mod key {
    pub const ESC: u64 = 1;
    pub const BACKSPACE: u64 = 14;
    pub const TAB: u64 = 15;
    pub const ENTER: u64 = 28;
    pub const SPACE: u64 = 57;
    pub const HOME: u64 = 102;
    pub const UP: u64 = 103;
    pub const PAGE_UP: u64 = 104;
    pub const LEFT: u64 = 105;
    pub const RIGHT: u64 = 106;
    pub const END: u64 = 107;
    pub const DOWN: u64 = 108;
    pub const PAGE_DOWN: u64 = 109;
    pub const DELETE: u64 = 111;
}

/// Damaged rectangles kept apart before they are merged.
const REGIONS: usize = 4;

/// A widget tree: one per window.
pub struct Ui {
    nodes: &'static mut [Node],
    count: usize,
    text: &'static mut [u8],
    used: usize,
    /// The node with the keyboard, under the pointer, and pressed.
    pub(crate) focus: u16,
    pub(crate) hover: u16,
    pub(crate) pressed: u16,
    buttons: u64,
    /// The window has the keyboard.
    pub(crate) active: bool,
    keys: Keys,
    /// The window's size, once laid out.
    size: (i32, i32),
    damage: [Rect; REGIONS],
    regions: usize,
    relayout: bool,
    full: bool,
}

impl Ui {
    /// A tree with no room yet: [`attach`](Ui::attach) gives it some.
    pub const fn new() -> Ui {
        Ui {
            nodes: &mut [],
            count: 0,
            text: &mut [],
            used: 0,
            focus: NONE,
            hover: NONE,
            pressed: NONE,
            buttons: 0,
            active: true,
            keys: Keys::new(),
            size: (0, 0),
            damage: [Rect::EMPTY; REGIONS],
            regions: 0,
            relayout: true,
            full: false,
        }
    }

    /// Build in `nodes` and keep text in `text` (static arrays: the tree
    /// is too big for a task); makes the root column.
    pub fn attach(&mut self, nodes: &'static mut [Node], text: &'static mut [u8]) {
        *self = Ui::new();
        self.nodes = nodes;
        self.text = text;
        if self.nodes.is_empty() {
            self.full = true;
            return;
        }
        self.nodes[0] = Node { kind: Kind::Column, stretch: (true, true), gap: GAP, pad: PAD, ..Node::EMPTY };
        self.count = 1;
    }

    /// A node or the tree's text ran out of room since it was attached.
    pub fn overflowed(&self) -> bool {
        self.full
    }

    /// Nodes in the tree.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub(crate) fn node(&self, i: usize) -> &Node {
        &self.nodes[i]
    }

    fn get(&self, id: Id) -> Option<&Node> {
        self.nodes[..self.count].get(id.0 as usize)
    }

    fn get_mut(&mut self, id: Id) -> Option<&mut Node> {
        self.nodes[..self.count].get_mut(id.0 as usize)
    }

    // ---- Building ----

    /// Add a node under `parent`, with `text` and room for `cap` bytes of
    /// it (at least the text's length).
    fn add(&mut self, parent: Id, kind: Kind, text: &str, cap: usize) -> Id {
        let p = parent.0 as usize;
        if p >= self.count || !self.nodes[p].kind.container() {
            return Id::NONE;
        }
        let cap = cap.max(text.len()).min(u16::MAX as usize);
        if self.count >= self.nodes.len() || self.used + cap > self.text.len() {
            self.full = true;
            return Id::NONE;
        }
        let i = self.count;
        let off = self.used;
        self.text[off..off + text.len()].copy_from_slice(text.as_bytes());
        self.used += cap;
        self.count += 1;
        self.nodes[i] = Node { kind, parent: p as u16, stretch: kind.stretch(), off: off as u16, len: text.len() as u16, cap: cap as u16, ..Node::EMPTY };
        if kind.container() {
            self.nodes[i].gap = GAP;
        }
        if kind == Kind::Spacer {
            self.nodes[i].grow = 1;
        }
        match self.nodes[p].last {
            NONE => self.nodes[p].first = i as u16,
            l => self.nodes[l as usize].next = i as u16,
        }
        self.nodes[p].last = i as u16;
        self.relayout = true;
        Id(i as u16)
    }

    /// A column under `parent`: children top to bottom. No padding (the
    /// root has some): see [`pad`](Ui::pad).
    pub fn column(&mut self, parent: Id) -> Id {
        self.add(parent, Kind::Column, "", 0)
    }

    /// A row under `parent`: children left to right.
    pub fn row(&mut self, parent: Id) -> Id {
        self.add(parent, Kind::Row, "", 0)
    }

    /// A label. Its text can change later ([`set_text`](Ui::set_text))
    /// up to its length now: [`label_room`](Ui::label_room) leaves more.
    pub fn label(&mut self, parent: Id, text: &str) -> Id {
        self.add(parent, Kind::Label, text, 0)
    }

    /// A label with room for `cap` bytes of text, as wide as `cap`
    /// characters.
    pub fn label_room(&mut self, parent: Id, text: &str, cap: usize) -> Id {
        let id = self.add(parent, Kind::Label, text, cap);
        self.min_size(id, cap as i32 * CHAR_W, 0);
        id
    }

    pub fn button(&mut self, parent: Id, text: &str) -> Id {
        self.add(parent, Kind::Button, text, 0)
    }

    pub fn checkbox(&mut self, parent: Id, text: &str, on: bool) -> Id {
        let id = self.add(parent, Kind::Check, text, 0);
        self.set_value(id, on as i32);
        id
    }

    /// A text field `cols` characters wide holding up to `cap` bytes.
    pub fn field(&mut self, parent: Id, text: &str, cap: usize, cols: i32) -> Id {
        let id = self.add(parent, Kind::Field, text, cap);
        if let Some(n) = self.get_mut(id) {
            n.max = cols.max(1);
            n.value = n.len as i32;
        }
        id
    }

    /// A slider from 0 to `max`, at `value`.
    pub fn slider(&mut self, parent: Id, value: i32, max: i32) -> Id {
        let id = self.add(parent, Kind::Slider, "", 0);
        if let Some(n) = self.get_mut(id) {
            n.max = max.max(1);
            n.value = value.clamp(0, n.max);
        }
        id
    }

    /// A progress bar from 0 to `max`, at `value`.
    pub fn progress(&mut self, parent: Id, value: i32, max: i32) -> Id {
        let id = self.add(parent, Kind::Progress, "", 0);
        if let Some(n) = self.get_mut(id) {
            n.max = max.max(1);
            n.value = value.clamp(0, n.max);
        }
        id
    }

    /// A list of `items` (lines split at `\n`), showing `rows` lines at a
    /// time, with room for `cap` bytes of items in all.
    pub fn list(&mut self, parent: Id, items: &str, rows: i32, cap: usize) -> Id {
        let id = self.add(parent, Kind::List, items, cap);
        if let Some(n) = self.get_mut(id) {
            n.rows = rows.max(1);
            n.value = -1;
        }
        let cols = items.split('\n').map(|l| rt::utf8::count(l.as_bytes()) as i32).max().unwrap_or(0);
        if let Some(n) = self.get_mut(id) {
            n.max = cols.max(8);
        }
        id
    }

    /// An area of at least `w` × `h` pixels that the app draws.
    pub fn area(&mut self, parent: Id, w: i32, h: i32) -> Id {
        let id = self.add(parent, Kind::Area, "", 0);
        self.min_size(id, w, h);
        id
    }

    /// Space that takes what is left along its parent's direction.
    pub fn spacer(&mut self, parent: Id) -> Id {
        self.add(parent, Kind::Spacer, "", 0)
    }

    pub fn separator(&mut self, parent: Id) -> Id {
        self.add(parent, Kind::Separator, "", 0)
    }

    // ---- Shaping ----

    /// The least size `id` takes (0 leaves that side to its content).
    pub fn min_size(&mut self, id: Id, w: i32, h: i32) {
        if let Some(n) = self.get_mut(id) {
            n.min = (w, h);
            self.relayout = true;
        }
    }

    /// Give `id` a share `weight` of the room its parent has to spare
    /// along its direction (0: none).
    pub fn grow(&mut self, id: Id, weight: u8) {
        if let Some(n) = self.get_mut(id) {
            n.grow = weight;
            self.relayout = true;
        }
    }

    /// Whether `id` stretches across a column and down a row.
    pub fn stretch(&mut self, id: Id, across: bool, down: bool) {
        if let Some(n) = self.get_mut(id) {
            n.stretch = (across, down);
            self.relayout = true;
        }
    }

    /// A container's space between children (`gap`) and around them
    /// (`pad`).
    pub fn spacing(&mut self, id: Id, gap: i32, pad: i32) {
        if let Some(n) = self.get_mut(id) {
            if n.kind.container() {
                (n.gap, n.pad) = (gap as i16, pad as i16);
                self.relayout = true;
            }
        }
    }

    /// Shorthand for a container's padding.
    pub fn pad(&mut self, id: Id, pad: i32) {
        if let Some(n) = self.get(id) {
            let gap = n.gap as i32;
            self.spacing(id, gap, pad);
        }
    }

    /// Hide or show `id` and what is in it; the layout closes the gap.
    pub fn show(&mut self, id: Id, shown: bool) {
        if let Some(n) = self.get_mut(id) {
            if n.hidden == shown {
                n.hidden = !shown;
                self.relayout = true;
            }
        }
    }

    /// Grey `id` out: it takes no input.
    pub fn enable(&mut self, id: Id, on: bool) {
        if let Some(n) = self.get_mut(id) {
            if n.disabled == on {
                n.disabled = !on;
                self.dirty(id);
            }
        }
        if !on && self.focus == id.0 {
            self.focus = NONE;
        }
    }

    /// Draw `id`'s text in `colour` (`None`: the theme's).
    pub fn colour(&mut self, id: Id, colour: Option<u32>) {
        if let Some(n) = self.get_mut(id) {
            n.colour = colour;
            self.dirty(id);
        }
    }

    // ---- State ----

    /// `id`'s text: a label's, button's, check box's or field's, or a
    /// list's items.
    pub fn text(&self, id: Id) -> &str {
        match self.get(id) {
            Some(n) => core::str::from_utf8(&self.text[n.off as usize..(n.off + n.len) as usize]).unwrap_or(""),
            None => "",
        }
    }

    /// Change `id`'s text, cut (at a character) to its room; false if it
    /// had to be cut. Labels keep their size: see
    /// [`label_room`](Ui::label_room).
    pub fn set_text(&mut self, id: Id, s: &str) -> bool {
        let Some(n) = self.get(id) else { return false };
        let (off, cap) = (n.off as usize, n.cap as usize);
        let b = rt::utf8::floor(s.as_bytes(), cap);
        if &self.text[off..off + n.len as usize] == b {
            return b.len() == s.len();
        }
        self.text[off..off + b.len()].copy_from_slice(b);
        let n = &mut self.nodes[id.0 as usize];
        n.len = b.len() as u16;
        match n.kind {
            Kind::Field => {
                n.value = n.len as i32;
                n.scroll = 0;
            }
            Kind::List => {
                n.value = n.value.min(count_lines(b) as i32 - 1);
                n.scroll = 0;
            }
            _ => {}
        }
        self.fit_field(id);
        self.dirty(id);
        b.len() == s.len()
    }

    /// A check box's state, a slider's or progress bar's value, a list's
    /// selected line (-1 for none), a field's cursor.
    pub fn value(&self, id: Id) -> i32 {
        self.get(id).map_or(0, |n| n.value)
    }

    pub fn checked(&self, id: Id) -> bool {
        self.value(id) != 0
    }

    /// Set what [`value`](Ui::value) gives, kept in range.
    pub fn set_value(&mut self, id: Id, v: i32) {
        let Some(n) = self.get(id) else { return };
        let v = match n.kind {
            Kind::Check => (v != 0) as i32,
            Kind::Slider | Kind::Progress => v.clamp(0, n.max),
            Kind::List => v.clamp(-1, count_lines(self.bytes(id)) as i32 - 1),
            Kind::Field => self.char_floor(id, v.clamp(0, n.len as i32)),
            _ => v,
        };
        let n = &mut self.nodes[id.0 as usize];
        if n.value != v {
            n.value = v;
            self.keep_visible(id);
            self.fit_field(id);
            self.dirty(id);
        }
    }

    /// A slider's or progress bar's largest value.
    pub fn set_max(&mut self, id: Id, max: i32) {
        if let Some(n) = self.get_mut(id) {
            n.max = max.max(1);
            n.value = n.value.min(n.max);
            self.dirty(id);
        }
    }

    /// Line `i` of a list.
    pub fn item(&self, id: Id, i: usize) -> &str {
        self.text(id).split('\n').nth(i).unwrap_or("")
    }

    /// Lines in a list.
    pub fn items(&self, id: Id) -> usize {
        count_lines(self.bytes(id))
    }

    /// The selected line of a list, if one is.
    pub fn selected(&self, id: Id) -> Option<usize> {
        usize::try_from(self.value(id)).ok()
    }

    /// The widget with the keyboard.
    pub fn focused(&self) -> Id {
        Id(self.focus)
    }

    /// Give `id` the keyboard (if it takes keys).
    pub fn set_focus(&mut self, id: Id) {
        let ok = self.get(id).is_some_and(|n| n.kind.focusable() && !n.disabled);
        let to = if ok { id.0 } else { NONE };
        if to != self.focus {
            let old = Id(self.focus);
            self.focus = to;
            self.dirty(old);
            self.dirty(id);
        }
    }

    /// Where layout put `id`, in window pixels.
    pub fn rect(&self, id: Id) -> Rect {
        self.get(id).map_or(Rect::EMPTY, |n| n.rect)
    }

    pub fn kind(&self, id: Id) -> Option<Kind> {
        self.get(id).map(|n| n.kind)
    }

    fn bytes(&self, id: Id) -> &[u8] {
        match self.get(id) {
            Some(n) => &self.text[n.off as usize..(n.off + n.len) as usize],
            None => &[],
        }
    }

    /// `at` moved back to the start of its character.
    fn char_floor(&self, id: Id, at: i32) -> i32 {
        let b = self.bytes(id);
        let mut i = (at.max(0) as usize).min(b.len());
        while i > 0 && i < b.len() && b[i] & 0xc0 == 0x80 {
            i -= 1;
        }
        i as i32
    }

    // ---- Damage ----

    /// `id` must be drawn again (an app calls it after changing what an
    /// area shows).
    pub fn dirty(&mut self, id: Id) {
        if let Some(n) = self.get(id) {
            if !n.hidden {
                let r = n.rect;
                self.damage_rect(r);
            }
        }
    }

    /// Everything must be drawn again.
    pub fn invalidate(&mut self) {
        let all = Rect::new(0, 0, self.size.0, self.size.1);
        self.damage = [Rect::EMPTY; REGIONS];
        self.damage[0] = all;
        self.regions = 1;
    }

    /// Lay the tree out again before the next paint (after changing what
    /// a label holds beyond its size, say).
    pub fn relayout(&mut self) {
        self.relayout = true;
    }

    /// Add `r` to the damage: as a rectangle of its own while there is
    /// room, else merged into the one it grows least.
    pub(crate) fn damage_rect(&mut self, r: Rect) {
        if r.is_empty() {
            return;
        }
        for d in &mut self.damage[..self.regions] {
            if d.intersect(&r) == r {
                return;
            }
            if !d.intersect(&r).is_empty() || r.intersect(d) == *d {
                *d = d.union(&r);
                return;
            }
        }
        if self.regions < REGIONS {
            self.damage[self.regions] = r;
            self.regions += 1;
            return;
        }
        let area = |x: Rect| x.w as i64 * x.h as i64;
        let best = (0..REGIONS).min_by_key(|&k| area(self.damage[k].union(&r)) - area(self.damage[k])).unwrap_or(0);
        self.damage[best] = self.damage[best].union(&r);
    }

    /// Something must be drawn.
    pub fn has_damage(&self) -> bool {
        self.regions > 0 || self.relayout
    }

    /// The damage since the last call, and none left. Lays the tree out
    /// first if it must be (which damages everything).
    pub fn take_damage(&mut self) -> ([Rect; REGIONS], usize) {
        if self.relayout {
            self.layout(self.size.0, self.size.1);
        }
        let d = (self.damage, self.regions);
        self.damage = [Rect::EMPTY; REGIONS];
        self.regions = 0;
        d
    }

    // ---- Layout ----

    /// The size the tree asks for: the window to open for it.
    pub fn preferred(&mut self) -> (i32, i32) {
        self.measure(0)
    }

    /// The window's size; lays the tree out in it.
    pub fn size(&self) -> (i32, i32) {
        self.size
    }

    /// Lay the tree out in a window of `w` × `h`; damages everything.
    pub fn layout(&mut self, w: i32, h: i32) {
        if self.count == 0 {
            return;
        }
        self.size = (w, h);
        self.measure(0);
        for n in &mut self.nodes[..self.count] {
            n.rect = Rect::EMPTY;
        }
        self.arrange(0, Rect::new(0, 0, w, h));
        self.relayout = false;
        for i in 0..self.count {
            self.fit_field(Id(i as u16));
            self.keep_visible(Id(i as u16));
        }
        self.invalidate();
    }

    fn children(&self, i: usize) -> Children<'_> {
        Children { ui: self, at: self.nodes[i].first }
    }

    /// The size node `i` asks for (kept in `want`).
    fn measure(&mut self, i: usize) -> (i32, i32) {
        let n = self.nodes[i];
        let text = &self.text[n.off as usize..(n.off + n.len) as usize];
        let chars = rt::utf8::count(text) as i32;
        let mut want = match n.kind {
            Kind::Column | Kind::Row => {
                let across = n.kind == Kind::Row;
                let (mut main, mut cross, mut k) = (0, 0, 0);
                let mut c = n.first;
                while c != NONE {
                    if !self.nodes[c as usize].hidden {
                        let (w, h) = self.measure(c as usize);
                        let (m, x) = if across { (w, h) } else { (h, w) };
                        main += m;
                        cross = cross.max(x);
                        k += 1;
                    }
                    c = self.nodes[c as usize].next;
                }
                main += n.gap as i32 * (k - 1).max(0);
                let p = 2 * n.pad as i32;
                if across {
                    (main + p, cross + p)
                } else {
                    (cross + p, main + p)
                }
            }
            Kind::Label => {
                let s = core::str::from_utf8(text).unwrap_or("");
                let cols = s.split('\n').map(|l| rt::utf8::count(l.as_bytes()) as i32).max().unwrap_or(0);
                (cols * CHAR_W, count_lines(text) as i32 * CHAR_H + 2 * LABEL_PAD_Y)
            }
            Kind::Button => (chars * CHAR_W + 2 * BUTTON_PAD_X, CHAR_H + 2 * BUTTON_PAD_Y),
            Kind::Check => (BOX + BOX_GAP + chars * CHAR_W, CHAR_H.max(BOX) + 4),
            Kind::Field => (n.max * CHAR_W + 2 * FIELD_PAD, CHAR_H + 2 * FIELD_PAD),
            Kind::Slider => (BAR_W, SLIDER_H),
            Kind::Progress => (BAR_W, PROGRESS_H),
            Kind::List => (n.max * CHAR_W + 2 * FIELD_PAD + 2, n.rows * ROW + 4),
            Kind::Area | Kind::Spacer => (0, 0),
            Kind::Separator => (1, 1),
        };
        want = (want.0.max(n.min.0), want.1.max(n.min.1));
        self.nodes[i].want = want;
        want
    }

    /// Put node `i` at `r`, and its children inside it.
    fn arrange(&mut self, i: usize, r: Rect) {
        self.nodes[i].rect = r;
        let n = self.nodes[i];
        if !n.kind.container() {
            return;
        }
        let across = n.kind == Kind::Row;
        let p = n.pad as i32;
        let inner = Rect::new(r.x + p, r.y + p, r.w - 2 * p, r.h - 2 * p);
        let (inner_main, inner_cross) = if across { (inner.w, inner.h) } else { (inner.h, inner.w) };
        let mut want_main = 0;
        let mut grow = 0u32;
        let mut k = 0;
        for c in self.children(i) {
            let cn = &self.nodes[c];
            if cn.hidden {
                continue;
            }
            want_main += if across { cn.want.0 } else { cn.want.1 };
            grow += cn.grow as u32;
            k += 1;
        }
        want_main += n.gap as i32 * (k - 1).max(0);
        let mut spare = (inner_main - want_main).max(0);
        let mut grow_left = grow;
        let mut at = if across { inner.x } else { inner.y };
        let mut c = n.first;
        while c != NONE {
            let ci = c as usize;
            let cn = self.nodes[ci];
            c = cn.next;
            if cn.hidden {
                continue;
            }
            let (mut main, cross) = if across { cn.want } else { (cn.want.1, cn.want.0) };
            if cn.grow > 0 && grow_left > 0 {
                let extra = spare * cn.grow as i32 / grow_left as i32;
                main += extra;
                spare -= extra;
                grow_left -= cn.grow as u32;
            }
            let stretch = if across { cn.stretch.1 } else { cn.stretch.0 };
            let cross = if stretch { inner_cross } else { cross.min(inner_cross) };
            // A row centres what does not stretch down it; a column keeps
            // it at the left.
            let cross_at = if across { inner.y + (inner_cross - cross) / 2 } else { inner.x };
            let cr = if across { Rect::new(at, cross_at, main, cross) } else { Rect::new(cross_at, at, cross, main) };
            self.arrange(ci, cr);
            at += main + n.gap as i32;
        }
    }

    /// Whether `i` or a container it is in is hidden.
    fn hidden(&self, mut i: u16) -> bool {
        while i != NONE {
            if self.nodes[i as usize].hidden {
                return true;
            }
            i = self.nodes[i as usize].parent;
        }
        false
    }

    /// A list's first line shown, moved so that its selected line shows.
    fn keep_visible(&mut self, id: Id) {
        let Some(n) = self.get(id) else { return };
        if n.kind != Kind::List {
            return;
        }
        let shown = ((n.rect.h - 4) / ROW).max(1);
        let total = count_lines(self.bytes(id)) as i32;
        let n = &mut self.nodes[id.0 as usize];
        if n.value >= 0 {
            if n.value < n.scroll {
                n.scroll = n.value;
            } else if n.value >= n.scroll + shown {
                n.scroll = n.value - shown + 1;
            }
        }
        n.scroll = n.scroll.clamp(0, (total - shown).max(0));
    }

    /// A field's first character shown, moved so that its cursor shows.
    fn fit_field(&mut self, id: Id) {
        let Some(n) = self.get(id) else { return };
        if n.kind != Kind::Field {
            return;
        }
        let cols = ((n.rect.w - 2 * FIELD_PAD) / CHAR_W).max(1);
        let at = rt::utf8::count(&self.bytes(id)[..n.value as usize]) as i32;
        let n = &mut self.nodes[id.0 as usize];
        if at < n.scroll {
            n.scroll = at;
        } else if at >= n.scroll + cols {
            n.scroll = at - cols + 1;
        }
    }

    // ---- Input ----

    /// The deepest shown node at `x, y`.
    fn hit(&self, x: i32, y: i32) -> u16 {
        let mut at = NONE;
        for i in 0..self.count {
            if self.nodes[i].rect.contains(x, y) && !self.nodes[i].hidden && !self.hidden(i as u16) {
                at = i as u16;
            }
        }
        at
    }

    /// The window got or lost the keyboard.
    pub fn window_focus(&mut self, on: bool) {
        if self.active != on {
            self.active = on;
            let f = Id(self.focus);
            self.dirty(f);
        }
    }

    /// The pointer is at `x, y` in the window with `buttons` held (bit 0
    /// the left button): hover, press, drag and click.
    pub fn pointer(&mut self, x: i32, y: i32, buttons: u64) -> Option<Action> {
        let was = self.buttons;
        self.buttons = buttons;
        let at = self.hit(x, y);
        let down = buttons & 1 != 0 && was & 1 == 0;
        let up = buttons & 1 == 0 && was & 1 != 0;
        if at != self.hover {
            let old = Id(self.hover);
            self.hover = at;
            if self.get(old).is_some_and(|n| n.kind == Kind::Button) {
                self.dirty(old);
            }
            if self.get(Id(at)).is_some_and(|n| n.kind == Kind::Button) {
                self.dirty(Id(at));
            }
        }
        let usable = |ui: &Ui, i: u16| ui.get(Id(i)).filter(|n| !n.disabled).map(|n| (n.kind, n.rect));
        if down {
            self.pressed = at;
            let (kind, r) = usable(self, at)?;
            if kind.focusable() {
                self.set_focus(Id(at));
            }
            let id = Id(at);
            return match kind {
                Kind::Button | Kind::Check => {
                    self.dirty(id);
                    None
                }
                Kind::Field => {
                    let col = (x - r.x - FIELD_PAD + CHAR_W / 2) / CHAR_W + self.nodes[at as usize].scroll;
                    let b = self.bytes(id);
                    let at_byte = rt::utf8::chars(b).take(col.max(0) as usize).map(|c| c.len_utf8()).sum::<usize>();
                    self.set_value(id, at_byte as i32);
                    self.dirty(id);
                    None
                }
                Kind::Slider => self.slide(id, x),
                Kind::List => {
                    let line = (y - r.y - 2) / ROW + self.nodes[at as usize].scroll;
                    if line >= 0 && (line as usize) < self.items(id) {
                        self.select(id, line)
                    } else {
                        None
                    }
                }
                Kind::Area => Some(Action { id, what: What::Pointer { x: x - r.x, y: y - r.y, buttons } }),
                _ => None,
            };
        }
        let held = self.pressed;
        if up {
            self.pressed = NONE;
            let (kind, r) = usable(self, held)?;
            let id = Id(held);
            self.dirty(id);
            return match kind {
                Kind::Button if held == at => Some(Action { id, what: What::Click }),
                Kind::Check if held == at => {
                    let on = !self.checked(id);
                    self.set_value(id, on as i32);
                    Some(Action { id, what: What::Toggle(on) })
                }
                Kind::Area => Some(Action { id, what: What::Pointer { x: x - r.x, y: y - r.y, buttons } }),
                _ => None,
            };
        }
        // Motion: a slider or area being dragged, or the pointer over an
        // area.
        if buttons & 1 != 0 {
            match usable(self, held) {
                Some((Kind::Slider, _)) => return self.slide(Id(held), x),
                Some((Kind::Area, r)) => return Some(Action { id: Id(held), what: What::Pointer { x: x - r.x, y: y - r.y, buttons } }),
                Some((Kind::Button, _)) => self.dirty(Id(held)),
                _ => {}
            }
            return None;
        }
        match usable(self, at) {
            Some((Kind::Area, r)) => Some(Action { id: Id(at), what: What::Pointer { x: x - r.x, y: y - r.y, buttons } }),
            _ => None,
        }
    }

    /// A slider's value for the pointer at `x`.
    fn slide(&mut self, id: Id, x: i32) -> Option<Action> {
        let n = self.get(id)?;
        let span = (n.rect.w - KNOB_W).max(1);
        let v = ((x - n.rect.x - KNOB_W / 2) * n.max + span / 2) / span;
        self.change(id, v)
    }

    fn change(&mut self, id: Id, v: i32) -> Option<Action> {
        let old = self.value(id);
        self.set_value(id, v);
        let v = self.value(id);
        (v != old).then_some(Action { id, what: What::Change(v) })
    }

    fn select(&mut self, id: Id, line: i32) -> Option<Action> {
        let old = self.value(id);
        self.set_value(id, line);
        let v = self.value(id);
        (v != old && v >= 0).then_some(Action { id, what: What::Select(v as usize) })
    }

    /// Move the keyboard to the next (or, with `back`, the previous)
    /// widget that takes keys.
    pub fn focus_next(&mut self, back: bool) {
        let n = self.count;
        if n == 0 {
            return;
        }
        let start = if self.focus == NONE { if back { 0 } else { n - 1 } } else { self.focus as usize };
        for k in 1..=n {
            let i = if back { (start + n * 2 - k) % n } else { (start + k) % n };
            let node = &self.nodes[i];
            if node.kind.focusable() && !node.disabled && !self.hidden(i as u16) {
                self.set_focus(Id(i as u16));
                return;
            }
        }
    }

    /// A key (Linux evdev code) went down (`down` 1) or up, with
    /// `modifiers` (`rt::keymap`'s, the layout included): Tab moves the
    /// keyboard, the focused widget takes the rest.
    pub fn key(&mut self, code: u64, down: bool, modifiers: u64) -> Option<Action> {
        if !down {
            return None;
        }
        if code == key::TAB {
            self.focus_next(modifiers & SHIFT != 0);
            return None;
        }
        let typed = self.keys.press(code, modifiers);
        let ch = typed.chars().first().copied().filter(|c| *c >= ' ' && *c != '\x7f');
        let id = Id(self.focus);
        let n = *self.get(id)?;
        if n.disabled {
            return None;
        }
        match n.kind {
            Kind::Button if code == key::ENTER || code == key::SPACE => Some(Action { id, what: What::Click }),
            Kind::Check if code == key::ENTER || code == key::SPACE => {
                let on = !self.checked(id);
                self.set_value(id, on as i32);
                Some(Action { id, what: What::Toggle(on) })
            }
            Kind::Slider => {
                let step = (n.max / 20).max(1);
                match code {
                    key::LEFT | key::DOWN => self.change(id, n.value - step),
                    key::RIGHT | key::UP => self.change(id, n.value + step),
                    key::PAGE_DOWN => self.change(id, n.value - 5 * step),
                    key::PAGE_UP => self.change(id, n.value + 5 * step),
                    key::HOME => self.change(id, 0),
                    key::END => self.change(id, n.max),
                    _ => None,
                }
            }
            Kind::List => {
                let last = self.items(id) as i32 - 1;
                let page = ((n.rect.h - 4) / ROW).max(1);
                match code {
                    key::UP => self.select(id, (n.value - 1).max(0)),
                    key::DOWN => self.select(id, (n.value + 1).min(last)),
                    key::PAGE_UP => self.select(id, (n.value - page).max(0)),
                    key::PAGE_DOWN => self.select(id, (n.value + page).min(last)),
                    key::HOME => self.select(id, 0),
                    key::END => self.select(id, last),
                    key::ENTER if n.value >= 0 => Some(Action { id, what: What::Submit }),
                    _ => None,
                }
            }
            Kind::Field => self.edit(id, code, typed.chars()),
            Kind::Area => Some(Action { id, what: What::Key { code, modifiers, ch } }),
            _ => None,
        }
    }

    /// A key in a field.
    fn edit(&mut self, id: Id, code: u64, chars: &[char]) -> Option<Action> {
        let n = *self.get(id)?;
        let (off, len, cap, at) = (n.off as usize, n.len as usize, n.cap as usize, n.value as usize);
        let prev = |ui: &Ui, i: usize| ui.char_floor(id, i as i32 - 1).max(0) as usize;
        let next = |ui: &Ui, i: usize| {
            let b = ui.bytes(id);
            let mut j = (i + 1).min(b.len());
            while j < b.len() && b[j] & 0xc0 == 0x80 {
                j += 1;
            }
            j
        };
        // Remove bytes `a..b` of the text.
        let cut = |ui: &mut Ui, a: usize, b: usize| {
            ui.text.copy_within(off + b..off + len, off + a);
            ui.nodes[id.0 as usize].len -= (b - a) as u16;
            ui.nodes[id.0 as usize].value = a as i32;
        };
        let changed = match code {
            key::ENTER => return Some(Action { id, what: What::Submit }),
            key::BACKSPACE if at > 0 => {
                let p = prev(self, at);
                cut(self, p, at);
                true
            }
            key::DELETE if at < len => {
                let q = next(self, at);
                cut(self, at, q);
                true
            }
            key::LEFT => {
                let p = prev(self, at);
                self.set_value(id, p as i32);
                false
            }
            key::RIGHT => {
                let q = next(self, at);
                self.set_value(id, q as i32);
                false
            }
            key::HOME => {
                self.set_value(id, 0);
                false
            }
            key::END => {
                self.set_value(id, len as i32);
                false
            }
            _ => {
                let mut buf = [0u8; 8];
                let mut k = 0;
                for c in chars.iter().filter(|c| **c >= ' ' && **c != '\x7f') {
                    k += c.encode_utf8(&mut buf[k..]).len();
                }
                if k == 0 || len + k > cap {
                    false
                } else {
                    self.text.copy_within(off + at..off + len, off + at + k);
                    self.text[off + at..off + at + k].copy_from_slice(&buf[..k]);
                    let n = &mut self.nodes[id.0 as usize];
                    n.len += k as u16;
                    n.value += k as i32;
                    true
                }
            }
        };
        self.fit_field(id);
        self.dirty(id);
        changed.then_some(Action { id, what: What::Edit })
    }
}

impl Default for Ui {
    fn default() -> Ui {
        Ui::new()
    }
}

/// Lines in `b` (at least one).
fn count_lines(b: &[u8]) -> usize {
    b.iter().filter(|&&c| c == b'\n').count() + 1
}

/// The children of a node, by index.
struct Children<'a> {
    ui: &'a Ui,
    at: u16,
}

impl Iterator for Children<'_> {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        if self.at == NONE {
            return None;
        }
        let i = self.at as usize;
        self.at = self.ui.nodes[i].next;
        Some(i)
    }
}
