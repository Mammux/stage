//! `messages!`: a protocol's message enum, its encoder and its decoder,
//! from one table of tags and fields (design doc, "Typed protocols").
//!
//! ```ignore
//! messages! {
//!     /// Requests understood by the file system.
//!     pub request enum Request<'a> {
//!         Open("open") { payload name },
//!         Read("read") { word file @ 0, word offset @ 1 },
//!         List("list") {},
//!     }
//! }
//! ```
//!
//! Each variant names its tag and its fields, each with where it travels:
//!
//! | field          | type       | on the wire                       |
//! |----------------|------------|-----------------------------------|
//! | `word x @ i`   | `u64`      | data word `i`                     |
//! | `code x @ i`   | [`Code`]   | data word `i`, an `#error` code   |
//! | `cap x @ i`    | `CapSlot`  | capability `i`                    |
//! | `payload x`    | `&[u8]`    | the payload, its length checked   |
//!
//! A `request enum` gets `decode(d, payload) -> Result<Option<Self>, _>`:
//! `Ok(None)` for a tag that is not one of its variants, and an error if a
//! known tag does not arrive as a request. A `reply enum` gets
//! `decode(d, payload) -> Result<Self, _>`: `#broken` and unknown tags are
//! errors. Both get `encode(self) -> Outbound` and `is_tag(tag)`.
//!
//! The lifetime is needed only when a variant has a payload; an enum
//! without one is written without it.
//!
//! [`Code`]: crate::Code

#[doc(hidden)]
#[macro_export]
macro_rules! __field_ty {
    (word, $lt:lifetime) => { u64 };
    (code, $lt:lifetime) => { $crate::Code };
    (cap, $lt:lifetime) => { $crate::__abi::CapSlot };
    (payload, $lt:lifetime) => { &$lt [u8] };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __field_put {
    ($m:ident, $p:ident, word $f:ident @ $i:literal) => { $m.data[$i] = $f; };
    ($m:ident, $p:ident, code $f:ident @ $i:literal) => { $m.data[$i] = $f.code(); };
    ($m:ident, $p:ident, cap $f:ident @ $i:literal) => { $m.caps[$i] = $f; };
    ($m:ident, $p:ident, payload $f:ident) => { $p = $f; };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __field_get {
    ($d:ident, $p:ident, word $f:ident @ $i:literal) => { $d.data[$i] };
    ($d:ident, $p:ident, code $f:ident @ $i:literal) => { $crate::Code::from_code($d.data[$i] as i64) };
    ($d:ident, $p:ident, cap $f:ident @ $i:literal) => { $d.caps[$i] };
    ($d:ident, $p:ident, payload $f:ident) => { $crate::checked_payload($d, $p)? };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __messages_kind {
    // Requests: other tags are not ours; ours must come as requests.
    (request, $name:ident, [$($sig:tt)*], $d:ident, $known:expr, $fields:expr) => {
        /// Decode `d` with the payload of the same delivery. `Ok(None)` if
        /// its tag is not one of these requests.
        #[allow(unused_variables)]
        pub $($sig)* -> Result<Option<Self>, $crate::DecodeError> {
            if !$known {
                return Ok(None);
            }
            if $d.kind != $crate::__abi::kind::REQUEST {
                return Err($crate::DecodeError::WrongKind { expected: $crate::__abi::kind::REQUEST, actual: $d.kind });
            }
            $fields.map(Some)
        }
    };
    // Replies: only answers (or #broken) to an ask of ours.
    (reply, $name:ident, [$($sig:tt)*], $d:ident, $known:expr, $fields:expr) => {
        /// Decode an answer with the payload of the same delivery. For an
        /// `rt::exec::Reply`, call this inside `with_payload`.
        #[allow(unused_variables)]
        pub $($sig)* -> Result<Self, $crate::DecodeError> {
            if $d.kind == $crate::__abi::kind::BROKEN {
                return Err($crate::DecodeError::Broken($d.data[0]));
            }
            if $d.kind != $crate::__abi::kind::REPLY {
                return Err($crate::DecodeError::WrongKind { expected: $crate::__abi::kind::REPLY, actual: $d.kind });
            }
            if !$known {
                return Err($crate::DecodeError::UnknownTag($d.tag));
            }
            $fields
        }
    };
}

/// The enum itself, one variant at a time: a variant without fields is a
/// unit variant (`Request::List`), the others have named fields.
#[doc(hidden)]
#[macro_export]
macro_rules! __messages_enum {
    ([$($meta:tt)*] $vis:vis $name:ident [$($gen:tt)*] $lt:lifetime [$($acc:tt)*]) => {
        $($meta)*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        $vis enum $name $($gen)* { $($acc)* }
    };
    ([$($meta:tt)*] $vis:vis $name:ident [$($gen:tt)*] $lt:lifetime [$($acc:tt)*]
     [$($vmeta:tt)*] $var:ident {} $($rest:tt)*) => {
        $crate::__messages_enum! { [$($meta)*] $vis $name [$($gen)*] $lt [$($acc)* $($vmeta)* $var,] $($rest)* }
    };
    ([$($meta:tt)*] $vis:vis $name:ident [$($gen:tt)*] $lt:lifetime [$($acc:tt)*]
     [$($vmeta:tt)*] $var:ident { $( $fk:ident $f:ident ),+ } $($rest:tt)*) => {
        $crate::__messages_enum! {
            [$($meta)*] $vis $name [$($gen)*] $lt
            [$($acc)* $($vmeta)* $var { $( $f: $crate::__field_ty!($fk, $lt) ),+ },]
            $($rest)*
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __messages_impl {
    (
        [$($meta:tt)*] $vis:vis $kind:ident $name:ident [$($gen:tt)*] $lt:lifetime $plt:lifetime
        { $( [$($vmeta:tt)*] $var:ident ($tag:literal) { $( $fk:ident $f:ident $(@ $i:literal)? ),* } )* }
    ) => {
        $crate::__messages_enum! {
            [$($meta)*] $vis $name [$($gen)*] $lt []
            $( [$($vmeta)*] $var { $( $fk $f ),* } )*
        }

        impl $($gen)* From<$name $($gen)*> for $crate::Outbound<$lt> {
            fn from(m: $name $($gen)*) -> Self {
                m.encode()
            }
        }

        impl $($gen)* $name $($gen)* {
            /// The message and payload that carry `self`.
            #[allow(unused_mut, unused_assignments)]
            pub fn encode(self) -> $crate::Outbound<$lt> {
                match self {
                    $( Self::$var { $($f),* } => {
                        let mut m = $crate::__abi::Message::new($crate::__abi::tag!($tag));
                        let mut p: &$lt [u8] = &[];
                        $( $crate::__field_put!(m, p, $fk $f $(@ $i)?); )*
                        $crate::Outbound::new(m, p)
                    } )*
                }
            }

            /// Whether `t` is the tag of one of these messages.
            pub const fn is_tag(t: u64) -> bool {
                false $( || t == $crate::__abi::tag!($tag) )*
            }

            $crate::__messages_kind!($kind, $name, [fn decode(d: &$crate::__abi::Delivery, payload: &$plt [u8])], d, Self::is_tag(d.tag), (|| {
                $( if d.tag == $crate::__abi::tag!($tag) {
                    return Ok(Self::$var { $( $f: $crate::__field_get!(d, payload, $fk $f $(@ $i)?) ),* });
                } )*
                Err($crate::DecodeError::UnknownTag(d.tag))
            })());
        }
    };
}

/// See the module documentation.
#[macro_export]
macro_rules! messages {
    (
        $(#[$meta:meta])*
        $vis:vis $kind:ident enum $name:ident <$lt:lifetime> {
            $( $(#[$vmeta:meta])* $var:ident ($tag:literal) { $( $fk:ident $f:ident $(@ $i:literal)? ),* $(,)? } ),* $(,)?
        }
    ) => {
        $crate::__messages_impl! {
            [$(#[$meta])*] $vis $kind $name [<$lt>] $lt $lt
            { $( [$(#[$vmeta])*] $var ($tag) { $( $fk $f $(@ $i)? ),* } )* }
        }
    };
    (
        $(#[$meta:meta])*
        $vis:vis $kind:ident enum $name:ident {
            $( $(#[$vmeta:meta])* $var:ident ($tag:literal) { $( $fk:ident $f:ident $(@ $i:literal)? ),* $(,)? } ),* $(,)?
        }
    ) => {
        $crate::__messages_impl! {
            [$(#[$meta])*] $vis $kind $name [] 'static '_
            { $( [$(#[$vmeta])*] $var ($tag) { $( $fk $f $(@ $i)? ),* } )* }
        }
    };
}
