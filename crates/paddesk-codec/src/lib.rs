#![deny(unsafe_op_in_unsafe_fn)]

mod annex_b;
pub use annex_b::{annex_b_units, inspect_annex_b, AccessUnitInfo, AnnexBError, ParameterSets};
pub use paddesk_protocol::CodecId;

#[cfg(windows)]
mod converter;
#[cfg(windows)]
mod wmf;

#[cfg(windows)]
pub use converter::*;
#[cfg(windows)]
pub use wmf::*;
