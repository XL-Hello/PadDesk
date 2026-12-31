//! PadDesk LAN transport and the Phase 1 USB tunnel contract.
//!
//! For a LAN connection, advertise the identity's discovery ID and pass that
//! ID to the connector. Use the full identity ID in ClientHello/ServerHello.
//! On an unpaired session, the application displays the host-generated PIN,
//! exchanges PairChallenge/PairConfirm on Control, and waits for both
//! endpoints to verify the corresponding proof before starting media.
//!
//! For video, packetize using the sender's current QUIC datagram limit. The
//! receiver feeds tagged video datagrams to the reassembler, drains it after
//! frame delivery, and polls at its next deadline to trigger PLI on silence.

#![forbid(unsafe_code)]

pub mod abr;
#[cfg(not(target_os = "android"))]
pub mod adb;
pub mod discovery;
pub mod fec;
pub mod identity;
pub mod quic;
mod session;
pub mod usb;
pub mod usb_session;

pub use session::{PadDeskSession, SessionReceiver, SessionSender};

pub use quic::{
    Datagram, ReceivedMessage, TransportError, TransportReceiver, TransportSender, TransportSession,
};

use std::future::Future;

/// Establishes sessions using a backend-specific address.
pub trait Transport: Send + Sync {
    type Address: Send;
    type Error: std::error::Error + Send + Sync + 'static;

    fn connect(
        &self,
        address: Self::Address,
    ) -> impl Future<Output = Result<TransportSession, Self::Error>> + Send;

    fn accept(&self) -> impl Future<Output = Result<TransportSession, Self::Error>> + Send;
}
