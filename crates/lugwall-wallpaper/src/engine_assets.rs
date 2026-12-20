use super::*;

impl Engine {
    /// Prepare decoded source media for assigned stills up to the cache
    /// budget. Returns the number of newly cached entries.
    pub fn preload_all(&self, threads: usize) -> usize {
        let mut paths: Vec<String> = {
            let a = locks::lock(&self.assignments);
            let mut out = Vec::new();
            for mon in a.monitors() {
                for (_, path) in a.workspaces_for(&mon) {
                    // Avoid probing every assignment sequentially on the
                    // caller thread; known animated extensions are skipped and
                    // the preparer still probes the actual requests.
                    if !lugwall_core::is_animated_media(Path::new(&path)) {
                        out.push(path);
                    }
                }
            }
            out
        };
        let workers = if threads == 0 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        } else {
            threads
        }
        .max(1);
        let mut seen = std::collections::HashSet::new();
        paths.retain(|p| seen.insert(p.clone()));
        paths.truncate(PRELOAD_WARM_CAP);
        if paths.is_empty() {
            return 0;
        }
        // Keep the number of concurrent full-frame decode transients bounded.
        let workers = workers.min(paths.len()).min(2);
        let queue = Mutex::new(paths.into_iter());
        let done = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    let next = locks::lock(&queue).next();
                    let Some(path) = next else { break };
                    let job = PrepJob {
                        sequence_id: 0,
                        output_id: String::new(),
                        path: path.clone(),
                        poster_dir: self.poster_dir.clone(),
                    };
                    if let Ok(media) = self.preparer.prepare(&job) {
                        let bytes = prepared_bytes(&media);
                        locks::write(&self.preloaded).insert(FrameKey::cache(&path), media, bytes);
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        done.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn preloaded_count(&self) -> usize {
        locks::read(&self.preloaded).len()
    }

    pub(crate) fn still(&self, path: &str) -> Option<Arc<Decoded>> {
        let key = FrameKey::cache(path);
        if let Some(media) = locks::read(&self.preloaded).get(&key) {
            return media.image;
        }
        let job = PrepJob {
            sequence_id: 0,
            output_id: String::new(),
            path: path.to_string(),
            poster_dir: self.poster_dir.clone(),
        };
        let media = self.preparer.prepare(&job).ok()?;
        if media.animated {
            return None;
        }
        let image = media.image.clone()?;
        let bytes = prepared_bytes(&media);
        locks::write(&self.preloaded).insert(key, media, bytes);
        Some(image)
    }

    /// Validate a wallpaper path without decoding all pixels.
    pub fn validate_wallpaper(&self, path: &str) -> Result<(), EngineError> {
        let file = std::fs::File::open(path).map_err(|source| {
            EngineError::Decode(decode::DecodeError::Read {
                path: path.to_string(),
                source,
            })
        })?;
        let meta = file.metadata().map_err(|source| {
            EngineError::Decode(decode::DecodeError::Read {
                path: path.to_string(),
                source,
            })
        })?;
        if !meta.is_file() {
            return Err(EngineError::Decode(decode::DecodeError::Decode {
                path: path.to_string(),
                detail: "not a regular file".into(),
            }));
        }
        if is_animated(path) {
            if !self.player.available() {
                return Err(EngineError::Player(player::PlayerError::Missing));
            }
            return Ok(());
        }
        match decode::validate(path) {
            Ok(()) => Ok(()),
            // A static frame decoded by FFmpeg is valid even when the image
            // crate lacks that still format. Only this rare fallback pays for
            // a full probe frame.
            Err(err) => match media::probe(Path::new(path)) {
                Ok(probe) if !probe.animated => Ok(()),
                Ok(_) if !self.player.available() => {
                    Err(EngineError::Player(player::PlayerError::Missing))
                }
                Ok(_) => Ok(()),
                Err(_) => Err(err.into()),
            },
        }
    }

    pub(crate) fn frame_for(
        &self,
        renderer: &Arc<dyn FrameRenderer>,
        monitor: &str,
        path: &str,
        img: Option<&Arc<Decoded>>,
        w: u32,
        h: u32,
    ) -> Result<Arc<Frame>, RenderError> {
        let key = FrameKey::new(monitor, path, w, h);
        if let Some(frame) = locks::lock(&self.frame_cache).get(&key) {
            return Ok(frame);
        }
        let img = img.ok_or_else(|| {
            RenderError::Backend("prepared source image unavailable for cache miss".into())
        })?;
        let frame = Arc::new(renderer.cover_fit(img, w, h)?);
        let bytes = frame_bytes(&frame);
        locks::lock(&self.frame_cache).insert(key, Arc::clone(&frame), bytes);
        Ok(frame)
    }

    /// Frame for the color engine's fallback/test path without going through
    /// the async request queue.
    pub fn seed_shown(&self, monitor: &str, workspace: i32, path: &str) {
        let handle = self.output_handle(monitor);
        let mut out = locks::lock(&handle);
        out.last_activated_workspace = Some(workspace.to_string());
        out.last_activated_workspace_id = Some(workspace);
        out.last_activated_path = Some(path.to_string());
        out.requested_workspace = Some(workspace.to_string());
        out.incomplete = false;
        out.presented_path = Some(path.to_string());
        out.presented_workspace = Some(workspace.to_string());
        out.presented_workspace_id = Some(workspace);
        out.presented_sequence = Some(0);
        out.presented_animated = is_animated(path);
        drop(out);
        if !is_animated(path) {
            if let Some(img) = self.still(path) {
                let (w, h) = self.output_size(monitor).unwrap_or((img.width, img.height));
                let renderer = self.renderer();
                if let Ok(frame) = self.frame_for(&renderer, monitor, path, Some(&img), w, h) {
                    let mut out = locks::lock(&handle);
                    out.presented_frame = Some(Arc::clone(&frame));
                    out.presented_palette_path = PathBuf::from(path);
                    let snapshot = WallpaperSnapshot {
                        path: path.to_string(),
                        workspace: Some(workspace.to_string()),
                        workspace_id: Some(workspace),
                        animated: false,
                        palette_path: PathBuf::from(path),
                        frame,
                    };
                    out.latest_destination = Some(snapshot.clone());
                    if out.completed_top.is_none() {
                        out.completed_top = Some(CompletedLayer {
                            sequence_id: 0,
                            snapshot,
                            kind: RequestKind::Startup,
                        });
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn frame_cache_len(&self) -> usize {
        locks::lock(&self.frame_cache).len()
    }

    /// Check whether the latest target for `(monitor, workspace)` is already
    /// pending, active or completed. Used by the watcher to suppress duplicate
    /// composer event bursts without cancelling anything.
    pub fn shows(&self, monitor: &str, workspace: i32) -> bool {
        let ws = workspace.to_string();
        let Some(path) = self.get(monitor, &ws) else {
            return false;
        };
        let Some(handle) = self.get_output_handle(monitor) else {
            return false;
        };
        let out = locks::lock(&handle);
        if out.requested_workspace.as_deref() != Some(ws.as_str()) {
            return false;
        }
        let latest_pending = out.pending.values().last().map(|p| &p.request);
        if let Some(req) = latest_pending {
            return req.workspace.as_deref() == Some(ws.as_str()) && req.path == path;
        }
        let latest_active = out.active.iter().max_by_key(|t| t.sequence_id);
        if let Some(t) = latest_active {
            return t.destination.workspace.as_deref() == Some(ws.as_str())
                && t.destination.path == path;
        }
        out.presented_workspace.as_deref() == Some(ws.as_str())
            && out.presented_path.as_deref() == Some(path.as_str())
    }
}
