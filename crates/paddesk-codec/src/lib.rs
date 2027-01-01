#![deny(unsafe_op_in_unsafe_fn)]

mod annex_b;
mod nv12;
mod policy;
pub use annex_b::{annex_b_units, inspect_annex_b, AccessUnitInfo, AnnexBError, ParameterSets};
pub use nv12::{pack_nv12, Nv12LayoutError};
pub use paddesk_protocol::CodecId;
pub use policy::*;

#[cfg(windows)]
mod adapter;
#[cfg(windows)]
mod converter;
#[cfg(all(test, windows))]
mod gpu_pattern;
#[cfg(windows)]
mod wmf;

#[cfg(windows)]
pub use adapter::adapter_tier;
#[cfg(windows)]
pub use converter::*;
#[cfg(windows)]
pub use wmf::*;
