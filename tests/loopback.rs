//! End-to-end loopback test of the public Sender API.
//!
//! A mock PTPv2 grandmaster on localhost drives start/lock and RTP pacing.
//! The RTP sink decodes the packets the sender emits; no multicast or audio
//! device is involved.

use aes67_tx::ptp::codec::{self, Body, Message, PTP_TIMESCALE, TWO_STEP};
use aes67_tx::time::TimestampMode;
use aes67_tx::{Config, Error, EventKind, Sender};
use std::{
    net::{Ipv4Addr, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const IP: Ipv4Addr = Ipv4Addr::LOCALHOST;
const GM: [u8; 8] = [0x12; 8];
const EPOCH: i128 = 1_900_000_000_000_000_000;

fn codec_announce(grandmaster: [u8; 8]) -> codec::Announce {
    codec::Announce {
        origin_ns: 0,
        current_utc_offset: 0,
        priority1: 128,
        clock_class: 248,
        clock_accuracy: 0xfe,
        offset_scaled_log_variance: 0xffff,
        priority2: 128,
        grandmaster,
        steps_removed: 0,
        time_source: 0xa0,
    }
}

fn bind() -> UdpSocket {
    UdpSocket::bind((IP, 0)).unwrap()
}

fn port(socket: &UdpSocket) -> u16 {
    socket.local_addr().unwrap().port()
}

/// RTP media ports must be even (RFC 3551 clause 8).
fn bind_even() -> UdpSocket {
    loop {
        let socket = bind();
        if port(&socket).is_multiple_of(2) {
            return socket;
        }
    }
}

struct Mock {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Mock {
    fn spawn(
        event: UdpSocket,
        general: UdpSocket,
        dest_event: u16,
        dest_general: u16,
        version: u8,
    ) -> Self {
        event.set_nonblocking(true).unwrap();
        general.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&stop);
        let join = thread::spawn(move || {
            let start = Instant::now();
            let stamp = || EPOCH + start.elapsed().as_nanos() as i128;
            let mut sequence = 0_u16;
            let mut next = Instant::now();
            let mut buf = [0_u8; 64];
            let send = |socket: &UdpSocket, target: u16, sequence, flags, body| {
                let mut bytes = [0_u8; 64];
                let msg = Message {
                    domain: 19,
                    log_interval: if matches!(body, Body::Announce { .. }) {
                        -1
                    } else {
                        0
                    },
                    source: [7; 10],
                    seq: sequence,
                    flags,
                    correction_scaled_ns: 0,
                    body,
                };
                let length = codec::encode(msg, &mut bytes).len();
                bytes[1] = version;
                let _ = socket.send_to(&bytes[..length], (IP, target));
            };
            while !cancel.load(Ordering::Acquire) {
                if Instant::now() >= next {
                    // Eleven Syncs per advertised Announce interval.
                    if sequence.is_multiple_of(11) {
                        send(
                            &general,
                            dest_general,
                            sequence,
                            PTP_TIMESCALE,
                            Body::Announce(codec_announce(GM)),
                        );
                    }
                    let tx = stamp();
                    send(&event, dest_event, sequence, TWO_STEP, Body::Sync);
                    send(&general, dest_general, sequence, 0, Body::FollowUp(tx));
                    sequence = sequence.wrapping_add(1);
                    next += Duration::from_millis(45);
                }
                if let Ok((len, _)) = event.recv_from(&mut buf)
                    && let Ok(request) = codec::decode(&buf[..len])
                    && matches!(request.body, Body::DelayReq(_))
                {
                    let rx = stamp();
                    send(
                        &general,
                        dest_general,
                        request.seq,
                        0,
                        Body::DelayResp {
                            received_ns: rx,
                            requester: request.source,
                        },
                    );
                }
                thread::sleep(Duration::from_micros(70));
            }
        });
        Self {
            stop,
            join: Some(join),
        }
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn loopback_config(channels: usize) -> (Config, Mock, UdpSocket) {
    let event = bind();
    let general = bind();
    let local_event = bind();
    let local_general = bind();
    let sink = bind_even();
    let (event_port, general_port) = (port(&event), port(&general));
    let (local_event_port, local_general_port) = (port(&local_event), port(&local_general));
    let sink_port = port(&sink);
    drop((local_event, local_general));
    let gm = Mock::spawn(event, general, local_event_port, local_general_port, 0x12);
    let mut config = Config::new(channels);
    config.name = "loopback-test".into();
    config.interface = IP;
    config.destination = IP;
    config.port = sink_port;
    config.ptp.interface = IP;
    config.ptp.domain = 19;
    config.ptp.event_port = event_port;
    config.ptp.general_port = general_port;
    config.ptp.local_event_port = local_event_port;
    config.ptp.local_general_port = local_general_port;
    config.ptp.unicast_master = Some(IP);
    config.lock_timeout_ms = 3_200;
    (config, gm, sink)
}

#[test]
fn locks_streams_l24_rtp_and_stops_cleanly() {
    let (config, _gm, sink) = loopback_config(2);
    sink.set_nonblocking(true).unwrap();
    let mut sender = Sender::new(config).expect("loopback PTP master should lock");
    assert_eq!(sender.input_channels(), 2);
    assert_eq!(sender.flow_count(), 1);

    let event = sender
        .poll_event()
        .expect("STARTED is queued before start returns");
    assert_eq!(event.kind, EventKind::Started);
    assert_eq!(event.error(), None);

    let sdp = sender
        .sdp(0)
        .expect("SDP exists once a media clock is locked");
    assert!(sdp.contains("c=IN IP4 127.0.0.1\r\n"), "{sdp}");
    assert!(
        sdp.contains("m=audio ") && sdp.contains("RTP/AVP 96\r\n"),
        "{sdp}"
    );
    assert!(sdp.contains("a=rtpmap:96 L24/48000/2\r\n"), "{sdp}");
    assert!(sdp.contains("a=ptime:1\r\n"), "{sdp}");
    assert!(sdp.contains("a=framecount:48\r\n"), "{sdp}");
    assert!(
        sdp.contains("a=ts-refclk:ptp=IEEE1588-2008:12-12-12-12-12-12-12-12:19\r\n"),
        "{sdp}"
    );
    assert!(sdp.contains("a=mediaclk:direct=0\r\n"), "{sdp}");
    assert!(sender.sdp(1).is_none());

    // A block that is not a whole number of stereo frames is rejected
    // without touching the producer timeline.
    assert_eq!(sender.submit(0, &[0.0; 3]), Err(Error::InvalidArgument));

    // 10 ms stereo blocks: left +0.25, right -0.5, i.e. L24 0x200000 and
    // 0xC00000 big-endian. 40 blocks keep the sender fed for 400 ms.
    let mut block = Vec::with_capacity(480 * 2);
    for _ in 0..480 {
        block.push(0.25_f32);
        block.push(-0.5_f32);
    }
    let mut received: Vec<Vec<u8>> = Vec::new();
    let mut buffer = [0_u8; 2048];
    let started = Instant::now();
    let mut first_frame = 0_u64;
    let mut drain = |sink: &UdpSocket| {
        while let Ok(size) = sink.recv(&mut buffer) {
            received.push(buffer[..size].to_vec());
        }
    };
    for index in 0..40_u64 {
        let due = started + Duration::from_millis(index * 10);
        while Instant::now() < due {
            thread::sleep(Duration::from_micros(200));
            drain(&sink);
        }
        sender
            .submit(first_frame, &block)
            .expect("ring has room for a 10 ms block");
        first_frame += 480;
        drain(&sink);
    }
    // Let the four-slot cushion and the last blocks drain.
    let tail = Instant::now() + Duration::from_millis(80);
    while Instant::now() < tail {
        thread::sleep(Duration::from_millis(2));
        drain(&sink);
    }

    assert!(
        received.len() >= 100,
        "expected a 1 kHz stream, got {} packets",
        received.len()
    );
    let mut first_sequence = None;
    let mut last_sequence = 0_u16;
    let mut last_timestamp = 0_u32;
    let mut audio_packets = 0_usize;
    let mut ssrc = None;
    for (index, packet) in received.iter().enumerate() {
        assert_eq!(packet.len(), 12 + 48 * 2 * 3, "packet {index} size");
        assert_eq!(packet[0] & 0xf0, 0x80, "RTP version");
        assert_eq!(packet[1] & 0x7f, 96, "payload type");
        assert_eq!(packet[1] & 0x80, 0, "AES67 marker bit must stay clear");
        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
        let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let packet_ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
        if first_sequence.is_some() {
            assert_eq!(
                sequence,
                last_sequence.wrapping_add(1),
                "sequence at {index}"
            );
            assert_eq!(
                timestamp.wrapping_sub(last_timestamp),
                48,
                "timestamp at {index}"
            );
            assert_eq!(packet_ssrc, ssrc.unwrap(), "SSRC at {index}");
        } else {
            first_sequence = Some(sequence);
            ssrc = Some(packet_ssrc);
            assert_ne!(packet_ssrc, 0);
        }
        last_sequence = sequence;
        last_timestamp = timestamp;

        let payload = &packet[12..];
        if payload.iter().any(|&byte| byte != 0) {
            audio_packets += 1;
            for frame in payload.as_chunks::<6>().0 {
                assert_eq!(
                    &frame[..3],
                    &[0x20, 0x00, 0x00],
                    "left L24 at packet {index}"
                );
                assert_eq!(
                    &frame[3..],
                    &[0xC0, 0x00, 0x00],
                    "right L24 at packet {index}"
                );
            }
        }
    }
    assert!(
        audio_packets >= 50,
        "expected real PCM on the wire, got {audio_packets} audio packets"
    );

    let counters = sender.counters();
    assert!(counters.packets >= received.len() as u64);
    assert_eq!(counters.errors, 0);
    assert_eq!(counters.dropped, 0);
    assert_eq!(counters.late, 0);
    assert_eq!(counters.locked, 1);
    assert!(
        counters.silent > 0,
        "the prebuffer cushion starts as silence"
    );
    assert!(counters.bytes >= received.len() as u64 * 300);
    let stats = sender.ring_stats().expect("worker is alive");
    assert_eq!(stats.capacity_frames, 4_800);
    assert_eq!(stats.resyncs, 0);
    let status = sender
        .ptp_status()
        .expect("PTP status is refreshed by the worker");
    assert_eq!(status.domain, 19);
    assert_eq!(status.gm, Some(GM));
    assert_eq!(status.source, aes67_tx::ptp::Source::ExternalGm);

    sender.stop(Duration::from_secs(2)).expect("worker joins");
    assert_eq!(sender.submit(0, &block), Err(Error::InvalidState));
    assert!(sender.ring_stats().is_none());
    assert_eq!(
        sender.poll_event().map(|event| event.kind),
        Some(EventKind::StopComplete)
    );
    assert!(sender.poll_event().is_none());
    // Counters stay readable after stop and keep the last values.
    assert!(sender.counters().packets >= counters.packets);
}

#[test]
fn tuned_cushion_catch_up_and_lead_stream_cleanly() {
    let (mut config, _gm, sink) = loopback_config(1);
    config.cushion_ms = Some(2);
    config.catch_up_ms = Some(1);
    config.send_lead_us = Some(250);
    sink.set_nonblocking(true).unwrap();
    let mut sender = Sender::new(config).expect("loopback PTP master should lock");
    assert_eq!(
        sender.poll_event().map(|event| event.kind),
        Some(EventKind::Started)
    );

    let block = vec![0.25_f32; 480];
    let mut received: Vec<Vec<u8>> = Vec::new();
    let mut buffer = [0_u8; 2048];
    let mut drain = |sink: &UdpSocket| {
        while let Ok(size) = sink.recv(&mut buffer) {
            received.push(buffer[..size].to_vec());
        }
    };
    let started = Instant::now();
    for index in 0..20_u64 {
        let due = started + Duration::from_millis(index * 10);
        while Instant::now() < due {
            thread::sleep(Duration::from_micros(200));
            drain(&sink);
        }
        sender
            .submit(index * 480, &block)
            .expect("ring has room for a 10 ms block");
        drain(&sink);
    }
    let tail = Instant::now() + Duration::from_millis(80);
    while Instant::now() < tail {
        thread::sleep(Duration::from_millis(2));
        drain(&sink);
    }

    assert!(
        received.len() >= 240,
        "expected about 280 packets over the short run, got {}",
        received.len()
    );
    let mut first: Option<(u16, u32)> = None;
    let mut audio_packets = 0_usize;
    for (index, packet) in received.iter().enumerate() {
        assert_eq!(packet.len(), 12 + 48 * 3, "packet {index} size");
        assert_eq!(packet[0] & 0xf0, 0x80, "RTP version");
        assert_eq!(packet[1] & 0x7f, 96, "payload type");
        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
        let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        if let Some((last_sequence, last_timestamp)) = first {
            assert_eq!(
                sequence,
                last_sequence.wrapping_add(1),
                "sequence at {index}"
            );
            assert_eq!(
                timestamp.wrapping_sub(last_timestamp),
                48,
                "timestamp at {index}"
            );
        }
        first = Some((sequence, timestamp));
        let payload = &packet[12..];
        if payload.iter().any(|&byte| byte != 0) {
            audio_packets += 1;
            for frame in payload.as_chunks::<3>().0 {
                assert_eq!(frame, &[0x20, 0x00, 0x00], "L24 at packet {index}");
            }
        }
    }
    assert!(audio_packets >= 190, "got {audio_packets} audio packets");
    let counters = sender.counters();
    assert_eq!(counters.errors, 0);
    assert_eq!(counters.dropped, 0);
    assert_eq!(counters.late, 0);
    assert_eq!(counters.locked, 1);
    assert!(counters.silent > 0);
    sender.stop(Duration::from_secs(2)).expect("worker joins");
    assert_eq!(
        sender.poll_event().map(|event| event.kind),
        Some(EventKind::StopComplete)
    );
}

#[test]
fn explicit_hardware_timestamping_is_unavailable_at_start() {
    let mut config = Config::new(1);
    config.timestamp_mode = TimestampMode::Hardware;
    // Validation succeeds; the backend is what is unavailable.
    assert_eq!(config.validate(), Ok(()));
    assert_eq!(
        Sender::new(config).err(),
        Some(Error::TimestampingUnavailable)
    );
}

#[test]
fn no_master_times_out_without_transmitting() {
    let sink = bind_even();
    let mut config = Config::new(2);
    config.interface = IP;
    config.destination = IP;
    config.port = port(&sink);
    config.ptp.interface = IP;
    config.ptp.unicast_master = Some(IP);
    config.lock_timeout_ms = 100;
    let started = Instant::now();
    assert_eq!(Sender::new(config).err(), Some(Error::LockTimeout));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "lock timeout must bound startup"
    );
    sink.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut buffer = [0_u8; 2048];
    assert!(
        sink.recv(&mut buffer).is_err(),
        "no RTP may be sent without a PTP lock"
    );
}

#[test]
fn invalid_configuration_is_reported_before_any_network_io() {
    assert_eq!(
        Sender::new(Config::new(0)).err(),
        Some(Error::Config(aes67_tx::ConfigError::Channels(0)))
    );
    let mut config = Config::new(2);
    config.port = 5005;
    assert_eq!(
        Sender::new(config).err(),
        Some(Error::Config(aes67_tx::ConfigError::Port(5005)))
    );
}

#[test]
fn sender_and_config_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Config>();
    assert_send_sync::<Sender>();
    assert_send_sync::<Error>();
}
