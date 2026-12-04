//! `FirebirdConnection` implementation for the native fbclient

pub(crate) mod column;
mod connection;
pub(crate) mod ibase;
pub(crate) mod params;
pub mod services;
pub(crate) mod status;
#[cfg(feature = "dynamic_loading")]
mod tcp_transport;
pub(crate) mod varchar;
pub(crate) mod xsqlda;

pub use connection::{NativeFbAttachmentConfig, NativeFbClient, RemoteConfig, WireCrypt};

pub use connection::{DynLink, DynLoad, LinkageMarker};

pub use services::NativeServiceManager;

pub mod managed;
