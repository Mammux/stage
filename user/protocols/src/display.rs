//! The display protocol (GUI design, step 2): apps and the compositor.
//!
//! An app holds a capability to the compositor's display actor, badged
//! by whoever started it with a label the compositor shows in the title
//! bar. `#window` hands the compositor a read-only capability to the
//! app's surface buffer and the capability its events go to, and
//! answers with a window capability. Through that, `#present` shows a
//! frame of the surface and is answered once it is on screen: the frame
//! callback, and the app's only backpressure. When the app drops the
//! window capability (or dies), the window closes.
//!
//! Coordinates in events are signed, carried as two's complement words.

use abi::Delivery;

pub use crate::{Code, DecodeError, Outbound};

/// Height of the title bar and width of the border the compositor draws
/// around a window's surface, in pixels.
pub const TITLE_H: i32 = 20;
pub const BORDER: i32 = 2;
/// Events an app may be sent before it returns credit with `#ack`.
pub const EVENT_CREDIT: u64 = 32;
/// Most bytes of a `#title`.
pub const TITLE_MAX: usize = 64;

crate::messages! {
    /// Requests to the display actor and to window capabilities.
    pub request enum Request<'a> {
        /// To the display: a window for a surface of `frames` frames of
        /// `width` × `height` pixels, rows `stride` bytes apart; frame `k`
        /// starts `k × stride × height` bytes into the buffer.
        Window("window") { word width @ 0, word height @ 1, word stride @ 2, word frames @ 3, cap surface @ 0, cap events @ 1 },
        /// To the display (remote windows): a list window of `layers`
        /// layers of `width` × `height` pixels that the compositor keeps
        /// and draws into from `#draw`s; no buffer capability, so it
        /// works through a bridge proxy. Answered like `#window`.
        ListWindow("listwindow") { word width @ 0, word height @ 1, word layers @ 2, cap events @ 0 },
        /// To the display: the screen's size, so that an app can open a
        /// window that fits (a `#window` larger than the screen gets
        /// `#error(BadAddr)`). Answered with `#size`.
        Size("size") {},
        /// To a list window: draw `cmds` (a `drawlist`, at most 2 KiB).
        /// Answered `#ok` once drawn. `#present` then shows a layer, as a
        /// frame of a surface.
        Draw("draw") { payload cmds },
        /// To a window: show `frame`, of which `x, y, w, h` changed.
        Present("present") { word frame @ 0, word x @ 1, word y @ 2, word w @ 3, word h @ 4 },
        /// To a window: put the surface's top left at `x, y` on screen.
        Move("move") { word x @ 0, word y @ 1 },
        /// To a window: bring it to the front.
        Raise("raise") {},
        /// To a window: the app's own title, shown after its label.
        Title("title") { payload text },
        /// To a window: `n` more events may be sent.
        Ack("ack") { word n @ 0 },
        /// To a window: never answered while the window is open. When it
        /// closes for any reason (its label revoked, the compositor gone),
        /// the continuation is dropped and the app hears `#broken`.
        Watch("watch") {},
    }
}

crate::messages! {
    /// Answers from the compositor.
    pub reply enum Response {
        /// The window: its number, where its surface is on screen, and the
        /// window capability.
        Window("window") { word id @ 0, word x @ 1, word y @ 2, cap window @ 0 },
        /// The screen's size in pixels, answering `#size`.
        Size("size") { word width @ 0, word height @ 1 },
        Ok("ok") {},
        Error("error") { code code @ 0 },
    }
}

crate::messages! {
    /// Events from the compositor to an app's event capability (whose
    /// badge the app chose when it minted it).
    pub request enum Event {
        /// A key (Linux evdev code) went down (1) or up (0).
        Key("key") { word code @ 0, word down @ 1, word modifiers @ 2 },
        /// The pointer in surface coordinates, and the buttons held (bit
        /// 0 left, 1 right, 2 middle).
        Pointer("pointer") { word x @ 0, word y @ 1, word buttons @ 2 },
        /// The window got (1) or lost (0) the keyboard.
        Focus("focus") { word on @ 0 },
        /// The close box was clicked.
        Close("close") {},
    }
}

crate::messages! {
    /// Embedding (step 5): an app shows a plugin, running in another
    /// domain, in a rectangle of its window.
    pub request enum Embed {
        /// App to plugin: draw into `buffer` (writable), `width` ×
        /// `height` pixels with rows `stride` bytes apart, and tell `host`
        /// what changed.
        Start("plugin") { word width @ 0, word height @ 1, word stride @ 2, cap buffer @ 0, cap host @ 1 },
        /// Plugin to app: `x, y, w, h` of the buffer changed. Answered
        /// with `#ok` once the app's window shows it.
        Damage("damage") { word x @ 0, word y @ 1, word w @ 2, word h @ 3 },
    }
}

/// A decoded display or window request.
pub type Incoming<'a> = crate::Incoming<Request<'a>>;

/// Decode a display or window request; `Ok(None)` for other tags.
pub fn decode_request<'a>(d: &Delivery, payload: &'a [u8]) -> Result<Option<Incoming<'a>>, DecodeError> {
    Ok(Request::decode(d, payload)?.map(|r| crate::Incoming::new(d, r)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::delivery;
    use abi::{kind, tag, CapSlot};

    #[test]
    fn layouts() {
        let w = Request::Window { width: 300, height: 200, stride: 1200, frames: 2, surface: CapSlot(4), events: CapSlot(5) }.encode().message;
        assert_eq!((w.tag, w.data[..4] == [300, 200, 1200, 2], w.caps), (tag!("window"), true, [CapSlot(4), CapSlot(5)]));
        let p = Request::Present { frame: 1, x: 2, y: 3, w: 4, h: 5 }.encode().message;
        assert_eq!((p.tag, p.data), (tag!("present"), [1, 2, 3, 4, 5]));
        let t = Request::Title { text: b"clock" }.encode();
        assert_eq!((t.message.tag, t.payload), (tag!("title"), &b"clock"[..]));
        let page = delivery(tag!("title"), kind::REQUEST, [0; 5], b"clock");
        assert_eq!(decode_request(page.delivery(), page.payload()).unwrap().unwrap().request, Request::Title { text: b"clock" });
        let page = delivery(tag!("pointer"), kind::REQUEST, [(-3i64) as u64, 7, 1, 0, 0], &[]);
        assert_eq!(Event::decode(page.delivery(), &[]), Ok(Some(Event::Pointer { x: (-3i64) as u64, y: 7, buttons: 1 })));
        let e = Embed::Start { width: 160, height: 100, stride: 640, buffer: CapSlot(2), host: CapSlot(3) }.encode().message;
        assert_eq!((e.tag, e.data[..3] == [160, 100, 640], e.caps), (tag!("plugin"), true, [CapSlot(2), CapSlot(3)]));
        let page = delivery(tag!("damage"), kind::REQUEST, [1, 2, 3, 4, 0], &[]);
        assert_eq!(Embed::decode(page.delivery(), &[]), Ok(Some(Embed::Damage { x: 1, y: 2, w: 3, h: 4 })));
        let l = Request::ListWindow { width: 220, height: 248, layers: 3, events: CapSlot(5) }.encode().message;
        assert_eq!((l.tag, l.data[..3] == [220, 248, 3], l.caps[0]), (tag!("listwindow"), true, CapSlot(5)));
        let page = delivery(tag!("draw"), kind::REQUEST, [0; 5], &[2, 0]);
        assert_eq!(decode_request(page.delivery(), page.payload()).unwrap().unwrap().request, Request::Draw { cmds: &[2, 0] });
        let r = Response::Window { id: 3, x: 40, y: 60, window: CapSlot(9) }.encode().message;
        assert_eq!((r.data[0], r.data[1], r.data[2], r.caps[0]), (3, 40, 60, CapSlot(9)));
        let page = delivery(tag!("size"), kind::REQUEST, [0; 5], &[]);
        assert_eq!(decode_request(page.delivery(), page.payload()).unwrap().unwrap().request, Request::Size);
        let s = Response::Size { width: 640, height: 480 }.encode().message;
        assert_eq!((s.tag, s.data[..2] == [640, 480]), (tag!("size"), true));
    }
}
