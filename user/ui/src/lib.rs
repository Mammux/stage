//! Stage's GUI toolkit: widgets for windowed programs.
//!
//! The GUI design gives each app actor one widget tree. A [`Ui`] holds
//! it: columns and rows that lay out labels, buttons, check boxes, text
//! fields, sliders, progress bars, lists, separators, spacers and areas
//! the app draws itself. It needs no heap: nodes and their text live in
//! static arrays the app sizes. The tree
//!
//! * lays itself out from what each widget asks for, with weights for
//!   spare room ([`Ui::grow`]);
//! * takes the window's pointer and key events and turns them into
//!   [`Action`]s: hover, press and click; the keyboard focus, moved by
//!   clicking and by Tab and Shift+Tab; typing and editing in fields
//!   (UTF-8, dead keys and the layout from `rt::keymap`); dragging and
//!   arrow keys on sliders and lists;
//! * keeps the damage, as a few rectangles, and draws only that, through
//!   `rt::gfx::Draw`: into a surface's pixels, or as draw-list commands
//!   for a list window, so toolkit apps also show on another instance.
//!
//! The [`host`] does the rest of a graphical program: set-up, the window
//! (surface or list), double buffering, presents, event credit, ticks,
//! reopening after a compositor restart and exiting. An app is a type
//! that implements [`App`]:
//!
//! ```ignore
//! struct Hello { button: Id, label: Id, clicks: u32 }
//!
//! impl App for Hello {
//!     fn build(&mut self, ui: &mut Ui, ctx: &mut Ctx, _args: &Args) {
//!         ctx.set_title("Hello");
//!         self.label = ui.label_room(Id::ROOT, "Not clicked yet", 24);
//!         self.button = ui.button(Id::ROOT, "Click me");
//!     }
//!     fn action(&mut self, ui: &mut Ui, _ctx: &mut Ctx, a: Action) {
//!         if a.id == self.button && a.what == What::Click {
//!             self.clicks += 1;
//!             ui.set_text(self.label, "Clicked");
//!         }
//!     }
//! }
//!
//! ui::app!("hello", Hello = Hello { button: Id::NONE, label: Id::NONE, clicks: 0 }, nodes: 8, text: 64);
//! ```
//!
//! Run it from the terminal window's shell (`run hello &`): the root
//! actor gives it a display there. `run hello lists &` draws through a
//! list window.
#![no_std]

pub use rt;

pub mod host;
mod paint;
mod tree;

pub use host::{App, Ctx};
pub use paint::{theme, Painter};
pub use rt::gfx::{rgb, Draw, Rect};
pub use rt::program::Args;
pub use tree::{key, metrics, Action, Id, Kind, Node, Ui, What};

/// Make a program of `App` type `$ty`, started as `$init`, named `$name`
/// (in messages), with room for `nodes` widgets and `text` bytes of their
/// text. It defines the statics, the handler and the entry point, and a
/// manifest asking for a window (and whatever else `manifest:` lists, as
/// `rt::manifest!` takes it).
#[macro_export]
macro_rules! app {
    ($name:literal, $ty:ty = $init:expr, nodes: $n:expr, text: $t:expr) => {
        $crate::app!($name, $ty = $init, nodes: $n, text: $t, manifest: (window));
    };
    ($name:literal, $ty:ty = $init:expr, nodes: $n:expr, text: $t:expr, manifest: ($($need:tt)*)) => {
        static mut __UI_APP: $ty = $init;
        static mut __UI_NODES: [$crate::Node; $n] = [$crate::Node::EMPTY; $n];
        static mut __UI_TEXT: [u8; $t] = [0; $t];
        static mut __UI_TREE: $crate::Ui = $crate::Ui::new();
        static __UI_QUEUE: $crate::rt::display::Queue = $crate::rt::display::Queue::new();
        static mut __UI_HOST: $crate::host::Host = $crate::host::Host::new($name, &__UI_QUEUE);
        static mut __UI_EXEC: $crate::host::Exec = $crate::host::Exec::new();

        fn __ui_parts() -> $crate::host::Parts<$ty> {
            // SAFETY: an actor's handlers run one at a time, and the host
            // takes these afresh after every `.await`.
            unsafe {
                $crate::host::Parts {
                    app: &mut *core::ptr::addr_of_mut!(__UI_APP),
                    ui: &mut *core::ptr::addr_of_mut!(__UI_TREE),
                    host: &mut *core::ptr::addr_of_mut!(__UI_HOST),
                    exec: &mut *core::ptr::addr_of_mut!(__UI_EXEC),
                }
            }
        }

        fn __ui_handler(_state: usize, d: &'static $crate::rt::abi::Delivery) {
            let p = __ui_parts();
            if p.host.attach_once() {
                // SAFETY: as above; the tree keeps these from now on.
                unsafe { p.ui.attach(&mut *core::ptr::addr_of_mut!(__UI_NODES), &mut *core::ptr::addr_of_mut!(__UI_TEXT)) };
            }
            $crate::host::handle(d, __ui_parts);
        }

        $crate::rt::manifest!($($need)*);
        $crate::rt::entry!(_start, __ui_handler);
    };
}
