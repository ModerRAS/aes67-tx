//! Safe, session-scoped AES67 sender API.
//!
//! [`Sender::new`] validates a [`Config`], binds the PTP and RTP sockets and
//! blocks until the PTP follower locks (or the configured lock timeout
//! expires). Produced PCM is then submitted with [`Sender::submit`]; the
//! sender's worker paces RTP packets on the PTP media clock, optionally
//! announces the SDP over SAP, and publishes lifecycle events and counters.

use crate::{
    config::{Config, ConfigError},
    ptp::PtpStatus,
    session::{self, Counters, Session},
};
use std::{fmt, time::Duration};

/// Why a sender operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The configuration failed validation.
    Config(ConfigError),
    /// The operation is not valid in the current state (for example submit
    /// before start, after stop, or while the worker is ending).
    InvalidState,
    /// A submitted buffer does not match the configured input width.
    InvalidArgument,
    /// A socket operation failed.
    Io,
    /// Hardware/requested timestamping is not available (software timestamping
    /// is the only implemented backend).
    TimestampingUnavailable,
    /// No PTP master locked within `lock_timeout_ms`, or lock was lost and
    /// the worker stopped.
    LockTimeout,
    /// The worker did not join within the stop timeout. The sender remains
    /// usable for a retry; keep it alive.
    JoinTimeout,
    /// The PCM ring cannot accept the block (producer overrun or a block
    /// larger than the ring). The producer timeline was left unchanged unless
    /// the producer jumped by more than the whole ring, in which case the next
    /// block lands normally.
    QueueFull,
    /// The sender worker stopped unexpectedly; poll events for details.
    WorkerFailed,
    /// A caller-provided buffer was too small for the SDP.
    BufferTooSmall,
    /// An internal error code without a more specific public meaning.
    Other(i32),
}

impl From<ConfigError> for Error {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(error) => write!(f, "invalid configuration: {error}"),
            Self::InvalidState => write!(f, "operation is not valid in the current sender state"),
            Self::InvalidArgument => {
                write!(f, "PCM buffer does not match the configured input width")
            }
            Self::Io => write!(f, "socket I/O failed"),
            Self::TimestampingUnavailable => {
                write!(f, "requested timestamping backend is unavailable")
            }
            Self::LockTimeout => write!(f, "PTP lock was not acquired before the timeout"),
            Self::JoinTimeout => write!(f, "sender worker did not stop before the timeout"),
            Self::QueueFull => write!(f, "PCM ring is full or the block exceeds its capacity"),
            Self::WorkerFailed => write!(f, "sender worker stopped unexpectedly"),
            Self::BufferTooSmall => write!(f, "output buffer is too small for the SDP"),
            Self::Other(code) => write!(f, "sender error code {code}"),
        }
    }
}

impl std::error::Error for Error {}

impl Error {
    fn from_code(code: i32) -> Self {
        match code {
            session::INVALID => Self::InvalidArgument,
            session::STATE => Self::InvalidState,
            session::IO => Self::Io,
            session::UNAVAILABLE => Self::TimestampingUnavailable,
            session::LOCK_TIMEOUT => Self::LockTimeout,
            session::JOIN_TIMEOUT => Self::JoinTimeout,
            session::QUEUE_FULL => Self::QueueFull,
            session::WORKER_FAILURE => Self::WorkerFailed,
            session::BUFFER_TOO_SMALL => Self::BufferTooSmall,
            other => Self::Other(other),
        }
    }
}

/// Lifecycle notification from the sender worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    /// The worker reached PTP lock; the session is now sending.
    Started,
    /// An active worker stopped unexpectedly. `code`/`detail` carry the
    /// internal error code and OS error detail.
    SenderExited,
    /// A stop request joined the worker and released its resources.
    StopComplete,
    /// PTP lock was lost. Without holdover RTP stops and SAP is withdrawn;
    /// with holdover enabled RTP continues until the holdover window expires.
    PtpLost,
}

/// A lifecycle event popped by [`Sender::poll_event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub kind: EventKind,
    /// Internal error code; zero for normal events. See [`Event::error`].
    pub code: i32,
    /// OS error detail when the worker reports an I/O failure.
    pub detail: i32,
}

impl Event {
    /// Interprets the event's error code, if it reports a failure.
    pub fn error(&self) -> Option<Error> {
        (self.code != 0).then(|| Error::from_code(self.code))
    }
}

/// Diagnostic snapshot of the PCM ring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RingStats {
    /// Producer timeline re-anchors caused by a jump larger than the ring.
    pub resyncs: u64,
    /// Frames currently buffered.
    pub queued_frames: u64,
    /// Ring capacity in frames.
    pub capacity_frames: u64,
}

/// A running AES67 transmit session.
///
/// The sender owns a background worker thread and the sockets. Management
/// methods ([new](Self::new), [stop](Self::stop)) are safe to call from one
/// controlling thread; [submit](Self::submit), [counters](Self::counters),
/// [poll_event](Self::poll_event) and the status getters may be called
/// concurrently from other threads.
///
/// Dropping a running sender stops it (with a short join timeout). Call
/// [stop](Self::stop) explicitly to choose the timeout and observe errors.
pub struct Sender {
    inner: Session,
    inputs: usize,
    flows: usize,
}

impl Sender {
    /// Validates `config`, opens the PTP and RTP sockets and starts the
    /// worker. Blocks until the PTP follower has a media clock (returns
    /// [`Error::LockTimeout`] if that does not happen within
    /// `lock_timeout_ms`) or startup fails.
    ///
    /// A [`EventKind::Started`] event is queued when startup succeeds.
    pub fn new(config: Config) -> Result<Self, Error> {
        let resolved = config.resolve()?;
        let inputs = resolved.inputs;
        let flows = resolved.flows.len();
        let inner = Session::default();
        let code = inner.configure(resolved);
        if code != 0 {
            return Err(Error::from_code(code));
        }
        let code = inner.start();
        if code != 0 {
            return Err(Error::from_code(code));
        }
        Ok(Self {
            inner,
            inputs,
            flows,
        })
    }

    /// Number of interleaved input channels [`submit`](Self::submit)
    /// expects.
    pub fn input_channels(&self) -> usize {
        self.inputs
    }

    /// Number of RTP flows in this session.
    pub fn flow_count(&self) -> usize {
        self.flows
    }

    /// Submits one block of interleaved f32 PCM on the continuous host frame
    /// timeline. `first_frame` is the host frame index of the block's first
    /// frame; it must not go backwards except for late/duplicate blocks, which
    /// are trimmed against the producer cursor. The block length must be a
    /// multiple of [`input_channels`](Self::input_channels).
    ///
    /// The sender copies the block before returning; the slice is not retained.
    /// Returns [`Error::QueueFull`] when the block does not fit (it is
    /// counted as dropped), [`Error::InvalidState`] before start/after stop.
    pub fn submit(&self, first_frame: u64, pcm: &[f32]) -> Result<(), Error> {
        if !pcm.len().is_multiple_of(self.inputs) {
            return Err(Error::InvalidArgument);
        }
        let frames = pcm.len() / self.inputs;
        // SAFETY: the pointer/length pair comes from a live slice with
        // frames * inputs elements, and the sender copies it synchronously
        // before returning.
        let code = unsafe {
            self.inner
                .submit(first_frame, pcm.as_ptr(), frames, self.inputs)
        };
        if code == 0 {
            Ok(())
        } else {
            Err(Error::from_code(code))
        }
    }

    /// Stops the worker, releasing the sockets and SDP, and queues
    /// [`EventKind::StopComplete`]. Idempotent. On [`Error::JoinTimeout`]
    /// the sender is left alive so the call can be retried.
    pub fn stop(&mut self, timeout: Duration) -> Result<(), Error> {
        let millis = timeout.as_millis().min(u128::from(u32::MAX)) as u32;
        let code = self.inner.stop(millis);
        if code == 0 {
            Ok(())
        } else {
            Err(Error::from_code(code))
        }
    }

    /// Pops the next lifecycle event, if any.
    pub fn poll_event(&self) -> Option<Event> {
        let raw = self.inner.poll()?;
        let kind = match raw.kind {
            session::STARTED => EventKind::Started,
            session::SENDER_EXITED => EventKind::SenderExited,
            session::STOP_COMPLETE => EventKind::StopComplete,
            session::PTP_LOST => EventKind::PtpLost,
            _ => EventKind::SenderExited,
        };
        Some(Event {
            kind,
            code: raw.code,
            detail: raw.detail,
        })
    }

    /// Counters scoped to the current or last start. `dropped` and `late`
    /// count frames; the packet counters count RTP flow datagrams.
    pub fn counters(&self) -> Counters {
        self.inner.counters()
    }

    /// Re-anchors, queued frames and capacity, or `None` when no worker is
    /// alive. Read before stop for a live value.
    pub fn ring_stats(&self) -> Option<RingStats> {
        let (resyncs, queued_frames, capacity_frames) = self.inner.ring_stats()?;
        Some(RingStats {
            resyncs,
            queued_frames,
            capacity_frames,
        })
    }

    /// Latest PTP role/source snapshot while a worker is alive.
    pub fn ptp_status(&self) -> Option<PtpStatus> {
        self.inner.ptp_status()
    }

    /// The SDP currently advertised for zero-based flow `index`, if a media
    /// clock has been established. Before first lock (or after the stream is
    /// withdrawn) this returns `None`. During holdover the last valid SDP
    /// remains available.
    pub fn sdp(&self, index: usize) -> Option<String> {
        if index >= self.flows {
            return None;
        }
        let mut text = None;
        let code = self.inner.with_sdp(index, |sdp| {
            text = Some(sdp.to_owned());
            0
        });
        if code == 0 { text } else { None }
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        // Best effort: a healthy worker joins immediately after cancel. If it
        // does not, detaching is the only option left in Drop.
        let _ = self.inner.stop(2_000);
    }
}
