//! # aes67-tx
//!
//! A standalone AES67 / RTP audio transmitter library extracted from
//! NativeSpatialPipe's AES67 output backend.
//!
//! The crate implements the sender side of an AES67 media stream:
//!
//! * a PTPv2 follower (two-step Sync/Follow_Up plus end-to-end Delay_Req) that
//!   provides the PTP-epoch media clock;
//! * packetization of interleaved `f32` PCM as big-endian L16 or L24 RTP over
//!   one or more IPv4 flows (48 kHz, 1 ms or 4 ms packet time, 1..=8 channels
//!   per flow, 1440-byte payload budget);
//! * an exact rational packet grid with configurable consume cushion,
//!   catch-up budget and send lead, plus a fractional-drain sample-clock servo;
//! * SDP generation and optional RFC 2974 SAP announcements;
//! * a safe session API: [`Sender`], configured with [`Config`].
//!
//! The default latency working point is the 1 ms profile: 10 ms host blocks,
//! a four-slot consume cushion (4 ms at 1 ms ptime), a 4 ms catch-up budget and
//! a send lead of `min(slot, 2 ms)`. [`Config::cushion_ms`],
//! [`Config::catch_up_ms`] and [`Config::send_lead_us`] override these values;
//! `None` keeps the historical default.
//!
//! ```no_run
//! use aes67_tx::{Config, Sender};
//! use std::net::Ipv4Addr;
//! use std::time::Duration;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut config = Config::new(2);
//! config.name = "studio-tx".into();
//! config.interface = Ipv4Addr::new(192, 0, 2, 10);
//! config.ptp.interface = config.interface;
//! config.destination = Ipv4Addr::new(239, 69, 0, 1);
//!
//! let mut sender = Sender::new(config)?; // blocks until PTP lock
//! // Submit 10 ms of interleaved stereo PCM on the host frame timeline.
//! sender.submit(0, &vec![0.0_f32; 480 * 2])?;
//! println!("{:?}", sender.poll_event());
//! println!("{:?}", sender.counters());
//! sender.stop(Duration::from_secs(2))?;
//! # Ok(())
//! # }
//! ```
//!
//! See the README for the architecture, wire behaviour and protocol notes.

pub mod config;
mod net;
pub mod ptp;
pub mod rtp;
pub mod sdp;
mod sender;
mod session;
pub mod time;

pub use config::{Config, ConfigError, FlowConfig, FlowError};
pub use sender::{Error, Event, EventKind, RingStats, Sender};
pub use session::{Counters, Pacing};
