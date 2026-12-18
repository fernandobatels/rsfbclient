//! Firebird client implementation in pure rust

mod arc4;
mod blr;
mod chacha;
mod client;
mod consts;
mod events;
mod raw;
mod services;
mod srp;
mod status_map;
mod util;
mod wire;
mod xsqlda;

pub use client::{
    DbHandle, RustFbClient, RustFbClientAttachmentConfig, StmtHandle, SvcHandle, TrHandle,
};
pub use raw::RawValue;
pub use services::RustServiceManager;

#[cfg(feature = "fuzz_testing")]
pub use self::{blr::*, wire::*, xsqlda::*};
