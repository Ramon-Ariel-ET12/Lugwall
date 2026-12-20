# Extending

Recipes for common source changes. Always check the related
[invariants](invariants.md) and update the release documentation in `web/` when a
user-visible behavior or interface changes.

## Add a configuration key

1. Add the field to the appropriate section struct in
   `crates/lugwall-core/src/config.rs` (`WallpaperSection`, `GraphicsSection`,
   `PaletteSection`, `ThemeSection`, `TemplateSection`) with a `Default` value
   in its `impl Default`.
2. Add validation in `Config::validate` if invalid values must fail; add
   clamping in `Config::load` if numeric ranges are bounded.
3. Add environment overrides in `Config::apply_env` and record the key in
   `provenance.env_keys`; add a row to `Config::effective_view` with an explicit
   origin key.
4. If paths are involved, resolve them in `Config::normalize_paths` (relative
   paths anchor at `config_dir()`, `~` expands via `paths::expand_home_path`).
5. Thread the value to the engine in the relevant `reconfigure`/
   `Pipeline::new`/`Engine`/`app` path. Remember that `graphics.backend` and
   `[wallpaper] dir` require a daemon restart; everything else should work with
   `daemon.reload`.
6. Update:
   - `packaging/config.toml.example` (commented documentation only);
   - `web/src/content/docs/reference/configuration.md` and
     `web/src/content/docs/es/reference/configuration.md`;
   - any guide whose behavior changes (both locales);
   - `CHANGELOG.md` and `web/src/content/docs/es/changelog.md` for user-visible
     changes.
7. Add tests in `lugwall-core` (defaults, parsing, validation, path/env origin)
   and at the consumer (reload/engine behavior).

## Add a wallpaper transition effect

1. Add a variant to `Effect` in `crates/lugwall-core/src/render.rs`; extend
   `from_name`, `name`, `is_instant` and the `NAME`/`NAMES` list used by
   `Effect::from_name` errors. Add the matching CLI/config parsing in
   `lugwall-core/src/config.rs`.
2. Implement rendering in `lugwall-cpu::Transition` (`match effect`). If the
   effect needs per-transition setup (buffers/tables), allocate it in
   `Transition::prepare` so preparation cost stays outside the animation clock.
   `update_shared` must invalidate any state derived from the old frame.
3. If GPU acceleration is supported:
   - implement the shader branch in
     `crates/lugwall-gpu/shaders/effects.wgsl` and the descriptor/pipeline
     dispatch under `crates/lugwall-gpu/src/vk/` (keep all `unsafe` there;
     shared `Effect` comes from `lugwall-core`);
   - implement the matching render path in
     `crates/lugwall-wallpaper/src/gpu_render.rs`;
   - keep CPU and GPU output within one 8-bit level; exact endpoints/masks.
4. Extend tests:
   - transition unit tests in `crates/lugwall-cpu/src/transition_tests.rs`
     (endpoints, monotonic masks, direction);
   - `crates/lugwall-wallpaper/tests/gpu_correctness.rs` for hardware;
   - scheduler timing tests if timing semantics change;
   - `examples/transition_bench.rs` effect list;
   - add names to config parsing tests in `lugwall-core` and CLI transition
     tests in `lugwall`.
5. Update config/CLI/accepted-value lists in
   `web/src/content/docs/reference/configuration.md`,
   `web/src/content/docs/reference/cli.md`, `web/src/content/docs/guides/wallpapers.md`
   and their `es/` copies; update `CHANGELOG.md` and the Spanish changelog.

## Add a template context value or filter

1. Context values are built in `context_json` in
   `crates/lugwall-colors/src/template/mod.rs`; this document is also
   `palette.json` and must round-trip through `Palette::from_json` when it is
   part of the palette contract. Update `Palette::to_json`/`from_json` if needed.
   Template module tests live in `crates/lugwall-colors/src/template/tests.rs`.
2. Filters are registered in `install_filters` in the same module; render
   helpers live in `template/render.rs`. Both configured templates and
   `render_string` (`lugwall palette render`) and hooks receive the same
   environment.
3. Preserve strict undefined behavior; do not add silent defaults for missing
   keys.
4. Add tests: context JSON shape, rendering with strict error checks,
   hook rendering if applicable, `Palette` round-trip.
5. Update the context/filters tables in `web/src/content/docs/guides/templates.md`
   and `es/guides/templates.md`, and `packaging/config.toml.example` comments if
   the context changes.

## Add an IPC method or event

1. Add a method name constant to `ipc::methods` (and/or event constant to
   `ipc::events`) in `crates/lugwall/src/ipc.rs`.
2. Implement dispatch in `Daemon::handle` and the method in `daemon/rpc.rs`.
   Validate params and return `-32602` for bad request shapes/values; use
   `-32000` only for engine failures with `data.stage` when relevant.
3. If the method mutates wallpaper/theme state, enqueue a job on `Pipeline`
   rather than calling `Engine`/publishing from the connection thread.
4. Emit events with an `EventOperation` from `hub.begin_operation()`, call
   `op.emit(...)`, and `op.finish()` exactly once; operations share one `seq`
   and are delivered in sequence order. Use `hub.publish` only for unsequenced
   state events.
5. Add unit/integration tests (framing, error codes, event ordering, coalescing
   if queued) and, for CLI exposure, clap parsing and human/JSON rendering.
6. Update `web/src/content/docs/reference/ipc.md`, the CLI reference if exposed,
   and their `es/` copies; update `docs/architecture.md` or this file if the
   pipeline/threading model changes. Add a changelog entry for user-visible
   interfaces.

## Add or change a default template example

1. Add a normal UTF-8 text file under `assets/templates/` (natural file name, no
   special extension semantics). The PKGBUILDs and `release.sh` install
   `assets/templates/*`.
2. The test `crates/lugwall-colors/tests/shipped_templates.rs` renders every
   file against a real palette and asserts no `{{` remains and a `#` appears;
   `palette.json` is separately validated as JSON. Update those expectations
   only if the example is intentionally different.
3. Update the default-template list in
   `web/src/content/docs/guides/templates.md` and the Spanish guide, plus
   `packaging/config.toml.example` example blocks if relevant.
4. Do not add compiled-in desktop knowledge: examples are data installed by the
   package, and users declare their own `[templates.<name>]` entries in
   `config.toml`.

## Change the release documentation site

The user-facing site lives in `web/` (Astro + Starlight). Content:
`web/src/content/docs/` (English) and `web/src/content/docs/es/` (Spanish). The
English changelog page is generated from root `CHANGELOG.md` by
`web/scripts/sync-changelog.ts` before every dev/build; the Spanish changelog is
tracked. Navigation and site configuration are in `web/astro.config.mjs`.

From the repository root:

```bash
bun install
bun run docs:dev
bun run docs:build
bun run docs:preview
```

When adding a page, add it in both locales and to the sidebar in
`web/astro.config.mjs` with its Spanish translation. Keep internal links relative
and verify the production build after changes.
