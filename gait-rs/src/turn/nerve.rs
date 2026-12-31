//! The Nerve — the brain↔spine IPC channel.
//!
//! Wire format: `[version: u8][len: u32 BE][Signal proto bytes]`.
//! One `Signal` per frame; signals carry a `corr_id` for multiplexing parallel
//! `fire()` calls. The reader task demuxes by `corr_id` into per-call oneshots
//! so concurrent calls don't race the read stream.
#![allow(dead_code)] // Phase 3 seam: used by RelaySynapse + spine (Task 5 / Task 4a)

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::Context;
use prost::Message;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{oneshot, Mutex};

use gait_proto::gait::sandbox::v1::Signal;

/// Version byte prefix on every frame — cheap wire versioning.
const NERVE_VERSION: u8 = 1;

/// Defensive ceiling for a single IPC frame. Tool output is bounded before it
/// reaches the Nerve, but keep malformed lengths from allocating without limit.
const MAX_NERVE_FRAME_BYTES: usize = 256 * 1024 * 1024;

/// Write one `Signal` as a length-prefixed binary protobuf frame and flush it:
/// the writer may be buffered, and the peer waits for the whole frame.
///
/// Format: `[NERVE_VERSION: u8][len: u32 BE][Signal bytes]`.
pub async fn write_signal<W: AsyncWriteExt + Unpin>(
    w: &mut W,
    signal: &Signal,
) -> anyhow::Result<()> {
    let bytes = signal.encode_to_vec();
    let len = bytes.len() as u32;
    w.write_u8(NERVE_VERSION).await.context("write version")?;
    w.write_u32(len).await.context("write len")?;
    w.write_all(&bytes).await.context("write signal bytes")?;
    w.flush().await.context("flush nerve")?;
    Ok(())
}

/// Read one `Signal` frame.
pub async fn read_signal<R: AsyncReadExt + Unpin>(r: &mut R) -> anyhow::Result<Signal> {
    let version = r.read_u8().await.context("read version")?;
    if version != NERVE_VERSION {
        anyhow::bail!("nerve: unsupported version {version} (expected {NERVE_VERSION})");
    }
    let len = r.read_u32().await.context("read len")? as usize;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await.context("read signal bytes")?;
    Signal::decode(buf.as_slice()).context("decode Signal")
}

/// Cancellation-safe framed reader for call sites that put a watchdog timeout
/// around reads.
///
/// `AsyncReadExt::read_exact` is not cancellation-safe: dropping it after it
/// consumed only part of a frame loses the framing boundary. This reader keeps
/// every completed `read` in an owned buffer, so a later `read_signal` call can
/// resume the same frame after a timeout.
pub struct NerveReader<R> {
    inner: R,
    buffer: Vec<u8>,
}

impl<R> NerveReader<R>
where
    R: tokio::io::AsyncRead + Unpin,
{
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buffer: Vec::new(),
        }
    }

    pub async fn read_signal(&mut self) -> anyhow::Result<Signal> {
        loop {
            if let Some(signal) = self.try_decode()? {
                return Ok(signal);
            }

            let mut chunk = [0u8; 16 * 1024];
            let read = self
                .inner
                .read(&mut chunk)
                .await
                .context("read signal bytes")?;
            if read == 0 {
                if self.buffer.is_empty() {
                    anyhow::bail!("read version: early eof");
                }
                anyhow::bail!(
                    "read signal bytes: early eof with {} buffered bytes",
                    self.buffer.len()
                );
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    fn try_decode(&mut self) -> anyhow::Result<Option<Signal>> {
        let Some(&version) = self.buffer.first() else {
            return Ok(None);
        };
        if version != NERVE_VERSION {
            anyhow::bail!("nerve: unsupported version {version} (expected {NERVE_VERSION})");
        }
        if self.buffer.len() < 5 {
            return Ok(None);
        }

        let len = u32::from_be_bytes([
            self.buffer[1],
            self.buffer[2],
            self.buffer[3],
            self.buffer[4],
        ]) as usize;
        if len > MAX_NERVE_FRAME_BYTES {
            anyhow::bail!("nerve: frame length {len} exceeds limit {MAX_NERVE_FRAME_BYTES}");
        }
        let frame_len = 5 + len;
        if self.buffer.len() < frame_len {
            return Ok(None);
        }

        let signal = Signal::decode(&self.buffer[5..frame_len]).context("decode Signal")?;
        self.buffer.drain(..frame_len);
        Ok(Some(signal))
    }
}

// ── Demux reader ─────────────────────────────────────────────────────────────

/// Per-call pending map: corr_id → waiter.
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Signal>>>>;

/// The write half of the Nerve, guarded by a mutex so multiple `fire()` calls can
/// write concurrently without interleaving bytes.
#[derive(Clone)]
pub struct NerveWriter {
    inner: Arc<Mutex<Box<dyn tokio::io::AsyncWrite + Send + Unpin>>>,
    next_corr_id: Arc<AtomicU64>,
    pending: Pending,
    /// Asks the task that writes queued events to empty its queue. Set once by
    /// `attach_flush`; writers that never set it (tests) skip the wait.
    flush: Arc<OnceLock<Arc<FlushRequests>>>,
}

/// Requests that the task writing queued events empty its queue first. The
/// requests wait here, not in a channel: the task wakes through `notify`.
pub struct FlushRequests {
    state: std::sync::Mutex<FlushState>,
    notify: tokio::sync::Notify,
}

struct FlushState {
    /// Answers of the requests the task has not answered yet.
    pending: Vec<oneshot::Sender<()>>,
    /// False once the writing task has ended; no request waits after that.
    open: bool,
}

impl FlushRequests {
    pub fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(FlushState {
                pending: Vec::new(),
                open: true,
            }),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FlushState> {
        // The state is plain data; a panic while it was held cannot leave it broken.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Queue a request. Returns the receiver that fires once the writing task has
    /// written every event queued before it, or `None` if that task has ended.
    fn request(&self) -> Option<oneshot::Receiver<()>> {
        let (answer, answered) = oneshot::channel();
        {
            let mut state = self.lock();
            if !state.open {
                return None;
            }
            state.pending.push(answer);
        }
        self.notify.notify_one();
        Some(answered)
    }

    /// Wait until at least one request is queued, then take all of them.
    pub async fn next_batch(&self) -> Vec<oneshot::Sender<()>> {
        loop {
            {
                let mut state = self.lock();
                if !state.pending.is_empty() {
                    return std::mem::take(&mut state.pending);
                }
            }
            self.notify.notified().await;
        }
    }

    /// Mark the writing task as ended. Requests still queued are dropped, which
    /// releases their requesters: the task wrote every event before it ended.
    fn close(&self) {
        let mut state = self.lock();
        state.open = false;
        state.pending.clear();
    }

    /// A guard that closes these requests when dropped, however the task ends.
    pub fn closer(self: &Arc<Self>) -> FlushCloser {
        FlushCloser(self.clone())
    }
}

/// Closes [`FlushRequests`] when dropped.
pub struct FlushCloser(Arc<FlushRequests>);

impl Drop for FlushCloser {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl NerveWriter {
    /// Allocate the next correlation ID.
    pub fn alloc_corr_id(&self) -> u64 {
        self.next_corr_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Install the requests of the task that writes queued events. Each request
    /// is answered once that task has written every event queued before it.
    pub fn attach_flush(&self, flush: Arc<FlushRequests>) {
        if self.flush.set(flush).is_err() {
            panic!("nerve: an event flush is already attached");
        }
    }

    /// Register a oneshot that will receive the `Feedback` (or `Append` ack) for
    /// the given `corr_id`, then write `signal` to the pipe. Events queued before
    /// this call are written to the pipe first.
    pub async fn send_and_register(
        &self,
        signal: &Signal,
    ) -> anyhow::Result<oneshot::Receiver<Signal>> {
        let (tx, rx) = oneshot::channel();
        {
            let mut p = self.pending.lock().await;
            p.insert(signal.corr_id, tx);
        }
        self.await_queued_events().await;
        self.send_one_way(signal).await?;
        Ok(rx)
    }

    /// Wait until the event-writing task has written every event queued so far.
    /// If that task has already ended, it wrote them all before it ended.
    async fn await_queued_events(&self) {
        let Some(flush) = self.flush.get() else {
            return;
        };
        let Some(answered) = flush.request() else {
            return;
        };
        if answered.await.is_err() {
            // The task ended before answering, after writing its whole queue.
        }
    }

    /// Write a one-way signal that does NOT expect a reply (e.g. `Append`).
    pub async fn send_one_way(&self, signal: &Signal) -> anyhow::Result<()> {
        let mut w = self.inner.clone().lock_owned().await;
        let signal = signal.clone();
        // A task of its own: a caller dropped mid-send must not leave half a
        // frame on the pipe. Dropped while waiting for the lock, it sends nothing.
        let write = async move { write_signal(&mut *w, &signal).await };
        tokio::spawn(crate::trace::in_current_span(write))
            .await
            .context("nerve writer task")?
    }
}

/// Spawn the Nerve reader task: reads `Signal`s from `read_half`, dispatches each to
/// the matching `oneshot::Sender` registered by the writer. Returns a `NerveWriter`
/// bound to `write_half` + the shared pending map.
///
/// The reader task exits when the read half closes (spine exited / pipe broken).
/// Callers can `await` the `JoinHandle` to detect that; for a single-turn brain the
/// handle is simply dropped.
pub fn start_nerve<R, W>(read_half: R, write_half: W) -> (NerveWriter, tokio::task::JoinHandle<()>)
where
    R: tokio::io::AsyncRead + Send + Unpin + 'static,
    W: tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let writer = NerveWriter {
        inner: Arc::new(Mutex::new(Box::new(write_half))),
        next_corr_id: Arc::new(AtomicU64::new(1)),
        pending: pending.clone(),
        flush: Arc::new(OnceLock::new()),
    };

    let handle = tokio::spawn(async move {
        let mut r = read_half;
        while let Ok(sig) = read_signal(&mut r).await {
            let sender = {
                let mut p = pending.lock().await;
                p.remove(&sig.corr_id)
            };
            if let Some(tx) = sender {
                let _ = tx.send(sig);
            }
            // Unknown corr_id: silently drop (e.g. one-way Append acks from spine).
        }
        // EOF or pipe broken — reader exits cleanly.
    });

    (writer, handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gait_proto::gait::sandbox::v1::{signal, Impulse};

    /// Verify that two signals with different `corr_id`s survive a round-trip
    /// through `write_signal` / `read_signal` over a `tokio::io::duplex` pipe.
    #[tokio::test]
    async fn round_trip_two_signals() {
        let (mut client, mut server) = tokio::io::duplex(4096);

        let impulse1 = Signal {
            corr_id: 42,
            body: Some(signal::Body::Impulse(Impulse {
                tool: "read".into(),
                ..Default::default()
            })),
        };
        let impulse2 = Signal {
            corr_id: 99,
            body: Some(signal::Body::Impulse(Impulse {
                tool: "write".into(),
                ..Default::default()
            })),
        };

        write_signal(&mut client, &impulse1).await.unwrap();
        write_signal(&mut client, &impulse2).await.unwrap();

        let r1 = read_signal(&mut server).await.unwrap();
        let r2 = read_signal(&mut server).await.unwrap();

        assert_eq!(r1.corr_id, 42);
        assert_eq!(r2.corr_id, 99);
        match r1.body.unwrap() {
            signal::Body::Impulse(i) => assert_eq!(i.tool, "read"),
            _ => panic!("wrong body"),
        }
        match r2.body.unwrap() {
            signal::Body::Impulse(i) => assert_eq!(i.tool, "write"),
            _ => panic!("wrong body"),
        }
    }

    #[tokio::test]
    async fn framed_reader_resumes_partial_frame_after_timeout() {
        let (mut writer, reader) = tokio::io::duplex(4096);
        let expected = Signal {
            corr_id: 42,
            body: Some(signal::Body::Impulse(Impulse {
                tool: "x".repeat(1024),
                ..Default::default()
            })),
        };
        let payload = expected.encode_to_vec();
        let mut frame = Vec::with_capacity(5 + payload.len());
        frame.push(NERVE_VERSION);
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&payload);

        tokio::spawn(async move {
            writer.write_all(&frame[..2]).await.unwrap();
            writer.flush().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            writer.write_all(&frame[2..]).await.unwrap();
            writer.flush().await.unwrap();
        });

        let mut reader = NerveReader::new(reader);
        let timed_out =
            tokio::time::timeout(std::time::Duration::from_millis(10), reader.read_signal()).await;
        assert!(timed_out.is_err(), "first partial read should time out");

        let resumed =
            tokio::time::timeout(std::time::Duration::from_millis(100), reader.read_signal())
                .await
                .expect("resumed read should finish")
                .expect("frame should decode");
        assert_eq!(resumed, expected);
    }

    /// The brain writes to a buffered stdout: a request must reach the spine
    /// without waiting for a later write to push it out.
    #[tokio::test]
    async fn a_registered_request_leaves_a_buffered_writer_at_once() {
        let (brain_read, _spine_write) = tokio::io::duplex(4096);
        let (mut spine_read, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = start_nerve(brain_read, tokio::io::BufWriter::new(brain_write));

        let request = Signal {
            corr_id: writer.alloc_corr_id(),
            body: Some(signal::Body::Impulse(Impulse {
                tool: "read".into(),
                ..Default::default()
            })),
        };
        let _reply = writer.send_and_register(&request).await.unwrap();

        let received = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            read_signal(&mut spine_read),
        )
        .await
        .expect("the request stayed in the writer's buffer")
        .unwrap();
        assert_eq!(received, request);
    }

    /// A call dropped while its frame is half written (a failed sibling in
    /// `Promise.all`, a script timeout) must not corrupt the pipe.
    #[tokio::test]
    async fn a_send_cancelled_mid_frame_does_not_break_the_next_one() {
        let (brain_read, _spine_write) = tokio::io::duplex(4096);
        // Room for part of a frame only: the first send blocks inside it.
        let (mut spine_read, brain_write) = tokio::io::duplex(4);
        let (writer, _handle) = start_nerve(brain_read, brain_write);
        let request = |tool: String| Signal {
            corr_id: writer.alloc_corr_id(),
            body: Some(signal::Body::Impulse(Impulse {
                tool,
                ..Default::default()
            })),
        };
        let first = request("x".repeat(64));
        let second = request("read".into());

        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            writer.send_and_register(&first),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "the first send should still be mid-frame"
        );

        let received = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            let (sent, frames) = tokio::join!(writer.send_and_register(&second), async {
                let a = read_signal(&mut spine_read).await?;
                let b = read_signal(&mut spine_read).await?;
                anyhow::Ok((a, b))
            });
            sent.unwrap();
            frames
        })
        .await
        .expect("the next call never arrived")
        .expect("the pipe is corrupt");
        assert_eq!(received, (first, second));
    }

    /// Verify that two responses arriving OUT of order are correctly demuxed by
    /// the reader task via `start_nerve` + `NerveWriter::send_and_register`.
    #[tokio::test]
    async fn out_of_order_demux() {
        use gait_proto::gait::sandbox::v1::Feedback;

        // brain side (client) ↔ spine side (server).
        let (brain_read, spine_write) = tokio::io::duplex(4096);
        let (spine_read, brain_write) = tokio::io::duplex(4096);

        // Start nerve on the brain side.
        let (writer, _handle) = start_nerve(brain_read, brain_write);

        // Send two requests from the brain (corr_id 1 and 2).
        let corr1 = writer.alloc_corr_id();
        let corr2 = writer.alloc_corr_id();

        let sig1 = Signal {
            corr_id: corr1,
            body: Some(signal::Body::Impulse(Impulse {
                tool: "read".into(),
                ..Default::default()
            })),
        };
        let sig2 = Signal {
            corr_id: corr2,
            body: Some(signal::Body::Impulse(Impulse {
                tool: "write".into(),
                ..Default::default()
            })),
        };

        let rx1 = writer.send_and_register(&sig1).await.unwrap();
        let rx2 = writer.send_and_register(&sig2).await.unwrap();

        // Spine echoes responses back in REVERSE order (2, then 1).
        let mut spine_r = spine_read;
        let mut spine_w = spine_write;
        let _s1 = read_signal(&mut spine_r).await.unwrap();
        let _s2 = read_signal(&mut spine_r).await.unwrap();

        let resp2 = Signal {
            corr_id: corr2,
            body: Some(signal::Body::Feedback(Feedback {
                result: None,
                events: vec![],
                final_content: None,
                whitelist_match_items: vec![],
                sandbox_denied: None,
                is_error: None,
            })),
        };
        let resp1 = Signal {
            corr_id: corr1,
            body: Some(signal::Body::Feedback(Feedback {
                result: None,
                events: vec![],
                final_content: None,
                whitelist_match_items: vec![],
                sandbox_denied: None,
                is_error: None,
            })),
        };
        write_signal(&mut spine_w, &resp2).await.unwrap();
        write_signal(&mut spine_w, &resp1).await.unwrap();

        // Brain side receives both regardless of order.
        let got1 = rx1.await.unwrap();
        let got2 = rx2.await.unwrap();
        assert_eq!(got1.corr_id, corr1);
        assert_eq!(got2.corr_id, corr2);
    }
}
