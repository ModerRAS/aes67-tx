//! High-level sender configuration and validation.
//!
//! [`Config`] is the caller-facing description of an AES67 transmit session.
//! It validates every setting and resolves the session defaults (flow plan,
//! labels, channel map, SSRCs, buffer sizes) into the runtime configuration
//! used by the sender worker. No socket is opened and no thread is started
//! here.

use crate::{
    ptp,
    rtp::{Encoding, Flow},
    session::{
        Config as SessionConfig, Pacing, catch_up_slots, cushion_slots, resolve_send_lead_ns,
    },
    time::{
        NS_PER_MS, PacketTiming, SUPPORTED_PACKET_TIMES_US, SUPPORTED_SAMPLE_RATES, TimestampMode,
    },
};
use std::{
    fmt,
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

/// Total per-session channel ceiling.
pub const MAX_CHANNELS: usize = 256;
/// Maximum number of RTP flows in one session.
pub const MAX_FLOWS: usize = 8;
/// AES67 media-profile channel ceiling per flow (1-8 channels).
pub const STANDARD_FLOW_CHANNELS: usize = 8;

pub const DEFAULT_PORT: u16 = 5004;
pub const DEFAULT_DESTINATION: Ipv4Addr = Ipv4Addr::new(239, 69, 0, 1);
pub const DEFAULT_TTL: u8 = 32;
pub const DEFAULT_PAYLOAD_TYPE: u8 = 96;
pub const DEFAULT_SAP_ADDRESS: Ipv4Addr = Ipv4Addr::new(224, 2, 127, 254);
pub const DEFAULT_SAP_INTERVAL_MS: u32 = 30_000;
pub const DEFAULT_BUFFER_MS: u32 = 100;
pub const DEFAULT_PREBUFFER_MS: u32 = 10;
/// Cushion budget used when `Config::cushion_ms` is `None` for catch-up.
pub const DEFAULT_CUSHION_MS: u32 = 4;
pub const DEFAULT_LOCK_TIMEOUT_MS: u32 = 8_000;
pub const DEFAULT_SESSION_NAME: &str = "aes67-tx";

/// One RTP flow for an explicit layout. When [`Config::flows`] is empty the
/// sender derives a balanced plan from [`Config::destination`],
/// [`Config::port`] and [`Config::ssrc_base`]; explicit rows are used as
/// given, after validation.
///
/// `ssrc == 0` selects `ssrc_base + flow_index` (the same automatic SSRC the
/// generated plan uses), so a caller only needs to set it for an override.
#[derive(Clone, Debug)]
pub struct FlowConfig {
    /// RTP destination address and port. Must be unicast or multicast, never
    /// unspecified or the limited broadcast address. The port must be even.
    pub destination: SocketAddrV4,
    /// Source interface address used to bind the sending socket and select
    /// the multicast egress interface. `0.0.0.0` lets the OS choose.
    pub interface: Ipv4Addr,
    /// Multicast TTL (ignored for unicast). Zero is rejected.
    pub ttl: u8,
    /// Synchronization source identifier. Zero selects `ssrc_base + index`.
    pub ssrc: u32,
    /// First output channel carried by this flow, zero-based.
    pub offset: usize,
    /// Channels carried by this flow, 1..=min(8, payload budget).
    pub channels: usize,
    /// RTP payload type, 96..=127.
    pub payload_type: u8,
    /// Emit an RFC 4570 source filter in the SDP for a multicast flow.
    pub source_filter: bool,
}

impl FlowConfig {
    /// Resolves this row into the runtime flow description.
    fn resolve(self, index: usize, base_ssrc: u32, flow_cap: usize) -> Result<Flow, FlowError> {
        if self.channels == 0 || self.channels > flow_cap {
            return Err(FlowError::Channels {
                channels: self.channels,
                max: flow_cap,
            });
        }
        let ip = *self.destination.ip();
        if !endpoint(ip) {
            return Err(FlowError::Destination(ip));
        }
        if !interface(self.interface) {
            return Err(FlowError::Interface(self.interface));
        }
        if !even_port(self.destination.port()) {
            return Err(FlowError::Port(self.destination.port()));
        }
        if self.ttl == 0 {
            return Err(FlowError::Ttl);
        }
        if !(96..=127).contains(&self.payload_type) {
            return Err(FlowError::PayloadType(self.payload_type));
        }
        let ssrc = if self.ssrc == 0 {
            base_ssrc.wrapping_add(index as u32)
        } else {
            self.ssrc
        };
        Ok(Flow {
            destination: self.destination,
            interface: self.interface,
            ttl: self.ttl,
            ssrc,
            offset: self.offset,
            channels: self.channels,
            payload_type: self.payload_type,
            source_filter: self.source_filter,
        })
    }
}

/// Why an explicit flow row was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowError {
    Channels { channels: usize, max: usize },
    Offset { expected: usize, actual: usize },
    Destination(Ipv4Addr),
    Interface(Ipv4Addr),
    Port(u16),
    Ttl,
    PayloadType(u8),
    DuplicateSsrc(u32),
    DuplicateDestination(SocketAddrV4),
    DuplicateMulticastGroup(Ipv4Addr),
}

impl fmt::Display for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channels { channels, max } => {
                write!(f, "flow carries {channels} channels, allowed 1..={max}")
            }
            Self::Offset { expected, actual } => {
                write!(f, "flow offset {actual} does not continue at {expected}")
            }
            Self::Destination(ip) => write!(f, "invalid RTP destination {ip}"),
            Self::Interface(ip) => write!(f, "invalid source interface {ip}"),
            Self::Port(port) => write!(f, "RTP port {port} is not a valid even media port"),
            Self::Ttl => write!(f, "multicast TTL must be non-zero"),
            Self::PayloadType(pt) => write!(f, "payload type {pt} is outside 96..=127"),
            Self::DuplicateSsrc(ssrc) => write!(f, "duplicate SSRC {ssrc:#010x}"),
            Self::DuplicateDestination(destination) => {
                write!(f, "duplicate RTP destination {destination}")
            }
            Self::DuplicateMulticastGroup(group) => {
                write!(f, "multicast group {group} is used by more than one flow")
            }
        }
    }
}

/// A configuration value was rejected. The variant names the offending field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// `channels` must be 1..=256.
    Channels(usize),
    /// `inputs` must be 1..=256.
    InputChannels(usize),
    /// The layout does not fit the AES67 flow limits: at most eight flows of
    /// at most eight channels (fewer if the 1440-byte RTP payload budget
    /// allows less) are possible.
    TooManyChannels {
        channels: usize,
        per_flow_capacity: usize,
        max_flows: usize,
    },
    /// Only 48 kHz is implemented.
    UnsupportedSampleRate(u32),
    /// Only 1000 us (1 ms) and 4000 us (4 ms) are implemented.
    UnsupportedPacketTime(u32),
    /// `sample_rate`/`packet_time_us` pair is not an AES67 Table 2 row.
    UnsupportedTiming {
        sample_rate: u32,
        packet_time_us: u32,
    },
    /// A custom channel map must have exactly `channels` entries.
    ChannelMapLength { expected: usize, actual: usize },
    /// A channel-map entry points outside the interleaved input.
    ChannelMapIndex {
        channel: usize,
        value: usize,
        inputs: usize,
    },
    /// A custom label vector must have exactly `channels` entries.
    LabelsLength { expected: usize, actual: usize },
    /// Label is empty, longer than 48 bytes, or contains a control character
    /// or comma.
    InvalidLabel(usize),
    /// Session name is empty, longer than 128 bytes, or contains a control
    /// character.
    InvalidName,
    /// Ring capacity is outside 8..=1024 ms.
    BufferSize(u32),
    /// Prebuffer is longer than the ring (or 1000 ms) and must be non-zero.
    PrebufferSize(u32),
    /// Ring cushion is zero or leaves no room for one packet in the ring.
    Cushion {
        ms: u32,
        slot_us: u32,
        capacity_frames: usize,
    },
    /// Catch-up budget exceeds the actual resolved cushion duration.
    CatchUp { ms: u32, max_ms: u32 },
    /// Send lead is longer than one packet slot.
    SendLead { us: u32, max_us: u32 },
    /// PTP lock timeout is outside 100..=120000 ms.
    LockTimeout(u32),
    /// Holdover is neither disabled (0) nor in 1000..=3000 ms.
    Holdover(u32),
    /// SAP interval is outside 1000..=300000 ms.
    SapInterval(u32),
    /// The SAP group must be a multicast address.
    SapAddress(Ipv4Addr),
    /// The RTP source interface cannot be multicast or broadcast.
    SourceInterface(Ipv4Addr),
    /// The default RTP destination must be unicast or multicast, not
    /// unspecified or limited broadcast.
    Destination(Ipv4Addr),
    /// The base RTP port must be even and at least 1024.
    Port(u16),
    /// TTL must be non-zero.
    Ttl,
    /// The default payload type is outside 96..=127.
    PayloadType(u8),
    /// PTP domain is outside 0..=127.
    PtpDomain(u8),
    /// The PTP multicast group must be multicast.
    PtpMulticast(Ipv4Addr),
    /// The PTP interface cannot be multicast or broadcast.
    PtpInterface(Ipv4Addr),
    /// The PTP unicast master must be a unicast endpoint.
    PtpMaster(Ipv4Addr),
    /// PTP event and general ports must be non-zero and different.
    PtpPorts { event: u16, general: u16 },
    /// At most eight explicit flows are accepted.
    FlowCount(usize),
    /// An explicit flow row was rejected.
    Flow { index: usize, error: FlowError },
    /// The explicit flows do not cover channels `0..channels` exactly once
    /// in order.
    FlowCoverage { expected: usize, actual: usize },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channels(channels) => {
                write!(f, "channels {channels} is outside 1..={MAX_CHANNELS}")
            }
            Self::InputChannels(inputs) => {
                write!(f, "input channels {inputs} is outside 1..={MAX_CHANNELS}")
            }
            Self::TooManyChannels {
                channels,
                per_flow_capacity,
                max_flows,
            } => write!(
                f,
                "{channels} channels need more than {max_flows} flows at {per_flow_capacity} channels per flow"
            ),
            Self::UnsupportedSampleRate(rate) => {
                write!(f, "sample rate {rate} is not supported (48 kHz only)")
            }
            Self::UnsupportedPacketTime(us) => {
                write!(f, "packet time {us} us is not supported (1000 or 4000)")
            }
            Self::UnsupportedTiming {
                sample_rate,
                packet_time_us,
            } => write!(
                f,
                "no AES67 packet timing for {sample_rate} Hz / {packet_time_us} us"
            ),
            Self::ChannelMapLength { expected, actual } => {
                write!(f, "channel map has {actual} entries, expected {expected}")
            }
            Self::ChannelMapIndex {
                channel,
                value,
                inputs,
            } => write!(
                f,
                "channel map output {channel} selects input {value}, but only {inputs} inputs exist"
            ),
            Self::LabelsLength { expected, actual } => {
                write!(f, "label list has {actual} entries, expected {expected}")
            }
            Self::InvalidLabel(index) => write!(
                f,
                "label {index} is empty, over 48 bytes, or contains a control character or comma"
            ),
            Self::InvalidName => write!(
                f,
                "session name must be 1..=128 bytes and free of control characters"
            ),
            Self::BufferSize(ms) => write!(f, "ring buffer {ms} ms is outside 8..=1024 ms"),
            Self::PrebufferSize(ms) => {
                write!(f, "prebuffer {ms} ms is zero or longer than the ring")
            }
            Self::Cushion {
                ms,
                slot_us,
                capacity_frames,
            } => write!(
                f,
                "cushion {ms} ms ({slot_us} us slots) does not fit the {capacity_frames}-frame ring with one packet free"
            ),
            Self::CatchUp { ms, max_ms } => {
                write!(f, "catch-up {ms} ms exceeds the {max_ms} ms cushion")
            }
            Self::SendLead { us, max_us } => {
                write!(f, "send lead {us} us exceeds the {max_us} us packet slot")
            }
            Self::LockTimeout(ms) => write!(f, "lock timeout {ms} ms is outside 100..=120000 ms"),
            Self::Holdover(ms) => write!(f, "holdover {ms} ms must be 0 or 1000..=3000 ms"),
            Self::SapInterval(ms) => write!(f, "SAP interval {ms} ms is outside 1000..=300000 ms"),
            Self::SapAddress(ip) => write!(f, "SAP address {ip} is not multicast"),
            Self::SourceInterface(ip) => {
                write!(f, "source interface {ip} cannot be multicast or broadcast")
            }
            Self::Destination(ip) => write!(f, "RTP destination {ip} must be unicast or multicast"),
            Self::Port(port) => write!(f, "RTP port {port} must be even and at least 1024"),
            Self::Ttl => write!(f, "TTL must be non-zero"),
            Self::PayloadType(pt) => write!(f, "payload type {pt} is outside 96..=127"),
            Self::PtpDomain(domain) => write!(f, "PTP domain {domain} is outside 0..=127"),
            Self::PtpMulticast(ip) => write!(f, "PTP multicast address {ip} is not multicast"),
            Self::PtpInterface(ip) => {
                write!(f, "PTP interface {ip} cannot be multicast or broadcast")
            }
            Self::PtpMaster(ip) => write!(f, "PTP unicast master {ip} must be a unicast endpoint"),
            Self::PtpPorts { event, general } => {
                write!(
                    f,
                    "PTP event port {event} and general port {general} must be non-zero and different"
                )
            }
            Self::FlowCount(count) => {
                write!(f, "{count} explicit flows, at most {MAX_FLOWS} allowed")
            }
            Self::Flow { index, error } => write!(f, "flow {index}: {error}"),
            Self::FlowCoverage { expected, actual } => {
                write!(f, "flows cover {actual} channels, expected {expected}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// Complete description of one AES67 transmit session.
///
/// Construct with [`Config::new`] and override fields, or use
/// [`Config::default`]. Call [`Config::validate`] to check a configuration
/// without opening sockets, or pass it to [`crate::Sender::new`].
///
/// The defaults describe a single 48 kHz / 24-bit / 1 ms mono flow to
/// `239.69.0.1:5004` from an OS-chosen interface. Set [`Config::interface`]
/// (and [`Config::ptp`]) to the NIC address in real deployments.
#[derive(Clone, Debug)]
pub struct Config {
    /// Device/session name used in SDP `o=`, `s=`, `i=` lines. 1..=128
    /// bytes, no control characters. Default `"aes67-tx"`.
    pub name: String,
    /// Output channels across all flows, 1..=256 before flow planning.
    /// The layout itself must fit at most eight flows of at most eight
    /// channels each (64 channels at the 1 ms profile; fewer at 4 ms L24).
    /// Default 1.
    pub channels: usize,
    /// Channel count of the interleaved PCM passed to
    /// [`crate::Sender::submit`]. `None` means equal to `channels`.
    pub inputs: Option<usize>,
    /// Maps each output channel to an input channel index. `None` is the
    /// identity mapping. May repeat and reorder sources.
    pub channel_map: Option<Vec<usize>>,
    /// Per-output-channel labels for the SDP channel-order and comment
    /// lines. `None` selects `CH1`..`CHn`.
    pub labels: Option<Vec<String>>,
    /// Sampling rate; only 48_000 is supported. Default 48_000.
    pub sample_rate: u32,
    /// Packet time in microseconds: 1_000 (1 ms) or 4_000 (4 ms). Default
    /// 1_000.
    pub packet_time_us: u32,
    /// PCM encoding in RTP: L24 (default) or L16, both big-endian.
    pub encoding: Encoding,
    /// Source interface address for RTP sockets and multicast egress.
    /// `0.0.0.0` lets the OS choose; unicast deployments still usually need
    /// a real address for PTP.
    pub interface: Ipv4Addr,
    /// Base RTP destination. A multicast address yields one group per flow
    /// (`destination + k`) sharing `port`; a unicast address yields one
    /// port per flow (`port + 2k`). Default `239.69.0.1`.
    pub destination: Ipv4Addr,
    /// Base RTP port, default 5004. Must be even.
    pub port: u16,
    /// Default multicast TTL, default 32. Zero is invalid.
    pub ttl: u8,
    /// Default RTP payload type (dynamic range 96..=127), default 96.
    pub payload_type: u8,
    /// Emit `a=source-filter` in SDP for generated multicast flows.
    pub source_filter: bool,
    /// Base SSRC. Zero selects a random per-session base (RFC 3550); flow k
    /// uses `base + k` unless an explicit row names its own SSRC.
    pub ssrc_base: u32,
    /// Explicit flow rows. Empty selects the automatic balanced plan: as few
    /// flows as fit the 8-channel media profile and the 1440-byte RTP payload
    /// budget, with the channels split evenly across them.
    pub flows: Vec<FlowConfig>,
    /// Announce the SDP with RFC 2974 SAP. Default off.
    pub sap: bool,
    /// SAP announcement interval in milliseconds, 1000..=300000; default
    /// 30000. Each repeat adds the RFC 2974 random offset.
    pub sap_interval_ms: u32,
    /// SAP destination group, default `224.2.127.254` (port is always 9875).
    pub sap_address: Ipv4Addr,
    /// Wait strategy for the send grid. Default `LowLatency`: spin through
    /// the packet interval for the lowest wake jitter at the cost of one core
    /// per session. `Standard` waits on a high-resolution timer only.
    pub pacing: Pacing,
    /// Socket timestamp backend. Default `Auto`; this sender only implements
    /// software timestamps, so `Hardware` fails at start with
    /// [`crate::Error::TimestampingUnavailable`].
    pub timestamp_mode: TimestampMode,
    /// PCM ring capacity in milliseconds, 8..=1024; default 100.
    pub buffer_ms: u32,
    /// PCM prebuffer in milliseconds. `None` selects `min(10, buffer_ms)`.
    pub prebuffer_ms: Option<u32>,
    /// Ring cushion after the prebuffer gate opens, in milliseconds.
    ///
    /// The gate holds consumption for this long (rounded up to whole packet
    /// slots, never below one slot) before draining the first packet. It is
    /// the sender's late-wake tolerance and adds to latency 1:1. `None` keeps
    /// the legacy four-slot cushion: 4 ms at 1 ms ptime, 16 ms at 4 ms ptime.
    /// `Some(ms)` must be non-zero and leave room for one packet in `buffer_ms`.
    pub cushion_ms: Option<u32>,
    /// Maximum catch-up budget for one late wake, in milliseconds.
    ///
    /// `None` uses `cushion_ms`, or 4 ms when the cushion is `None`. The budget
    /// is floored to whole slots and never exceeds the resolved cushion in
    /// slots. `Some(0)` disables extra catch-up: only the current due slot is
    /// sent and older ones are dropped. Otherwise it must not exceed the
    /// cushion's actual duration (after slot rounding).
    pub catch_up_ms: Option<u32>,
    /// Send lead ahead of each packet's grid instant, in microseconds.
    ///
    /// `None` keeps the legacy policy `min(slot, 2 ms)` (1 ms at 1 ms ptime,
    /// 2 ms at 4 ms ptime). `Some(us)` must not exceed one packet slot; zero
    /// sends on the grid instant. A lead moves arrival earlier, not the RTP
    /// timestamp, and is the sender's headroom for a late wake-up.
    pub send_lead_us: Option<u32>,
    /// Maximum time to wait for PTP lock at start, 100..=120000 ms; default
    /// 8000.
    pub lock_timeout_ms: u32,
    /// PTP follower (slave-only) settings. The default follows domain 0 on
    /// all interfaces; set `ptp.interface` to the NIC address in production.
    /// Use `ptp.unicast_master` (with local ports) for a unicast master such
    /// as the loopback test fixture.
    pub ptp: ptp::Config,
    /// Keep RTP running on the last accepted PTP fit for this many ms after
    /// the reference is lost. 0 (default) stops RTP and withdraws SAP at
    /// once; otherwise 1000..=3000. During holdover SAP is not refreshed.
    pub holdover_ms: u32,
    /// Emit the opt-in pacing/PTP diagnostics lines to stderr (once a second
    /// and on transitions). Default false; PCM accounting is skipped while
    /// off.
    pub diagnostics: bool,
    /// Let the sample-clock servo resample the ring to keep the configured
    /// cushion level (default true). `false` keeps measuring it but drains at the
    /// nominal packet rate; this is a diagnostic mode.
    pub clock_servo: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: DEFAULT_SESSION_NAME.to_owned(),
            channels: 1,
            inputs: None,
            channel_map: None,
            labels: None,
            sample_rate: 48_000,
            packet_time_us: 1_000,
            encoding: Encoding::L24,
            interface: Ipv4Addr::UNSPECIFIED,
            destination: DEFAULT_DESTINATION,
            port: DEFAULT_PORT,
            ttl: DEFAULT_TTL,
            payload_type: DEFAULT_PAYLOAD_TYPE,
            source_filter: false,
            ssrc_base: 0,
            flows: Vec::new(),
            sap: false,
            sap_interval_ms: DEFAULT_SAP_INTERVAL_MS,
            sap_address: DEFAULT_SAP_ADDRESS,
            pacing: Pacing::LowLatency,
            timestamp_mode: TimestampMode::Auto,
            buffer_ms: DEFAULT_BUFFER_MS,
            prebuffer_ms: None,
            cushion_ms: None,
            catch_up_ms: None,
            send_lead_us: None,
            lock_timeout_ms: DEFAULT_LOCK_TIMEOUT_MS,
            ptp: ptp::Config::default(),
            holdover_ms: 0,
            diagnostics: false,
            clock_servo: true,
        }
    }
}

impl Config {
    /// A configuration with the given output channel count and all other
    /// fields at their defaults.
    pub fn new(channels: usize) -> Self {
        Self {
            channels,
            ..Self::default()
        }
    }

    /// Sets the device/session name.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Validates the configuration without starting a session.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.clone().resolve().map(|_| ())
    }

    /// Validates the configuration and resolves it into the runtime form.
    pub(crate) fn resolve(mut self) -> Result<SessionConfig, ConfigError> {
        let channels = self.channels;
        if !(1..=MAX_CHANNELS).contains(&channels) {
            return Err(ConfigError::Channels(channels));
        }
        let inputs = self.inputs.unwrap_or(channels);
        if !(1..=MAX_CHANNELS).contains(&inputs) {
            return Err(ConfigError::InputChannels(inputs));
        }
        if !SUPPORTED_SAMPLE_RATES.contains(&self.sample_rate) {
            return Err(ConfigError::UnsupportedSampleRate(self.sample_rate));
        }
        if !SUPPORTED_PACKET_TIMES_US.contains(&self.packet_time_us) {
            return Err(ConfigError::UnsupportedPacketTime(self.packet_time_us));
        }
        let timing = PacketTiming::new(self.sample_rate, self.packet_time_us).ok_or(
            ConfigError::UnsupportedTiming {
                sample_rate: self.sample_rate,
                packet_time_us: self.packet_time_us,
            },
        )?;

        if self.name.is_empty() || self.name.len() > 128 || self.name.chars().any(char::is_control)
        {
            return Err(ConfigError::InvalidName);
        }
        let labels = match self.labels.take() {
            None => (1..=channels).map(|index| format!("CH{index}")).collect(),
            Some(labels) => {
                if labels.len() != channels {
                    return Err(ConfigError::LabelsLength {
                        expected: channels,
                        actual: labels.len(),
                    });
                }
                for (index, label) in labels.iter().enumerate() {
                    if label.is_empty()
                        || label.len() > 48
                        || label.chars().any(|c| c.is_control() || c == ',')
                    {
                        return Err(ConfigError::InvalidLabel(index));
                    }
                }
                labels
            }
        };
        let map: Vec<usize> = match self.channel_map.take() {
            Some(map) => {
                if map.len() != channels {
                    return Err(ConfigError::ChannelMapLength {
                        expected: channels,
                        actual: map.len(),
                    });
                }
                if let Some((channel, &value)) =
                    map.iter().enumerate().find(|&(_, &value)| value >= inputs)
                {
                    return Err(ConfigError::ChannelMapIndex {
                        channel,
                        value,
                        inputs,
                    });
                }
                map
            }
            None => {
                if channels > inputs {
                    return Err(ConfigError::ChannelMapIndex {
                        channel: inputs,
                        value: inputs,
                        inputs,
                    });
                }
                (0..channels).collect()
            }
        };

        // Environment overrides are kept for measurement runs and for NSP
        // compatibility; explicit Config values are the baseline.
        let buffer_ms =
            env_u32("AES67_TX_BUFFER_MS", "NSP_AES67_BUFFER_MS").unwrap_or(self.buffer_ms);
        if !(8..=1024).contains(&buffer_ms) {
            return Err(ConfigError::BufferSize(buffer_ms));
        }
        let prebuffer_ms = self
            .prebuffer_ms
            .unwrap_or(DEFAULT_PREBUFFER_MS.min(buffer_ms));
        if prebuffer_ms == 0 || prebuffer_ms > buffer_ms.min(1000) {
            return Err(ConfigError::PrebufferSize(prebuffer_ms));
        }
        let slot_us = timing.packet_time_us();
        let slot_ms = slot_us / 1_000;
        let slot_period_ns = timing.slot_period_ns();
        let capacity_frames = buffer_ms as usize * self.sample_rate as usize / 1000;
        if self.cushion_ms == Some(0) {
            return Err(ConfigError::Cushion {
                ms: 0,
                slot_us,
                capacity_frames,
            });
        }
        let cushion_slots = cushion_slots(slot_period_ns, self.cushion_ms);
        let cushion_ms = cushion_slots * slot_ms;
        let cushion_frames = cushion_slots as usize * timing.samples_per_packet() as usize;
        if cushion_frames.saturating_add(timing.samples_per_packet() as usize) > capacity_frames {
            return Err(ConfigError::Cushion {
                ms: cushion_ms,
                slot_us,
                capacity_frames,
            });
        }
        let catch_up_ms = self
            .catch_up_ms
            .unwrap_or(self.cushion_ms.unwrap_or(DEFAULT_CUSHION_MS));
        if catch_up_ms > cushion_ms {
            return Err(ConfigError::CatchUp {
                ms: catch_up_ms,
                max_ms: cushion_ms,
            });
        }
        let catch_up_slots = catch_up_slots(
            slot_period_ns,
            i128::from(catch_up_ms) * NS_PER_MS,
            cushion_slots,
        );
        if let Some(us) = self.send_lead_us
            && us > slot_us
        {
            return Err(ConfigError::SendLead {
                us,
                max_us: slot_us,
            });
        }
        let lead_ns = resolve_send_lead_ns(slot_period_ns, self.send_lead_us);
        if !(100..=120_000).contains(&self.lock_timeout_ms) {
            return Err(ConfigError::LockTimeout(self.lock_timeout_ms));
        }
        let mut holdover_ms = self.holdover_ms;
        if let Some(value) = env_u32("AES67_TX_HOLDOVER_MS", "NSP_AES67_HOLDOVER_MS")
            && (value == 0 || (1000..=3000).contains(&value))
        {
            holdover_ms = value;
        }
        if holdover_ms != 0 && !(1000..=3000).contains(&holdover_ms) {
            return Err(ConfigError::Holdover(holdover_ms));
        }
        if !(1_000..=300_000).contains(&self.sap_interval_ms) {
            return Err(ConfigError::SapInterval(self.sap_interval_ms));
        }
        if !self.sap_address.is_multicast() {
            return Err(ConfigError::SapAddress(self.sap_address));
        }
        if !interface(self.interface) {
            return Err(ConfigError::SourceInterface(self.interface));
        }
        if !endpoint(self.destination) {
            return Err(ConfigError::Destination(self.destination));
        }
        if !even_port(self.port) {
            return Err(ConfigError::Port(self.port));
        }
        if self.ttl == 0 {
            return Err(ConfigError::Ttl);
        }
        if !(96..=127).contains(&self.payload_type) {
            return Err(ConfigError::PayloadType(self.payload_type));
        }

        let ptp = self.ptp.clone();
        if ptp.domain > 127 {
            return Err(ConfigError::PtpDomain(ptp.domain));
        }
        if !ptp.multicast.is_multicast() {
            return Err(ConfigError::PtpMulticast(ptp.multicast));
        }
        if !interface(ptp.interface) {
            return Err(ConfigError::PtpInterface(ptp.interface));
        }
        if let Some(master) = ptp.unicast_master
            && (!endpoint(master) || master.is_multicast())
        {
            return Err(ConfigError::PtpMaster(master));
        }
        let event_port = if ptp.event_port == 0 {
            319
        } else {
            ptp.event_port
        };
        let general_port = if ptp.general_port == 0 {
            320
        } else {
            ptp.general_port
        };
        if event_port == general_port {
            return Err(ConfigError::PtpPorts {
                event: event_port,
                general: general_port,
            });
        }
        let mut ptp = ptp;
        ptp.event_port = event_port;
        ptp.general_port = general_port;

        let bytes_per_sample = self.encoding.bytes();
        let fit = timing.max_channels_per_flow(bytes_per_sample);
        if fit == 0 {
            return Err(ConfigError::TooManyChannels {
                channels,
                per_flow_capacity: 0,
                max_flows: MAX_FLOWS,
            });
        }
        // AES67 media profile: 1-8 channels per flow, lowered by the 1440-byte
        // payload budget when a wider channel count would not fit.
        let flow_cap = STANDARD_FLOW_CHANNELS.min(fit);
        let base_ssrc = if self.ssrc_base == 0 {
            random_ssrc_base()
        } else {
            self.ssrc_base
        };

        let rows = std::mem::take(&mut self.flows);
        let mut flows: Vec<Flow> = Vec::with_capacity(MAX_FLOWS);
        if rows.is_empty() {
            let Some(plan) = plan_flows(channels, flow_cap) else {
                return Err(ConfigError::TooManyChannels {
                    channels,
                    per_flow_capacity: flow_cap,
                    max_flows: MAX_FLOWS,
                });
            };
            let mut offset = 0;
            for (index, count) in plan.iter().copied().enumerate() {
                let (destination, port) = if self.destination.is_multicast() {
                    let Some(group) = add_group(self.destination, index) else {
                        return Err(ConfigError::Destination(self.destination));
                    };
                    (group, self.port)
                } else {
                    let Some(port) = u16::try_from(usize::from(self.port) + 2 * index)
                        .ok()
                        .filter(|&port| even_port(port))
                    else {
                        return Err(ConfigError::Port(self.port));
                    };
                    (self.destination, port)
                };
                flows.push(Flow {
                    destination: SocketAddrV4::new(destination, port),
                    interface: self.interface,
                    ttl: self.ttl,
                    ssrc: base_ssrc.wrapping_add(index as u32),
                    offset,
                    channels: count,
                    payload_type: self.payload_type,
                    source_filter: self.source_filter,
                });
                offset += count;
            }
            if offset != channels {
                return Err(ConfigError::FlowCoverage {
                    expected: channels,
                    actual: offset,
                });
            }
        } else {
            if rows.len() > MAX_FLOWS {
                return Err(ConfigError::FlowCount(rows.len()));
            }
            let mut covered = vec![false; channels];
            let mut offset = 0usize;
            for (index, row) in rows.into_iter().enumerate() {
                let count = row.channels;
                if count == 0 || count > flow_cap {
                    return Err(ConfigError::Flow {
                        index,
                        error: FlowError::Channels {
                            channels: count,
                            max: flow_cap,
                        },
                    });
                }
                if row.offset != offset {
                    return Err(ConfigError::Flow {
                        index,
                        error: FlowError::Offset {
                            expected: offset,
                            actual: row.offset,
                        },
                    });
                }
                if offset.checked_add(count).is_none_or(|end| end > channels) {
                    return Err(ConfigError::FlowCoverage {
                        expected: channels,
                        actual: offset + count,
                    });
                }
                let flow = row
                    .resolve(index, base_ssrc, flow_cap)
                    .map_err(|error| ConfigError::Flow { index, error })?;
                if flows.iter().any(|existing| existing.ssrc == flow.ssrc) {
                    return Err(ConfigError::Flow {
                        index,
                        error: FlowError::DuplicateSsrc(flow.ssrc),
                    });
                }
                if flows
                    .iter()
                    .any(|existing| existing.destination == flow.destination)
                {
                    return Err(ConfigError::Flow {
                        index,
                        error: FlowError::DuplicateDestination(flow.destination),
                    });
                }
                if flow.destination.ip().is_multicast()
                    && flows
                        .iter()
                        .any(|existing| existing.destination.ip() == flow.destination.ip())
                {
                    return Err(ConfigError::Flow {
                        index,
                        error: FlowError::DuplicateMulticastGroup(*flow.destination.ip()),
                    });
                }
                if covered[offset..offset + count]
                    .iter()
                    .any(|&claimed| claimed)
                {
                    return Err(ConfigError::FlowCoverage {
                        expected: channels,
                        actual: offset,
                    });
                }
                covered[offset..offset + count].fill(true);
                flows.push(flow);
                offset += count;
            }
            if offset != channels || !covered.into_iter().all(|claimed| claimed) {
                return Err(ConfigError::FlowCoverage {
                    expected: channels,
                    actual: offset,
                });
            }
        }

        let diagnostics = self.diagnostics
            || matches!(
                env_string("AES67_TX_PTP_DIAGNOSTICS", "NSP_AES67_PTP_DIAGNOSTICS").as_deref(),
                Some("1")
            );
        let clock_servo = self.clock_servo
            && !matches!(
                env_string("AES67_TX_CLOCK_SERVO", "NSP_AES67_CLOCK_SERVO").as_deref(),
                Some("off") | Some("0")
            );

        Ok(SessionConfig {
            channels,
            inputs,
            map,
            labels,
            name: self.name,
            capacity: buffer_ms as usize * self.sample_rate as usize / 1000,
            prebuffer: prebuffer_ms as usize * self.sample_rate as usize / 1000,
            cushion_slots,
            catch_up_slots,
            lead_ns,
            ptp,
            mode: self.timestamp_mode,
            lock_timeout: Duration::from_millis(u64::from(self.lock_timeout_ms)),
            flows,
            sap: self.sap,
            sap_interval: Duration::from_millis(u64::from(self.sap_interval_ms)),
            sap_destination: self.sap_address,
            timing,
            encoding: self.encoding,
            pacing: self.pacing,
            holdover_ms,
            diagnostics,
            clock_servo,
        })
    }
}

fn endpoint(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified() && !ip.is_broadcast()
}

fn interface(ip: Ipv4Addr) -> bool {
    !ip.is_multicast() && !ip.is_broadcast()
}

fn even_port(port: u16) -> bool {
    port >= 1024 && port != u16::MAX && port.is_multiple_of(2)
}

fn add_group(base: Ipv4Addr, index: usize) -> Option<Ipv4Addr> {
    let next = u32::from(base).checked_add(index as u32)?;
    let address = Ipv4Addr::from(next);
    address.is_multicast().then_some(address)
}

/// Balanced flow plan: as few flows as the per-flow cap allows, with the
/// channel count distributed evenly (earlier flows carry the extra channel).
fn plan_flows(channels: usize, cap: usize) -> Option<Vec<usize>> {
    if channels == 0 || cap == 0 {
        return None;
    }
    if channels <= cap {
        return Some(vec![channels]);
    }
    let flow_count = channels.div_ceil(cap);
    if flow_count > MAX_FLOWS {
        return None;
    }
    let quotient = channels / flow_count;
    let remainder = channels % flow_count;
    Some(
        (0..flow_count)
            .map(|index| quotient + usize::from(index < remainder))
            .collect(),
    )
}

/// RFC 3550 clause 5.1: the SSRC SHOULD be random. Derive a per-session base
/// from the clock and process id; flow k uses base + k (unique for <= 8 flows).
fn random_ssrc_base() -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let pid = u64::from(std::process::id());
    let mixed = (nanos ^ (pid << 32) ^ 0x9E37_79B9_7F4A_7C15) as u32;
    if mixed == 0 { 1 } else { mixed }
}

fn env_string(primary: &str, legacy: &str) -> Option<String> {
    std::env::var(primary)
        .ok()
        .or_else(|| std::env::var(legacy).ok())
}

fn env_u32(primary: &str, legacy: &str) -> Option<u32> {
    env_string(primary, legacy)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Config as SessionConfig;

    fn resolve_config(config: Config) -> SessionConfig {
        config.resolve().expect("configuration should resolve")
    }

    fn group(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(239, 69, 0, last)
    }

    fn flow(destination: Ipv4Addr, port: u16, offset: usize, channels: usize) -> FlowConfig {
        FlowConfig {
            destination: SocketAddrV4::new(destination, port),
            interface: Ipv4Addr::LOCALHOST,
            ttl: 32,
            ssrc: 0,
            offset,
            channels,
            payload_type: 96,
            source_filter: false,
        }
    }

    #[test]
    fn defaults_resolve_to_a_valid_single_flow_session() {
        let config = resolve_config(Config::new(2));
        assert_eq!(config.channels, 2);
        assert_eq!(config.inputs, 2);
        assert_eq!(config.map, [0, 1]);
        assert_eq!(config.labels, ["CH1", "CH2"]);
        assert_eq!(config.name, DEFAULT_SESSION_NAME);
        assert_eq!(config.capacity, 4_800);
        assert_eq!(config.prebuffer, 480);
        assert_eq!(config.timing.sample_rate(), 48_000);
        assert_eq!(config.timing.packet_time_us(), 1_000);
        assert_eq!(config.timing.samples_per_packet(), 48);
        assert_eq!(config.encoding, Encoding::L24);
        assert_eq!(config.mode, TimestampMode::Auto);
        assert_eq!(config.pacing, Pacing::LowLatency);
        assert_eq!(config.flows.len(), 1);
        let only = &config.flows[0];
        assert_eq!(
            only.destination,
            SocketAddrV4::new(DEFAULT_DESTINATION, 5004)
        );
        assert_eq!(only.channels, 2);
        assert_eq!(only.offset, 0);
        assert_ne!(
            only.ssrc, 0,
            "zero ssrc_base selects a random non-zero base"
        );
        assert!(!config.sap);
        assert_eq!(config.holdover_ms, 0);
        assert!(config.clock_servo && !config.diagnostics);
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn balanced_flow_plan_matches_aes67_profile_and_payload_budget() {
        // 10 channels, 1 ms L24: the media profile caps a flow at 8, so the
        // plan is two balanced 5-channel flows on consecutive multicast groups.
        let mut config = Config::new(10);
        config.ssrc_base = u32::MAX;
        let resolved = resolve_config(config);
        assert_eq!(resolved.flows.len(), 2);
        assert_eq!(
            (
                resolved.flows[0].offset,
                resolved.flows[0].channels,
                resolved.flows[0].ssrc
            ),
            (0, 5, u32::MAX)
        );
        assert_eq!(
            (
                resolved.flows[1].offset,
                resolved.flows[1].channels,
                resolved.flows[1].ssrc
            ),
            (5, 5, 0)
        );
        assert_eq!(
            resolved.flows[0].destination,
            SocketAddrV4::new(group(1), 5004)
        );
        assert_eq!(
            resolved.flows[1].destination,
            SocketAddrV4::new(group(2), 5004)
        );

        // 16 channels, 1 ms L24 -> 2 x 8ch, 1152-byte payload each.
        let resolved = resolve_config(Config::new(16));
        assert_eq!(
            resolved
                .flows
                .iter()
                .map(|f| f.channels)
                .collect::<Vec<_>>(),
            [8, 8]
        );
        assert!(resolved.flows.iter().all(|f| f.destination.port() == 5004));
        assert_eq!(
            resolved
                .flows
                .iter()
                .map(|f| *f.destination.ip())
                .collect::<Vec<_>>(),
            [group(1), group(2)]
        );
        let payload = |config: &SessionConfig| -> Vec<usize> {
            let samples = config.timing.samples_per_packet() as usize;
            let bytes = config.encoding.bytes();
            config
                .flows
                .iter()
                .map(|f| samples * f.channels * bytes)
                .collect()
        };
        assert_eq!(payload(&resolved), [1152, 1152]);

        // 16ch L16 1 ms -> 2 x 8ch, 768-byte payload each.
        let mut l16 = Config::new(16);
        l16.encoding = Encoding::L16;
        let resolved = resolve_config(l16);
        assert_eq!(
            resolved
                .flows
                .iter()
                .map(|f| f.channels)
                .collect::<Vec<_>>(),
            [8, 8]
        );
        assert_eq!(payload(&resolved), [768, 768]);

        // 4 ms L24 fits only 2 channels per flow: 16ch -> 8 x 2ch at 1152 B.
        let mut slow = Config::new(16);
        slow.packet_time_us = 4_000;
        let resolved = resolve_config(slow);
        assert_eq!(
            resolved
                .flows
                .iter()
                .map(|f| f.channels)
                .collect::<Vec<_>>(),
            [2; 8]
        );
        assert_eq!(payload(&resolved), [1152; 8]);
        assert_eq!(
            resolved
                .flows
                .iter()
                .map(|f| *f.destination.ip())
                .collect::<Vec<_>>(),
            (1..=8).map(group).collect::<Vec<_>>()
        );

        // 64ch 1 ms L24 -> 8 x 8ch.
        let resolved = resolve_config(Config::new(64));
        assert_eq!(
            resolved
                .flows
                .iter()
                .map(|f| f.channels)
                .collect::<Vec<_>>(),
            [8; 8]
        );
        assert_eq!(payload(&resolved), [1152; 8]);

        // 64ch at 4 ms L24 would need 32 flows, and 17ch would need 9: both
        // exceed the eight-flow ceiling and are rejected before any socket opens.
        let mut too_wide = Config::new(64);
        too_wide.packet_time_us = 4_000;
        assert_eq!(
            too_wide.validate(),
            Err(ConfigError::TooManyChannels {
                channels: 64,
                per_flow_capacity: 2,
                max_flows: MAX_FLOWS,
            })
        );
        let mut seventeen = Config::new(17);
        seventeen.packet_time_us = 4_000;
        assert!(matches!(
            seventeen.validate(),
            Err(ConfigError::TooManyChannels { .. })
        ));
        // The eight-flow ceiling limits the practical layout to 64 channels at
        // eight channels per flow; the config reports it as a flow-plan error.
        assert!(matches!(
            Config::new(256).validate(),
            Err(ConfigError::TooManyChannels { .. })
        ));
        assert_eq!(Config::new(0).validate(), Err(ConfigError::Channels(0)));
        assert_eq!(Config::new(257).validate(), Err(ConfigError::Channels(257)));
    }

    #[test]
    fn unicast_flows_walk_their_ports_by_two_and_reject_overflow() {
        let mut config = Config::new(10);
        config.destination = Ipv4Addr::LOCALHOST;
        let resolved = resolve_config(config);
        assert_eq!(resolved.flows.len(), 2);
        assert_eq!(
            resolved.flows[0].destination,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5004)
        );
        assert_eq!(
            resolved.flows[1].destination,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5006)
        );

        // A second flow would need port 65536: rejected, never truncated.
        let mut overflow = Config::new(10);
        overflow.destination = Ipv4Addr::LOCALHOST;
        overflow.port = 65_534;
        assert_eq!(overflow.validate(), Err(ConfigError::Port(65_534)));
        // One flow on the highest legal even port is fine.
        let mut edge = Config::new(2);
        edge.destination = Ipv4Addr::LOCALHOST;
        edge.port = 65_534;
        assert_eq!(edge.validate(), Ok(()));
    }

    #[test]
    fn sample_rate_packet_time_and_encoding_whitelists_are_enforced() {
        for ptime in [1_000_u32, 4_000] {
            let mut config = Config::new(2);
            config.packet_time_us = ptime;
            assert_eq!(resolve_config(config).timing.packet_time_us(), ptime);
        }
        for rate in [32_000, 44_100, 96_000, 192_000, 352_800, 384_000] {
            let mut config = Config::new(2);
            config.sample_rate = rate;
            assert_eq!(
                config.validate(),
                Err(ConfigError::UnsupportedSampleRate(rate)),
                "rate {rate}"
            );
        }
        for ptime in [125, 250, 333, 500, 2_000, 300] {
            let mut config = Config::new(2);
            config.packet_time_us = ptime;
            assert_eq!(
                config.validate(),
                Err(ConfigError::UnsupportedPacketTime(ptime)),
                "ptime {ptime}"
            );
        }
        let mut slow = Config::new(2);
        slow.packet_time_us = 4_000;
        assert_eq!(resolve_config(slow).timing.samples_per_packet(), 192);

        let mut l16 = Config::new(2);
        l16.encoding = Encoding::L16;
        l16.pacing = Pacing::Standard;
        let resolved = resolve_config(l16);
        assert_eq!(resolved.encoding, Encoding::L16);
        assert_eq!(resolved.pacing, Pacing::Standard);
    }

    #[test]
    fn channel_map_labels_and_name_are_validated() {
        assert_eq!(resolve_config(Config::new(2)).map, [0, 1]);

        let mut mapped = Config::new(2);
        mapped.inputs = Some(4);
        mapped.channel_map = Some(vec![3, 1]);
        let resolved = resolve_config(mapped);
        assert_eq!(resolved.inputs, 4);
        assert_eq!(resolved.map, [3, 1]);

        let mut short_map = Config::new(2);
        short_map.channel_map = Some(vec![0]);
        assert_eq!(
            short_map.validate(),
            Err(ConfigError::ChannelMapLength {
                expected: 2,
                actual: 1
            })
        );

        let mut bad_index = Config::new(2);
        bad_index.inputs = Some(2);
        bad_index.channel_map = Some(vec![0, 2]);
        assert_eq!(
            bad_index.validate(),
            Err(ConfigError::ChannelMapIndex {
                channel: 1,
                value: 2,
                inputs: 2
            })
        );

        // Identity mapping is impossible when the input is narrower than the output.
        let mut narrow = Config::new(2);
        narrow.inputs = Some(1);
        assert!(matches!(
            narrow.validate(),
            Err(ConfigError::ChannelMapIndex { .. })
        ));
        assert_eq!(Config::new(2).inputs, None);
        let mut zero_inputs = Config::new(2);
        zero_inputs.inputs = Some(0);
        assert_eq!(zero_inputs.validate(), Err(ConfigError::InputChannels(0)));

        let mut labels = Config::new(2);
        labels.labels = Some(vec!["L".into(), "R".into()]);
        assert_eq!(resolve_config(labels).labels, ["L", "R"]);
        let mut short_labels = Config::new(2);
        short_labels.labels = Some(vec!["L".into()]);
        assert_eq!(
            short_labels.validate(),
            Err(ConfigError::LabelsLength {
                expected: 2,
                actual: 1
            })
        );
        for bad in ["", "a,b", "line\nbreak", "control\u{0000}", &"x".repeat(49)] {
            let mut config = Config::new(1);
            config.labels = Some(vec![bad.to_owned()]);
            assert_eq!(
                config.validate(),
                Err(ConfigError::InvalidLabel(0)),
                "label {bad:?}"
            );
        }

        for bad in ["", "tab\there", "line\r\nbreak", &"x".repeat(129)] {
            let mut config = Config::new(1);
            config.name = bad.to_owned();
            assert_eq!(
                config.validate(),
                Err(ConfigError::InvalidName),
                "name {bad:?}"
            );
        }
    }

    #[test]
    fn buffer_prebuffer_timeout_and_holdover_ranges_are_enforced() {
        for ms in [7_u32, 1025] {
            let mut config = Config::new(2);
            config.buffer_ms = ms;
            assert_eq!(config.validate(), Err(ConfigError::BufferSize(ms)));
        }
        // No explicit prebuffer -> min(10 ms, ring): an 8 ms ring still resolves.
        let mut small = Config::new(2);
        small.buffer_ms = 8;
        assert_eq!(resolve_config(small).prebuffer, 8 * 48);
        let mut prebuffer = Config::new(2);
        prebuffer.prebuffer_ms = Some(0);
        assert_eq!(prebuffer.validate(), Err(ConfigError::PrebufferSize(0)));
        let mut too_long = Config::new(2);
        too_long.buffer_ms = 20;
        too_long.prebuffer_ms = Some(21);
        assert_eq!(too_long.validate(), Err(ConfigError::PrebufferSize(21)));
        let mut over_cap = Config::new(2);
        over_cap.buffer_ms = 1024;
        over_cap.prebuffer_ms = Some(1001);
        assert_eq!(over_cap.validate(), Err(ConfigError::PrebufferSize(1001)));
        let mut prebuffer = Config::new(2);
        prebuffer.prebuffer_ms = Some(25);
        assert_eq!(resolve_config(prebuffer).prebuffer, 25 * 48);

        for ms in [99_u32, 120_001] {
            let mut config = Config::new(2);
            config.lock_timeout_ms = ms;
            assert_eq!(config.validate(), Err(ConfigError::LockTimeout(ms)));
        }
        for ms in [1_u32, 999, 3001] {
            let mut config = Config::new(2);
            config.holdover_ms = ms;
            assert_eq!(config.validate(), Err(ConfigError::Holdover(ms)));
        }
        for ms in [0_u32, 1000, 3000] {
            let mut config = Config::new(2);
            config.holdover_ms = ms;
            assert_eq!(resolve_config(config).holdover_ms, ms);
        }
    }

    #[test]
    fn sap_network_and_ptp_settings_are_validated() {
        for ms in [999_u32, 300_001] {
            let mut config = Config::new(2);
            config.sap_interval_ms = ms;
            assert_eq!(config.validate(), Err(ConfigError::SapInterval(ms)));
        }
        let mut sap = Config::new(2);
        sap.sap_address = Ipv4Addr::LOCALHOST;
        assert_eq!(
            sap.validate(),
            Err(ConfigError::SapAddress(Ipv4Addr::LOCALHOST))
        );
        let mut sap = Config::new(2);
        sap.sap = true;
        sap.sap_interval_ms = 1_000;
        assert!(resolve_config(sap).sap);

        let mut config = Config::new(2);
        config.interface = Ipv4Addr::new(239, 1, 1, 1);
        assert_eq!(
            config.validate(),
            Err(ConfigError::SourceInterface(config.interface))
        );
        let mut config = Config::new(2);
        config.interface = Ipv4Addr::BROADCAST;
        assert_eq!(
            config.validate(),
            Err(ConfigError::SourceInterface(Ipv4Addr::BROADCAST))
        );
        for destination in [Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST] {
            let mut config = Config::new(2);
            config.destination = destination;
            assert_eq!(
                config.validate(),
                Err(ConfigError::Destination(destination))
            );
        }
        for port in [1_023_u16, 5_005, 65_535] {
            let mut config = Config::new(2);
            config.port = port;
            assert_eq!(config.validate(), Err(ConfigError::Port(port)));
        }
        let mut config = Config::new(2);
        config.ttl = 0;
        assert_eq!(config.validate(), Err(ConfigError::Ttl));
        for pt in [0_u8, 95, 128, 255] {
            let mut config = Config::new(2);
            config.payload_type = pt;
            assert_eq!(config.validate(), Err(ConfigError::PayloadType(pt)));
        }

        let mut config = Config::new(2);
        config.ptp.domain = 128;
        assert_eq!(config.validate(), Err(ConfigError::PtpDomain(128)));
        let mut config = Config::new(2);
        config.ptp.multicast = Ipv4Addr::new(192, 0, 2, 1);
        assert_eq!(
            config.validate(),
            Err(ConfigError::PtpMulticast(Ipv4Addr::new(192, 0, 2, 1)))
        );
        let mut config = Config::new(2);
        config.ptp.interface = Ipv4Addr::new(224, 0, 0, 1);
        assert_eq!(
            config.validate(),
            Err(ConfigError::PtpInterface(config.ptp.interface))
        );
        for master in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(239, 0, 0, 1),
        ] {
            let mut config = Config::new(2);
            config.ptp.unicast_master = Some(master);
            assert_eq!(config.validate(), Err(ConfigError::PtpMaster(master)));
        }
        let mut config = Config::new(2);
        config.ptp.event_port = 320;
        config.ptp.general_port = 320;
        assert_eq!(
            config.validate(),
            Err(ConfigError::PtpPorts {
                event: 320,
                general: 320
            })
        );
        let mut config = Config::new(2);
        config.ptp.event_port = 0;
        config.ptp.general_port = 0;
        let normalized = resolve_config(config).ptp;
        assert_eq!((normalized.event_port, normalized.general_port), (319, 320));
    }

    #[test]
    fn explicit_flows_are_validated_and_cover_the_layout_in_order() {
        let mut config = Config::new(8);
        config.ssrc_base = 100;
        config.flows = vec![flow(group(1), 5004, 0, 4), flow(group(2), 5006, 4, 4)];
        let resolved = resolve_config(config);
        assert_eq!(resolved.flows.len(), 2);
        assert_eq!(resolved.flows[0].ssrc, 100);
        assert_eq!(resolved.flows[1].ssrc, 101);
        assert_eq!(resolved.flows[1].destination.port(), 5006);

        let check = |flows: Vec<FlowConfig>| -> ConfigError {
            let mut config = Config::new(8);
            config.ssrc_base = 100;
            config.flows = flows;
            config.validate().expect_err("flow list must be rejected")
        };
        assert_eq!(
            check(vec![flow(group(1), 5005, 0, 8)]),
            ConfigError::Flow {
                index: 0,
                error: FlowError::Port(5005)
            }
        );
        assert_eq!(
            check(vec![flow(group(1), 5004, 0, 9)]),
            ConfigError::Flow {
                index: 0,
                error: FlowError::Channels {
                    channels: 9,
                    max: 8
                }
            }
        );
        assert_eq!(
            check(vec![flow(group(1), 5004, 1, 8)]),
            ConfigError::Flow {
                index: 0,
                error: FlowError::Offset {
                    expected: 0,
                    actual: 1
                }
            }
        );
        assert_eq!(
            check(vec![flow(group(1), 5004, 0, 4), flow(group(2), 5004, 4, 3)]),
            ConfigError::FlowCoverage {
                expected: 8,
                actual: 7
            }
        );
        let mut duplicate_ssrc = flow(group(2), 5004, 4, 4);
        duplicate_ssrc.ssrc = 100;
        assert_eq!(
            check(vec![flow(group(1), 5004, 0, 4), duplicate_ssrc]),
            ConfigError::Flow {
                index: 1,
                error: FlowError::DuplicateSsrc(100)
            }
        );
        assert_eq!(
            check(vec![flow(group(1), 5004, 0, 4), flow(group(1), 5004, 4, 4)]),
            ConfigError::Flow {
                index: 1,
                error: FlowError::DuplicateDestination(SocketAddrV4::new(group(1), 5004)),
            }
        );
        assert_eq!(
            check(vec![flow(group(1), 5004, 0, 4), flow(group(1), 5006, 4, 4)]),
            ConfigError::Flow {
                index: 1,
                error: FlowError::DuplicateMulticastGroup(group(1)),
            }
        );
        let mut bad_ttl = flow(group(1), 5004, 0, 8);
        bad_ttl.ttl = 0;
        assert_eq!(
            check(vec![bad_ttl]),
            ConfigError::Flow {
                index: 0,
                error: FlowError::Ttl
            }
        );
        let mut bad_interface = flow(group(1), 5004, 0, 8);
        bad_interface.interface = Ipv4Addr::new(224, 0, 0, 1);
        assert_eq!(
            check(vec![bad_interface]),
            ConfigError::Flow {
                index: 0,
                error: FlowError::Interface(Ipv4Addr::new(224, 0, 0, 1))
            }
        );
        let mut bad_pt = flow(group(1), 5004, 0, 8);
        bad_pt.payload_type = 95;
        assert_eq!(
            check(vec![bad_pt]),
            ConfigError::Flow {
                index: 0,
                error: FlowError::PayloadType(95)
            }
        );
        let mut bad_destination = flow(group(1), 5004, 0, 8);
        bad_destination.destination = "0.0.0.0:5004".parse().unwrap();
        assert_eq!(
            check(vec![bad_destination]),
            ConfigError::Flow {
                index: 0,
                error: FlowError::Destination(Ipv4Addr::UNSPECIFIED)
            }
        );

        // Nine explicit rows exceed the flow ceiling before per-row checks.
        let rows = (0..9)
            .map(|i| flow(Ipv4Addr::new(239, 1, 0, 1 + i as u8), 5004, i, 1))
            .collect::<Vec<_>>();
        let mut nine = Config::new(9);
        nine.flows = rows;
        assert_eq!(nine.validate(), Err(ConfigError::FlowCount(9)));
    }

    #[test]
    fn latency_controls_are_validated_and_resolved() {
        let default = resolve_config(Config::new(2));
        assert_eq!(default.cushion_slots, 4);
        assert_eq!(default.catch_up_slots, 4);
        assert_eq!(default.lead_ns, 1_000_000);

        let mut tuned = Config::new(2);
        tuned.cushion_ms = Some(2);
        tuned.catch_up_ms = Some(1);
        tuned.send_lead_us = Some(250);
        let resolved = resolve_config(tuned);
        assert_eq!(resolved.cushion_slots, 2);
        assert_eq!(resolved.catch_up_slots, 1);
        assert_eq!(resolved.lead_ns, 250_000);

        // With no explicit catch-up budget it follows the configured cushion.
        let mut follow = Config::new(2);
        follow.cushion_ms = Some(6);
        let resolved = resolve_config(follow);
        assert_eq!(resolved.cushion_slots, 6);
        assert_eq!(resolved.catch_up_slots, 6);
        // Zero disables extra catch-up slots; the current slot still goes out.
        let mut disabled = Config::new(2);
        disabled.cushion_ms = Some(2);
        disabled.catch_up_ms = Some(0);
        assert_eq!(resolve_config(disabled).catch_up_slots, 0);

        let mut zero = Config::new(2);
        zero.cushion_ms = Some(0);
        assert!(matches!(
            zero.validate(),
            Err(ConfigError::Cushion { ms: 0, .. })
        ));
        // The cushion must leave room for one packet in the ring.
        let mut too_big = Config::new(2);
        too_big.buffer_ms = 8;
        too_big.cushion_ms = Some(8);
        assert_eq!(
            too_big.validate(),
            Err(ConfigError::Cushion {
                ms: 8,
                slot_us: 1_000,
                capacity_frames: 384,
            })
        );
        let mut fits = Config::new(2);
        fits.buffer_ms = 8;
        fits.cushion_ms = Some(7);
        assert_eq!(resolve_config(fits).cushion_slots, 7);

        let mut over_catch = Config::new(2);
        over_catch.cushion_ms = Some(2);
        over_catch.catch_up_ms = Some(3);
        assert_eq!(
            over_catch.validate(),
            Err(ConfigError::CatchUp { ms: 3, max_ms: 2 })
        );

        let mut over_lead = Config::new(2);
        over_lead.send_lead_us = Some(1_001);
        assert_eq!(
            over_lead.validate(),
            Err(ConfigError::SendLead {
                us: 1_001,
                max_us: 1_000,
            })
        );
        over_lead.send_lead_us = Some(0);
        assert_eq!(resolve_config(over_lead).lead_ns, 0);

        // At 4 ms ptime the legacy cushion stays four slots and the legacy
        // lead stays capped at 2 ms; an explicit cushion rounds up to slots.
        let mut four = Config::new(2);
        four.packet_time_us = 4_000;
        let resolved = resolve_config(four);
        assert_eq!(resolved.cushion_slots, 4);
        assert_eq!(resolved.catch_up_slots, 1);
        assert_eq!(resolved.lead_ns, 2_000_000);

        let mut four_lead = Config::new(2);
        four_lead.packet_time_us = 4_000;
        four_lead.send_lead_us = Some(4_000);
        assert_eq!(resolve_config(four_lead).lead_ns, 4_000_000);

        let mut four_cushion = Config::new(2);
        four_cushion.packet_time_us = 4_000;
        four_cushion.cushion_ms = Some(4);
        let resolved = resolve_config(four_cushion);
        assert_eq!(resolved.cushion_slots, 1);
        assert_eq!(resolved.catch_up_slots, 1);

        let mut four_short = Config::new(2);
        four_short.packet_time_us = 4_000;
        four_short.cushion_ms = Some(1);
        let resolved = resolve_config(four_short);
        assert_eq!(resolved.cushion_slots, 1);
        assert_eq!(resolved.catch_up_slots, 0);
    }

    #[test]
    fn validate_is_pure_and_does_not_consume_the_config() {
        let config = Config::new(4);
        assert_eq!(config.validate(), Ok(()));
        assert_eq!(config.validate(), Ok(()));
        let resolved = resolve_config(config);
        assert_eq!(resolved.flows.len(), 1);
    }
}
