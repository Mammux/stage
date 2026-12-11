//! Typed wire protocols shared by Stage user-space services and clients.
#![no_std]

pub mod fs;

use abi::Message;

/// A message and its borrowed bulk payload, ready for `rt::send_buf`.
#[derive(Clone, Copy, Debug)]
pub struct Outbound<'a> {
    pub message: Message,
    pub payload: &'a [u8],
}

impl<'a> Outbound<'a> {
    pub const fn new(message: Message, payload: &'a [u8]) -> Self {
        Self { message, payload }
    }
}
