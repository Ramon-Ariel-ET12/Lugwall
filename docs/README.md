# Lugwall feature documentation

These pages describe Lugwall's features as contracts: what each feature does,
why it exists, how it behaves, which configuration and CLI/IPC controls belong
to it, how it interacts with other features, and which guarantees and
constraints apply.

They deliberately do not describe internal Rust types, function names, threads,
module boundaries or call graphs. Those details belong in the source code and
its comments; historical implementation notes belong in Git history.

## Features

- [Transitions](features/transitions.md) — animation settings, concurrent
  transition behavior, deterministic composition and the global concurrency
  guard.
- [Wallpapers](features/wallpapers.md) — per-monitor and per-workspace
  assignments, static/GIF/video media, previews and workspace following.
- [Playback](features/playback.md) — native animated wallpaper decoding,
  pacing, resource lifetime and failure behavior.
- [Palette and themes](features/palette-and-themes.md) — palette extraction,
  cache, focused-monitor policy, template rendering and transactional publish.
- [Daemon and clients](features/daemon-and-clients.md) — daemon lifecycle,
  workspace events, IPC, status/error semantics and external-client behavior.
- [Configuration and paths](features/configuration-and-paths.md) — configuration
  ownership, XDG paths, reload boundaries and persistent state.
- [Performance and resources](features/performance-and-resources.md) — static
  and dynamic memory targets, release guarantees and resource constraints.
- [Validation and audit](features/validation-and-audit.md) — required behavior
  checks, production audit and deployment validation.

## Documentation maintenance

Update the matching feature page whenever observable behavior or a feature
contract changes: a new setting, a different interaction, a changed failure
mode, a resource guarantee or a user-visible limit. Do not edit feature pages
merely because an internal function, struct, module, thread or file was renamed
or reorganized.

Public release documentation and reference pages live in
[`web/src/content/docs/`](../web/src/content/docs/) with Spanish mirrors in
`web/src/content/docs/es/`. Public CLI, configuration and IPC changes require
matching updates there as well. The root [changelog](../CHANGELOG.md) records
user-visible changes by release; historical implementation reports are not
maintained in this directory.
