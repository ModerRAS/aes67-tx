//! Send a quiet 1 kHz stereo test tone as AES67 L24 RTP.
//!
//! Requires a PTPv2 master reachable on the chosen interface. Usage:
//!
//! ```text
//! cargo run --release --example send_tone -- <local-ipv4> <destination-ipv4> [seconds]
//! ```

use aes67_tx::{Config, Sender};
use std::{
    env,
    f32::consts::TAU,
    net::Ipv4Addr,
    time::{Duration, Instant},
};

const CHANNELS: usize = 2;
const SAMPLE_RATE: f32 = 48_000.0;
const FRAMES_PER_BLOCK: usize = 480; // 10 ms at 48 kHz
const TONE_HZ: f32 = 1_000.0;
const AMPLITUDE: f32 = 0.05;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let usage = "usage: send_tone <local-ipv4> <destination-ipv4> [seconds]";
    let interface: Ipv4Addr = args.next().ok_or(usage)?.parse()?;
    let destination: Ipv4Addr = args.next().ok_or(usage)?.parse()?;
    let seconds: f32 = args
        .next()
        .map(|value| value.parse())
        .transpose()?
        .unwrap_or(5.0);
    let blocks = ((seconds.max(0.0) * 100.0).round() as u64).max(1);

    let mut config = Config::new(CHANNELS);
    config.name = "aes67-tx-example".into();
    config.interface = interface;
    config.ptp.interface = interface;
    config.destination = destination;
    config.lock_timeout_ms = 15_000;

    let mut sender = Sender::new(config)?;
    let mut pcm = vec![0.0_f32; FRAMES_PER_BLOCK * CHANNELS];
    let mut first_frame = 0_u64;
    let mut deadline = Instant::now();
    for _ in 0..blocks {
        for frame in 0..FRAMES_PER_BLOCK {
            let time = (first_frame + frame as u64) as f32 / SAMPLE_RATE;
            let sample = AMPLITUDE * (TAU * TONE_HZ * time).sin();
            for channel in 0..CHANNELS {
                pcm[frame * CHANNELS + channel] = sample;
            }
        }
        sender.submit(first_frame, &pcm)?;
        first_frame += FRAMES_PER_BLOCK as u64;

        while let Some(event) = sender.poll_event() {
            eprintln!("event: {event:?}");
        }

        deadline += Duration::from_millis(10);
        if let Some(wait) = deadline.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        } else {
            deadline = Instant::now();
        }
    }

    println!("counters: {:?}", sender.counters());
    sender.stop(Duration::from_secs(2))?;
    Ok(())
}
