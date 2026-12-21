//! Asynchronous media preparation.
//!
//! Decoding still images and extracting posters for GIF/video wallpapers are
//! the expensive, fallible parts of starting a transition. They run in a
//! bounded worker pool so the presentation thread only builds renderer frames
//! and advances animation clocks. Every job carries the identity of the event
//! that created it; completion order does not decide transition order.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::decode::Decoded;
use crate::media;

/// Input for one background preparation job.
#[derive(Debug, Clone)]
pub struct PrepJob {
    pub sequence_id: u64,
    pub output_id: String,
    pub path: String,
    pub poster_dir: PathBuf,
}

/// Media ready to be turned into renderer frames on the presentation thread.
#[derive(Debug, Clone)]
pub struct PreparedMedia {
    /// Decoded still image, or the decoded poster/first frame of an animated
    /// wallpaper. `None` on a metadata-only cache hit where the cover-fitted
    /// frame is already cached and no source pixels need to be retained.
    pub image: Option<Arc<Decoded>>,
    /// Image the color engine should sample (still file or poster path).
    pub palette_path: PathBuf,
    /// True for GIF/video media decoded natively during playback.
    pub animated: bool,
}

/// A single completed preparation result, still tagged with its event identity.
#[derive(Debug, Clone)]
pub struct PrepResult {
    pub sequence_id: u64,
    pub output_id: String,
    pub path: String,
    pub result: Result<PreparedMedia, String>,
    /// When the worker began preparing and when it returned.
    pub prep_started_at: Instant,
    pub prep_finished_at: Instant,
    pub prep_duration: Duration,
}

/// Media preparation implementation; injectable for deterministic tests.
pub trait Preparer: Send + Sync {
    fn prepare(&self, job: &PrepJob) -> Result<PreparedMedia, String>;
}

/// Production preparer: native FFmpeg probe, first frame and poster extraction.
#[derive(Debug, Default)]
pub struct NativePreparer;

impl Preparer for NativePreparer {
    fn prepare(&self, job: &PrepJob) -> Result<PreparedMedia, String> {
        let path = Path::new(&job.path);
        // Still images go through the pure-Rust `image` decoder only. Loading
        // FFmpeg just to probe a JPEG/PNG would map the whole multimedia stack
        // into a static-only daemon and break the static memory budget.
        if !lugwall_core::is_animated_media(path) {
            match crate::decode::load(&job.path) {
                Ok(image) => {
                    return Ok(PreparedMedia {
                        image: Some(image),
                        palette_path: PathBuf::from(&job.path),
                        animated: false,
                    });
                }
                Err(still_error) => {
                    // Rare still formats unsupported by the built-in decoder
                    // may still have a native single-frame fallback.
                    let probe = media::probe(path).map_err(|_| still_error.to_string())?;
                    if probe.animated {
                        let poster = media::write_poster(&job.poster_dir, path, probe.first)?;
                        return Ok(PreparedMedia {
                            image: None,
                            palette_path: poster,
                            animated: true,
                        });
                    }
                    return Ok(PreparedMedia {
                        image: Some(probe.first),
                        palette_path: PathBuf::from(&job.path),
                        animated: false,
                    });
                }
            }
        }
        // A cached poster is all an animated request needs until the playback
        // session starts. Re-decoding the file here for every workspace switch
        // or startup reassert would overlap extra decoders with the live one.
        let poster = media::poster_path(&job.poster_dir, path);
        if poster.is_file() {
            let thumb = crate::player::palette_thumb_path(&job.poster_dir, path);
            return Ok(PreparedMedia {
                image: None,
                palette_path: if thumb.is_file() { thumb } else { poster },
                animated: true,
            });
        }
        let (info, first) = media::first_frame(path)?;
        if info.duration_us > 0 {
            let palette_path = media::write_palette_thumb(&job.poster_dir, path, &first)
                .unwrap_or_else(|_| poster.clone());
            let _poster = media::write_poster(&job.poster_dir, path, first)?;
            // The first frame is consumed by `write_poster`; playback owns the
            // live frame pipeline, so no extra full-resolution frame is held.
            return Ok(PreparedMedia {
                image: None,
                palette_path,
                animated: true,
            });
        }
        let probe = media::probe(path)?;
        if probe.animated {
            let palette_path = media::write_palette_thumb(&job.poster_dir, path, &probe.first)
                .unwrap_or_else(|_| media::poster_path(&job.poster_dir, path));
            let _poster = media::write_poster(&job.poster_dir, path, probe.first)?;
            Ok(PreparedMedia {
                image: None,
                palette_path,
                animated: true,
            })
        } else {
            Ok(PreparedMedia {
                image: Some(probe.first),
                palette_path: PathBuf::from(&job.path),
                animated: false,
            })
        }
    }
}

struct JobQueue {
    jobs: VecDeque<PrepJob>,
    closed: bool,
    cap: usize,
    /// Latest requested sequence per output. Older queued jobs for the same
    /// output are stale under latest-request-wins and are skipped before any
    /// decoding work starts.
    latest: HashMap<String, u64>,
}

type Wake = (Mutex<JobQueue>, Condvar);

/// Bounded worker pool for media preparation.
pub struct PrepService {
    queue: Arc<Wake>,
    results: Mutex<Option<Receiver<PrepResult>>>,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl PrepService {
    pub fn start(
        preparer: Arc<dyn Preparer>,
        worker_count: usize,
        queue_cap: usize,
        on_ready: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let workers = worker_count.clamp(1, 8);
        let queue = Arc::new((
            Mutex::new(JobQueue {
                jobs: VecDeque::with_capacity(queue_cap.max(1)),
                closed: false,
                cap: queue_cap.max(1),
                latest: HashMap::new(),
            }),
            Condvar::new(),
        ));
        let (result_tx, result_rx) = mpsc::sync_channel::<PrepResult>(32);
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let queue = Arc::clone(&queue);
            let result_tx = result_tx.clone();
            let preparer = Arc::clone(&preparer);
            let on_ready = on_ready.clone();
            handles.push(std::thread::spawn(move || loop {
                let job = {
                    let (lock, cvar) = &*queue;
                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    loop {
                        if guard.closed {
                            break None;
                        }
                        if let Some(job) = guard.jobs.pop_front() {
                            if guard.latest.get(&job.output_id).copied() == Some(job.sequence_id) {
                                break Some(job);
                            }
                            // Superseded while queued: skip decoding entirely.
                            continue;
                        }
                        guard = match cvar.wait(guard) {
                            Ok(g) => g,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                    }
                };
                let Some(job) = job else {
                    break;
                };
                let prep_started_at = Instant::now();
                let result = preparer.prepare(&job);
                let prep_finished_at = Instant::now();
                let prep_duration = prep_finished_at.saturating_duration_since(prep_started_at);
                // Shutdown clears queued jobs and drops the receiver; a result
                // superseded while decoding is dropped instead of published.
                let stale_or_closed = queue
                    .0
                    .lock()
                    .map(|g| {
                        g.closed || g.latest.get(&job.output_id).copied() != Some(job.sequence_id)
                    })
                    .unwrap_or(true);
                if stale_or_closed {
                    if queue.0.lock().map(|g| g.closed).unwrap_or(true) {
                        break;
                    }
                    continue;
                }
                let prepared = PrepResult {
                    sequence_id: job.sequence_id,
                    output_id: job.output_id,
                    path: job.path,
                    result,
                    prep_started_at,
                    prep_finished_at,
                    prep_duration,
                };
                if result_tx.send(prepared).is_err() {
                    break;
                }
                if let Some(cb) = &on_ready {
                    cb();
                }
            }));
        }
        drop(result_tx);
        Self {
            queue,
            results: Mutex::new(Some(result_rx)),
            workers: Mutex::new(handles),
        }
    }

    /// Queue one preparation job without blocking. A full queue is explicit
    /// backpressure for the caller, never a hidden sleep on the paint thread.
    pub fn submit(&self, job: PrepJob) -> Result<(), String> {
        let (lock, cvar) = &*self.queue;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.closed {
            return Err("preparation service is shut down".into());
        }
        // Latest request wins per output: drop queued stale work for this
        // output before reserving a slot for the new request.
        guard
            .jobs
            .retain(|queued| queued.output_id != job.output_id);
        if guard.jobs.len() >= guard.cap {
            return Err("preparation queue is full".into());
        }
        guard.latest.insert(job.output_id.clone(), job.sequence_id);
        guard.jobs.push_back(job);
        cvar.notify_one();
        Ok(())
    }

    /// Take one completed result if available.
    pub fn try_recv(&self) -> Option<PrepResult> {
        let guard = match self.results.lock() {
            Ok(rx) => rx,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.as_ref()?.try_recv().ok()
    }

    pub fn shutdown(&mut self) {
        {
            let (lock, cvar) = &*self.queue;
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.closed = true;
            guard.jobs.clear();
            guard.latest.clear();
            cvar.notify_all();
        }
        // Drop the result receiver so a worker blocked on the bounded result
        // channel wakes with an error instead of deadlocking join.
        if let Ok(mut guard) = self.results.lock() {
            let _ = guard.take();
        }
        let workers = {
            let mut guard = match self.workers.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            std::mem::take(&mut *guard)
        };
        for handle in workers {
            let _ = handle.join();
        }
    }
}

impl Drop for PrepService {
    fn drop(&mut self) {
        // Wake every worker and reap them; never leave detached threads behind.
        self.shutdown();
    }
}
