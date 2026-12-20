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
//! An app draws the tree with [`Ui::paint`] into the frame not on
//! screen, feeds it the window's events ([`Ui::pointer`], [`Ui::key`])
//! and acts on what they return.
#![no_std]

pub use rt;

mod paint;
mod tree;

pub use paint::{theme, Painter};
pub use rt::gfx::{rgb, Draw, Rect};
pub use tree::{key, metrics, Action, Id, Kind, Node, Ui, What};
