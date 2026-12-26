use std::{
    error::Error,
    io,
    sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel},
    time::{Duration, Instant},
};

use cpal::{
    Device, FromSample, Host, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use serde::Serialize;
use tokio::sync::mpsc;

use crate::elevenlabs::{LoudnessMeter, samples};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const CHUNK_MILLISECONDS: usize = 100;
/// People often stop while still saying the last word, so recording goes on until
/// they have been quiet this long...
const POST_ROLL: Duration = Duration::from_millis(300);
/// ...or, when it never gets quiet, for this long after the stop.
const MAX_POST_ROLL: Duration = Duration::from_millis(1_200);
/// How often to check for the stop signal between chunks.
const STOP_POLL: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Serialize)]
pub struct MicrophoneView {
    id: String,
    name: String,
    /// The Mac's current default input.
    default: bool,
}

/// Connected input devices; ones whose id or name can't be read are skipped.
pub fn list() -> Vec<MicrophoneView> {
    let host = cpal::default_host();
    let default_id = host
        .default_input_device()
        .and_then(|device| device.id().ok())
        .map(|id| id.to_string());
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    devices
        .filter_map(|device| {
            let id = device.id().ok()?.to_string();
            let name = device.description().ok()?.name().to_owned();
            Some(MicrophoneView {
                default: default_id.as_ref() == Some(&id),
                id,
                name,
            })
        })
        .collect()
}

/// The device with id `preferred`, or the default input when it isn't connected.
fn input_device(host: &Host, preferred: Option<&str>) -> Option<Device> {
    if let Some(preferred) = preferred {
        let found = host.input_devices().ok().and_then(|mut devices| {
            devices.find(|device| device.id().is_ok_and(|id| id.to_string() == preferred))
        });
        if found.is_some() {
            return found;
        }
        eprintln!("Microphone {preferred} not connected; using the default");
    }
    host.default_input_device()
}

pub struct Microphone {
    stream: Stream,
    sample_rate: u32,
    chunks: Receiver<Vec<u8>>,
}

impl Microphone {
    /// Opens the microphone with id `preferred`, falling back to the default input.
    pub fn open(preferred: Option<&str>) -> Result<Self> {
        let device = input_device(&cpal::default_host(), preferred)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no input device found"))?;

        let config = device.default_input_config().map_err(|error| {
            io::Error::other(format!("could not read microphone format: {error}"))
        })?;

        if !matches!(
            config.sample_format(),
            SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16
        ) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "this microphone's sample format ({}) is not supported",
                    config.sample_format()
                ),
            )
            .into());
        }

        let sample_rate = config.sample_rate();
        let channels = config.channels() as usize;
        let stream_config = config.config();
        let (audio, chunks) = channel();
        let chunker = Chunker::new(sample_rate as usize * 2 * CHUNK_MILLISECONDS / 1_000, audio);

        eprintln!(
            "Microphone: {} ({channels} channel(s), {sample_rate} Hz, {})",
            device,
            config.sample_format()
        );

        let stream = match config.sample_format() {
            SampleFormat::F32 => build_stream::<f32>(&device, stream_config, channels, chunker)?,
            SampleFormat::I16 => build_stream::<i16>(&device, stream_config, channels, chunker)?,
            SampleFormat::U16 => build_stream::<u16>(&device, stream_config, channels, chunker)?,
            _ => unreachable!("unsupported formats were filtered out"),
        };

        Ok(Self {
            stream,
            sample_rate,
            chunks,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn start(&self) -> Result<()> {
        self.stream
            .play()
            .map_err(|error| io::Error::other(format!("could not start microphone: {error}")))?;
        Ok(())
    }

    /// Passes chunks to `audio` until `stop` fires and the last word is over, then
    /// closes the microphone. Closes it at once when the sender of `stop` is dropped.
    pub fn record(self, stop: &Receiver<()>, audio: &mpsc::UnboundedSender<Vec<u8>>) {
        let Self {
            stream,
            sample_rate,
            chunks,
        } = self;
        relay(&chunks, stop, audio, sample_rate);
        // Closing the stream sends the trailing partial chunk.
        drop(stream);
        for chunk in chunks {
            let _ = audio.send(chunk);
        }
    }
}

fn relay(
    chunks: &Receiver<Vec<u8>>,
    stop: &Receiver<()>,
    audio: &mpsc::UnboundedSender<Vec<u8>>,
    sample_rate: u32,
) {
    let mut ending = Ending::new(sample_rate);
    let mut stopped = None;
    loop {
        match chunks.recv_timeout(STOP_POLL) {
            Ok(chunk) => {
                ending.push(&chunk);
                let _ = audio.send(chunk);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let stopped = match stopped {
            Some(stopped) => stopped,
            None => match stop.try_recv() {
                Ok(()) => *stopped.insert(Instant::now()),
                Err(TryRecvError::Empty) => continue,
                Err(TryRecvError::Disconnected) => return,
            },
        };
        if ending.is_over(stopped.elapsed()) {
            return;
        }
    }
}

/// Tells when the speaker has finished the word they were saying at the stop.
struct Ending {
    meter: LoudnessMeter,
    /// Samples since the last chunk that may have contained voice.
    quiet: usize,
    enough_quiet: usize,
}

impl Ending {
    fn new(sample_rate: u32) -> Self {
        Self {
            meter: LoudnessMeter::new(sample_rate),
            quiet: 0,
            enough_quiet: samples(sample_rate, POST_ROLL),
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if self.meter.push(chunk).may_be_voice() {
            self.quiet = 0;
        } else {
            self.quiet += chunk.len() / 2;
        }
    }

    fn is_over(&self, since_stop: Duration) -> bool {
        since_stop >= MAX_POST_ROLL || (since_stop >= POST_ROLL && self.quiet >= self.enough_quiet)
    }
}

/// Groups 16-bit mono PCM into fixed-size chunks. The trailing partial chunk is
/// sent when the chunker is dropped (i.e. when the stream closes), so the last
/// words before stopping are not lost.
struct Chunker {
    pending: Vec<u8>,
    chunk_bytes: usize,
    audio: Sender<Vec<u8>>,
}

impl Chunker {
    fn new(chunk_bytes: usize, audio: Sender<Vec<u8>>) -> Self {
        Self {
            pending: Vec::with_capacity(chunk_bytes * 2),
            chunk_bytes,
            audio,
        }
    }

    fn push(&mut self, sample: i16) {
        self.pending.extend_from_slice(&sample.to_le_bytes());
        if self.pending.len() >= self.chunk_bytes {
            let remainder = self.pending.split_off(self.chunk_bytes);
            let chunk = std::mem::replace(&mut self.pending, remainder);
            let _ = self.audio.send(chunk);
        }
    }
}

impl Drop for Chunker {
    fn drop(&mut self) {
        if !self.pending.is_empty() {
            let _ = self.audio.send(std::mem::take(&mut self.pending));
        }
    }
}

fn build_stream<T>(
    device: &Device,
    config: StreamConfig,
    channels: usize,
    mut chunker: Chunker,
) -> Result<Stream>
where
    T: Sample + SizedSample,
    i16: FromSample<T>,
{
    let stream = device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                for frame in data.chunks_exact(channels) {
                    let mono = frame
                        .iter()
                        .map(|&sample| i16::from_sample(sample) as i64)
                        .sum::<i64>()
                        / channels as i64;
                    chunker.push(mono as i16);
                }
            },
            |error| eprintln!("microphone error: {error}"),
            None,
        )
        .map_err(|error| io::Error::other(format!("could not open microphone: {error}")))?;

    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_and_flushes_remainder_on_drop() {
        let (audio_tx, audio_rx) = channel();
        let mut chunker = Chunker::new(4, audio_tx);
        for sample in 0..3 {
            chunker.push(sample);
        }
        assert_eq!(audio_rx.try_recv().unwrap(), [0, 0, 1, 0]);
        assert!(audio_rx.try_recv().is_err());

        drop(chunker);
        assert_eq!(audio_rx.try_recv().unwrap(), [2, 0]);
        assert!(audio_rx.try_recv().is_err());
    }

    const RATE: u32 = 16_000;

    /// 100 ms at a constant level.
    fn chunk(level: i16) -> Vec<u8> {
        level.to_le_bytes().repeat(RATE as usize / 10)
    }

    fn ending(levels: &[i16]) -> Ending {
        let mut ending = Ending::new(RATE);
        for level in levels {
            ending.push(&chunk(*level));
        }
        ending
    }

    #[test]
    fn waits_for_the_last_word() {
        let quiet = ending(&[20, 3_000, 3_000, 20, 20, 20]);
        assert!(!quiet.is_over(Duration::from_millis(200)));
        assert!(quiet.is_over(POST_ROLL));

        let talking = ending(&[20, 3_000, 20, 20, 3_000]);
        assert!(!talking.is_over(POST_ROLL));
        assert!(!talking.is_over(Duration::from_millis(1_100)));
        assert!(talking.is_over(MAX_POST_ROLL));

        // A gap inside a word is not the end of it.
        assert!(!ending(&[20, 3_000, 20, 20]).is_over(Duration::from_millis(500)));
    }

    #[test]
    fn steady_noise_is_not_a_word() {
        assert!(ending(&[800, 5_000, 800, 850, 820]).is_over(POST_ROLL));
    }

    #[test]
    fn keeps_a_word_that_is_still_going_at_the_stop() {
        let (chunk_tx, chunk_rx) = channel();
        let (stop_tx, stop_rx) = channel();
        let (audio_tx, mut audio_rx) = mpsc::unbounded_channel();
        let relay = std::thread::spawn(move || relay(&chunk_rx, &stop_rx, &audio_tx, RATE));

        chunk_tx.send(chunk(20)).unwrap();
        stop_tx.send(()).unwrap();
        // Speech for 500 ms after the stop, longer than the old fixed 300 ms.
        for level in [
            3_000, 3_000, 3_000, 3_000, 3_000, 20, 20, 20, 20, 20, 20, 20,
        ] {
            std::thread::sleep(Duration::from_millis(100));
            if chunk_tx.send(chunk(level)).is_err() {
                break;
            }
        }
        relay.join().unwrap();

        let mut heard = Vec::new();
        while let Ok(chunk) = audio_rx.try_recv() {
            heard.push(i16::from_le_bytes([chunk[0], chunk[1]]));
        }
        assert_eq!(heard, [20, 3_000, 3_000, 3_000, 3_000, 3_000, 20, 20, 20]);
    }

    #[test]
    fn closes_at_once_when_aborted() {
        let (_chunk_tx, chunk_rx) = channel();
        let (stop_tx, stop_rx) = channel();
        let (audio_tx, _audio_rx) = mpsc::unbounded_channel();
        drop(stop_tx);
        let started = Instant::now();
        relay(&chunk_rx, &stop_rx, &audio_tx, RATE);
        assert!(started.elapsed() < POST_ROLL);
    }
}
