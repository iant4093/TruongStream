//! The newest JPEG for the local MJPEG feed, and the helper that encodes full-size 4K
//! frames on spare cores where the platform has no fast hardware JPEG encoder (Windows).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};

use parking_lot::{Mutex, RwLock};
use tracing::warn;
use truongstream_core::lut::encode_rgb_jpeg;

/// Newest JPEG for the MJPEG feed. Every frame gets a generation number in the order the
/// camera produced it, so a 4K frame that finishes encoding late never replaces a newer one.
pub struct JpegOutput {
    next_gen: AtomicU64,
    latest: RwLock<(u64, Arc<Vec<u8>>)>,
    notify: tokio::sync::watch::Sender<u64>,
}

impl Default for JpegOutput {
    fn default() -> Self {
        let (notify, _) = tokio::sync::watch::channel(0u64);
        Self {
            next_gen: AtomicU64::new(0),
            latest: RwLock::new((0, Arc::new(Vec::new()))),
            notify,
        }
    }
}

impl JpegOutput {
    /// Reserves the generation for the frame being processed now.
    pub fn next_gen(&self) -> u64 {
        self.next_gen.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Makes `jpeg` the feed's current picture unless a newer frame is already out.
    pub fn publish(&self, gen: u64, jpeg: Arc<Vec<u8>>) {
        if jpeg.is_empty() {
            return;
        }
        {
            let mut latest = self.latest.write();
            if gen <= latest.0 {
                return;
            }
            *latest = (gen, jpeg);
        }
        self.notify.send_replace(gen);
    }

    /// Empties the feed (camera stopped); encodes still in flight are dropped.
    pub fn clear(&self) {
        let gen = self.next_gen();
        *self.latest.write() = (gen, Arc::new(Vec::new()));
    }

    pub fn latest(&self) -> Arc<Vec<u8>> {
        Arc::clone(&self.latest.read().1)
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.notify.subscribe()
    }
}

struct FullFrameJob {
    gen: u64,
    rgb: Vec<u8>,
    width: u32,
    height: u32,
}

/// Encodes full-size frames for the MJPEG feed on a few worker threads, so a 4K frame
/// that takes ~100 ms to encode on the CPU neither holds up the next frame nor caps the
/// feed at the speed of one core. A frame is skipped when every worker is busy, which
/// keeps memory flat and the feed showing the newest picture.
pub struct FullFrameEncoder {
    output: Arc<JpegOutput>,
    sender: OnceLock<Option<SyncSender<FullFrameJob>>>,
}

impl FullFrameEncoder {
    pub fn new(output: Arc<JpegOutput>) -> Self {
        Self {
            output,
            sender: OnceLock::new(),
        }
    }

    /// Hands a frame to an idle worker. Returns false when all workers were busy.
    pub fn submit(&self, gen: u64, rgb: Vec<u8>, width: u32, height: u32) -> bool {
        let Some(sender) = self.sender.get_or_init(|| self.start_workers()) else {
            return false;
        };
        match sender.try_send(FullFrameJob {
            gen,
            rgb,
            width,
            height,
        }) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        }
    }

    fn start_workers(&self) -> Option<SyncSender<FullFrameJob>> {
        // Leave a core for the camera and GPU work, and stop at three: more only adds
        // latency and memory, since 4K sources top out at 30 fps.
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        let workers = cores.saturating_sub(2).clamp(1, 3);
        // A zero-size channel only hands a job to a worker that is waiting for one.
        let (tx, rx) = sync_channel::<FullFrameJob>(0);
        let rx = Arc::new(Mutex::new(rx));
        let mut started = 0;
        for idx in 0..workers {
            let rx = Arc::clone(&rx);
            let output = Arc::clone(&self.output);
            let spawned = std::thread::Builder::new()
                .name(format!("truongstream-4k-jpeg-{idx}"))
                .spawn(move || encode_loop(&rx, &output));
            match spawned {
                Ok(_) => started += 1,
                Err(err) => warn!(error = %err, "could not start a 4K JPEG encoder thread"),
            }
        }
        (started > 0).then_some(tx)
    }
}

fn encode_loop(rx: &Mutex<Receiver<FullFrameJob>>, output: &JpegOutput) {
    loop {
        let job = {
            let guard = rx.lock();
            match guard.recv() {
                Ok(job) => job,
                Err(_) => return,
            }
        };
        if let Ok(jpeg) = encode_rgb_jpeg(&job.rgb, job.width, job.height, 0) {
            output.publish(job.gen, Arc::new(jpeg));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn older_frames_never_replace_newer_ones() {
        let out = JpegOutput::default();
        let first = out.next_gen();
        let second = out.next_gen();
        out.publish(second, Arc::new(vec![2]));
        out.publish(first, Arc::new(vec![1]));
        assert_eq!(*out.latest(), vec![2]);

        out.clear();
        assert!(out.latest().is_empty());
        out.publish(second, Arc::new(vec![2]));
        assert!(
            out.latest().is_empty(),
            "a late encode must not refill a stopped feed"
        );
    }

    #[test]
    fn full_frames_are_encoded_off_the_calling_thread() {
        let out = Arc::new(JpegOutput::default());
        let encoder = FullFrameEncoder::new(Arc::clone(&out));
        let (w, h) = (64u32, 32u32);
        let rgb = vec![90u8; (w * h * 3) as usize];

        let deadline = Instant::now() + Duration::from_secs(5);
        let gen = out.next_gen();
        while !encoder.submit(gen, rgb.clone(), w, h) {
            assert!(Instant::now() < deadline, "no encoder worker became free");
            std::thread::sleep(Duration::from_millis(5));
        }
        while out.latest().is_empty() {
            assert!(Instant::now() < deadline, "the frame was never encoded");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(out.latest().starts_with(&[0xFF, 0xD8]));
    }
}
