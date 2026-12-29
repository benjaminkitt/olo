//! Rex audio uses signed, little-endian samples. A single WebSocket message
//! holds a whole number of mono samples or interleaved stereo frames.

use olo_preview::audio::LiveSink;
use olo_rex_client::{
    BytesDataStream, RexStream,
    data::{MICROPHONE, SPEAKER, SPEAKER_40},
};
use olo_system::recording::{Capture, CaptureStart};
use tokio::sync::{mpsc, oneshot};

const MIC_RATE: u32 = 16_000;
const PACKET_MS: u32 = 20;
const SAMPLES: usize = (MIC_RATE * PACKET_MS / 1000) as usize;
const INPUT_LOST: &str = "The selected microphone is unavailable.";
const OUTPUT_LOST: &str = "The selected sound output is unavailable.";

fn encode(tx: &mpsc::Sender<Vec<u8>>, input: &[f32]) {
    // A slow network must never stall the capture thread.
    for chunk in input.chunks(SAMPLES) {
        let Ok(slot) = tx.try_reserve() else { break };
        let bytes = chunk.iter().flat_map(|s| ((s * 32768.).round() as i16).to_le_bytes());
        slot.send(bytes.collect());
    }
}

fn speaker_format(protocol: &str) -> Result<(u32, u8), String> {
    match protocol {
        SPEAKER_40 => Ok((24_000, 1)),
        SPEAKER => Ok((48_000, 2)),
        _ => Err("The host selected an unsupported speaker format.".into()),
    }
}

fn decode(bytes: &[u8], channels: u8, output: &mut Vec<i16>) -> Result<(), String> {
    if !bytes.len().is_multiple_of(2 * channels as usize) {
        return Err("The host sent a partial audio frame.".into());
    }
    output.clear();
    output.extend(bytes.as_chunks::<2>().0.iter().copied().map(i16::from_le_bytes));
    Ok(())
}

type Stream = BytesDataStream<RexStream>;

pub(super) async fn pump(stream: &mut Stream, protocol: &str, device: String, start: CaptureStart, live: impl FnOnce()) -> Result<(), String> {
    let (lost, reason) = oneshot::channel::<String>();
    let transfer = async {
        if protocol == MICROPHONE {
            let (tx, mut input) = mpsc::channel(4);
            let (ready, started) = oneshot::channel();
            let (stop, finish) = oneshot::channel::<()>();
            // Both starting and deleting a capture can wait for the sound server.
            // Dropping the sender closes it even if the caller is cancelled during startup.
            tokio::task::spawn_blocking(move || {
                let gate = start.clone();
                let capture = Capture::start_fixed_for(
                    "Olo Rex Client",
                    &start,
                    &device,
                    1,
                    MIC_RATE,
                    PACKET_MS,
                    "Rex Microphone",
                    move |samples| {
                        if !gate.is_cancelled() {
                            encode(&tx, samples);
                        }
                    },
                    move |_| {
                        let _ = lost.send(INPUT_LOST.into());
                    },
                );
                match capture {
                    Ok(_recording) => {
                        if ready.send(Ok(())).is_ok() {
                            let _ = finish.blocking_recv();
                        }
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            });
            started.await.map_err(|_| INPUT_LOST)??;
            live();
            let result = loop {
                tokio::select! {
                    packet = input.recv() => {
                        let bytes = packet.ok_or(INPUT_LOST)?;
                        tokio::time::timeout(std::time::Duration::from_secs(2), stream.write_all(&bytes))
                            .await.map_err(|_| "The host stopped accepting microphone audio.")?.map_err(super::rpc_error)?;
                    }
                    remote = stream.read_audio() => break match remote.map_err(super::rpc_error)? {
                        None => Ok(()),
                        Some(_) => Err("The host sent data to a microphone channel.".into()),
                    },
                }
            };
            drop(stop);
            result
        } else {
            let (rate, channels) = speaker_format(protocol)?;
            let sink = tokio::task::spawn_blocking(move || {
                LiveSink::start_pinned(rate, channels, &device, move || {
                    let _ = lost.send(OUTPUT_LOST.into());
                })
            })
            .await
            .map_err(|_| OUTPUT_LOST)??;
            live();
            let mut samples = Vec::new();
            while let Some(bytes) = stream.read_audio().await.map_err(super::rpc_error)? {
                decode(&bytes, channels, &mut samples)?;
                sink.push(&samples);
            }
            Ok(())
        }
    };
    tokio::pin!(transfer);
    tokio::select! {
        result = &mut transfer => result,
        result = reason => match result {
            Ok(error) => Err(error),
            Err(_) => transfer.await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microphone_saturates_little_endian_samples_and_bounds_backpressure() {
        let (tx, mut rx) = mpsc::channel(2);
        encode(&tx, &[-2., -1., -0.5, 0., 1., 2.]);
        assert_eq!(rx.try_recv().unwrap(), [0, 128, 0, 128, 0, 192, 0, 0, 255, 127, 255, 127]);
        encode(&tx, &vec![0.; MIC_RATE as usize]);
        assert_eq!(rx.try_recv().unwrap().len(), 640);
        assert_eq!(rx.try_recv().unwrap().len(), 640);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn stereo_never_plays_a_partial_frame_and_legacy_speakers_are_mono() {
        assert_eq!(speaker_format(SPEAKER_40), Ok((24_000, 1)));
        assert_eq!(speaker_format(SPEAKER), Ok((48_000, 2)));
        assert!(speaker_format(MICROPHONE).is_err());
        let mut samples = Vec::new();
        decode(&[0x00, 0x80, 0x01, 0x00], 2, &mut samples).unwrap();
        assert_eq!(samples, [-32768, 1]);
        assert!(decode(&[0, 1], 2, &mut samples).is_err());
        decode(&[0, 1], 1, &mut samples).unwrap();
        assert_eq!(samples, [256]);
        assert!(decode(&[1], 1, &mut samples).is_err());
    }
}
