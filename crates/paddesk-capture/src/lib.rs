#![deny(unsafe_op_in_unsafe_fn)]

mod cursor;
pub use cursor::*;

#[cfg(windows)]
mod dxgi;
#[cfg(windows)]
pub use dxgi::*;
