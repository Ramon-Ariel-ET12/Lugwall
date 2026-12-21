use super::*;

impl Pipeline {
    /// Force the light or dark variant, or return to automatic (`auto`).
    ///
    /// An explicit choice is persisted in the state file and takes precedence
    /// over `[theme] variant_mode` until `theme set auto`, a restart included.
    /// The palette is regenerated and published before anything is persisted, so
    /// a failed publish cannot leave the state claiming a variant that was never
    /// written.
    pub fn set_variant(&self, variant: &str) -> Result<bool, String> {
        let forced = match variant {
            "light" => Some(RequestedMode::Light),
            "dark" => Some(RequestedMode::Dark),
            "auto" => None,
            other => {
                return Err(format!(
                    "variant must be light, dark or auto (got '{other}')"
                ))
            }
        };
        let _publish = lugwall_wallpaper::locks::lock(&self.inner.publish_lock);
        let config = self.inner.config_snapshot();
        let last = self
            .last_palette()
            .ok_or_else(|| "no palette yet; set a wallpaper first".to_string())?;
        let palette = if let Some(mode) = forced {
            // Switching between the already-computed dark/light schemes does
            // not need to re-read the source image.
            let mut p = last.clone();
            p.active_mode = match mode {
                RequestedMode::Light => lugwall_colors::Mode::Light,
                _ => lugwall_colors::Mode::Dark,
            };
            p.from_cache = true;
            p
        } else {
            app::generate(
                &config,
                last.origin.source(),
                app::variant_mode(&config),
                Some(true),
            )
            .map_err(|e| e.to_string())?
        };
        let published = app::publish(&config, &palette);
        if !published.all_ok() {
            return Err(format!(
                "cannot publish the new variant: {}",
                published.failure_summary()
            ));
        }
        let resolved = palette.active_mode.as_str().to_string();
        AppliedState::update(&self.inner.state_path, |state| {
            state.variant_override = forced.map(|_| variant.to_string());
            state.variant = resolved.clone();
        })
        .map_err(|e| format!("cannot persist the variant choice: {e}"))?;
        *lugwall_wallpaper::locks::lock(&self.inner.variant_override) =
            forced.map(|_| variant.to_string());
        *lugwall_wallpaper::locks::lock(&self.inner.last_palette) = Some(palette);
        Ok(true)
    }

    /// The live configuration (a snapshot for the caller).
    pub fn config(&self) -> Config {
        self.inner.config_snapshot()
    }

    /// Re-render the templates from the last palette (used by `daemon.reload`:
    /// a template edit must take effect without waiting for the next wallpaper
    /// change). Returns `None` when no palette has been published yet.
    pub fn republish(&self) -> Option<lugwall_colors::Applied> {
        let _publish = lugwall_wallpaper::locks::lock(&self.inner.publish_lock);
        let palette = self.last_palette()?;
        let config = self.inner.config_snapshot();
        Some(app::render(&config, &palette))
    }

    /// Apply a reloaded configuration, regenerating the palette when palette
    /// or variant settings changed, then republish JSON and templates.
    pub fn reload_config(&self, config: &Config) -> Result<Option<app::Published>, String> {
        let _publish = lugwall_wallpaper::locks::lock(&self.inner.publish_lock);
        let old = self.inner.config_snapshot();
        self.reconfigure(config);
        let Some(last) = self.last_palette() else {
            return Ok(None);
        };
        let palette_changed = old.palette.scheme != config.palette.scheme
            || old.palette.contrast != config.palette.contrast
            || old.theme.variant_mode != config.theme.variant_mode;
        let palette = if palette_changed {
            match app::generate(
                config,
                last.origin.source(),
                self.inner.requested_mode(config),
                Some(true),
            ) {
                Ok(palette) => palette,
                Err(e) => {
                    self.reconfigure(&old);
                    return Err(e.to_string());
                }
            }
        } else {
            last
        };
        let published = app::publish(config, &palette);
        if !published.all_ok() {
            // The transactional publish rolled back every output file; restore
            // the previous live configuration and do not advance the palette.
            self.reconfigure(&old);
            return Err(format!(
                "reload rendered with failures: {}",
                published.failure_summary()
            ));
        }
        *lugwall_wallpaper::locks::lock(&self.inner.last_palette) = Some(palette);
        Ok(Some(published))
    }
}

pub(crate) fn effect_for(kind: TransitionKind) -> Effect {
    match kind {
        TransitionKind::Slide => Effect::Slide,
        TransitionKind::Fade => Effect::Fade,
        TransitionKind::None => Effect::Cut,
        TransitionKind::Zoom => Effect::Zoom,
        TransitionKind::Blur => Effect::Blur,
        TransitionKind::Wipe => Effect::Wipe,
        TransitionKind::Circle => Effect::Circle,
        TransitionKind::Split => Effect::Split,
    }
}

pub(crate) fn easing_for(kind: EasingKind) -> Easing {
    match kind {
        EasingKind::Linear => Easing::Linear,
        EasingKind::EaseIn => Easing::EaseIn,
        EasingKind::EaseOut => Easing::EaseOut,
        EasingKind::EaseInOut => Easing::EaseInOut,
    }
}

pub(crate) fn transition_kind_for(effect: Effect) -> TransitionKind {
    match effect {
        Effect::Slide => TransitionKind::Slide,
        Effect::Fade => TransitionKind::Fade,
        Effect::Cut => TransitionKind::None,
        Effect::Zoom => TransitionKind::Zoom,
        Effect::Blur => TransitionKind::Blur,
        Effect::Wipe => TransitionKind::Wipe,
        Effect::Circle => TransitionKind::Circle,
        Effect::Split => TransitionKind::Split,
    }
}

pub(crate) fn easing_kind_for(easing: Easing) -> EasingKind {
    match easing {
        Easing::Linear => EasingKind::Linear,
        Easing::EaseIn => EasingKind::EaseIn,
        Easing::EaseOut => EasingKind::EaseOut,
        Easing::EaseInOut => EasingKind::EaseInOut,
    }
}

pub(crate) fn discover_monitors(engine: &Engine) -> Vec<String> {
    let mut out = engine.monitors();
    if let Ok(live) = lugwall_wallpaper::monitor::discover() {
        for m in live {
            if !out.contains(&m.name) {
                out.push(m.name);
            }
        }
    }
    out.sort();
    out
}

pub(crate) fn dir_stats(dir: &Path) -> (usize, u64) {
    let mut n = 0;
    let mut bytes = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().is_file() {
                n += 1;
                bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (n, bytes)
}

pub(crate) fn clear_dir(dir: &Path) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().is_file() && std::fs::remove_file(e.path()).is_ok() {
                n += 1;
            }
        }
    }
    n
}

impl Pipeline {
    pub fn palette_cache_stats(&self) -> (usize, u64) {
        lugwall_colors::PaletteCache::new(lugwall_core::paths::palette_cache_dir()).stats()
    }

    pub fn clear_palette_cache(&self) -> usize {
        lugwall_colors::PaletteCache::new(lugwall_core::paths::palette_cache_dir()).clear()
    }

    pub fn poster_stats(&self) -> (usize, u64) {
        dir_stats(&self.inner.poster_dir)
    }

    pub fn clear_posters(&self) -> usize {
        clear_dir(&self.inner.poster_dir)
    }
}
