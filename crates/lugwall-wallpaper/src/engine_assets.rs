use super::*;

impl Engine {
    /// Prepare decoded source media for assigned stills up to the cache
    /// budget. Returns the number of newly cached entries.
    pub fn preload_all(&self, _threads: usize) -> usize {
        // Decoded full-resolution frames are not cached between requests. A
        // static-only daemon must not retain image buffers after painting, and
        // decoding ahead on speculative assignment entries duplicates memory.
        0
    }

    pub(crate) fn still(&self, path: &str) -> Option<Arc<Decoded>> {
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
        media.image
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
        _monitor: &str,
        _path: &str,
        img: Option<&Arc<Decoded>>,
        w: u32,
        h: u32,
    ) -> Result<Arc<Frame>, RenderError> {
        // Frames are owned by the transition that renders them and released
        // when it finishes. There is no full-resolution frame cache.
        let img =
            img.ok_or_else(|| RenderError::Backend("prepared source image unavailable".into()))?;
        Ok(Arc::new(renderer.cover_fit(img, w, h)?))
    }

    /// Record a shown assignment without decoding or retaining its pixels.
    /// Used by the color engine's fallback/test path; the next non-instant
    /// transition decodes the source lazily when it needs an old frame.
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
        out.presented_palette_path = PathBuf::from(path);
        let snapshot = WallpaperSnapshot {
            path: path.to_string(),
            workspace: Some(workspace.to_string()),
            workspace_id: Some(workspace),
            animated: out.presented_animated,
            palette_path: PathBuf::from(path),
            frame: None,
        };
        out.latest_destination = Some(snapshot.metadata());
        if out.completed_top.is_none() {
            out.completed_top = Some(CompletedLayer {
                sequence_id: 0,
                snapshot: snapshot.metadata(),
                kind: RequestKind::Startup,
            });
        }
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
