# Agent guide

This repository contains the Wallflux Rust workspace and its documentation site.
Read this file before changing either one.

## Repository map

- `crates/wallflux-core` — configuration, XDG paths, media classification.
- `crates/wallflux-wallpaper` — assignments, decoding, transitions, playback,
  workspace watcher, layer-shell backend.
- `crates/wallflux-colors` — extraction, palettes, palette JSON, cache, template
  engine and catalog.
- `crates/wallflux` — application layer: workflow, daemon, IPC, state, CLI.
- `assets/templates/` — default template examples installed system-wide.
- `docs/` — Astro Starlight documentation site (content in
  `docs/src/content/docs/`).
- `CHANGELOG.md` — the single source of truth for the changelog. The docs
  `/changelog/` page is generated from it by `docs/scripts/sync-changelog.ts`
  before every dev/build run.

## Commands

```bash
cargo build --workspace
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check

bun install
bun run docs:dev
bun run docs:build      # must pass before a documentation change is done
bun run docs:preview
```

## Documentation rules

- Every new user-visible feature needs a documentation update in the same change.
- Public API, CLI, configuration and IPC changes require the matching reference
  page to be updated (`reference/cli.md`, `reference/configuration.md`,
  `reference/ipc.md`).
- Configuration changes must document the key, its default and its environment
  override in `reference/configuration.md` and, when relevant,
  `packaging/config.toml.example`.
- A bug fix that changes user-visible behaviour gets a `### Fixed` entry in
  `CHANGELOG.md`.
- Internal refactors do not need documentation changes unless they alter
  behaviour, configuration or the public interface.
- Never document functionality that is not implemented. Do not add placeholder
  pages, empty sections or TODO prose.
- Keep code examples consistent with the actual source. Verify commands and
  option names against the CLI definitions before writing them.
- Prefer short, technical paragraphs and small examples. Do not repeat the same
  explanation on several pages; link instead.
- Use Starlight asides deliberately: `:::note` for context, `:::tip` for a
  practical shortcut, `:::caution` for a risk, `:::danger` for data loss or
  breaking consequences.

## Documentation maintenance

- Content lives in `docs/src/content/docs/`. Markdown for text pages, MDX when a
  page imports a component or an image.
- Add new pages to the sidebar in `docs/astro.config.mjs`; do not leave a page
  out of navigation without a reason.
- Use relative links between pages (for example `../../reference/cli/`). The site
  is deployed under a repository base path, and root-absolute links would lose
  that prefix.
- Import images from `docs/src/assets/` in MDX so Astro can prefix and optimize
  the URL. Put only static files that must keep their name in `docs/public/`.
- The homepage activity feed in `docs/src/content/docs/index.mdx` is a summary;
  keep its latest entries consistent with `CHANGELOG.md` when a notable change
  ships.
- `docs/dist/` and `docs/.astro/` are generated. Never edit them.
- `docs/src/content/docs/changelog.md` is generated from `CHANGELOG.md`. Do not
  edit it; change the root file and rerun a docs command.
- `docs/src/components/ThemeProvider.astro` and `ThemeSelect.astro` override
  Starlight internals to keep dark as the first-visit default. Re-check them
  after a Starlight upgrade.

## Changelog

- Follow Keep a Changelog: `Added`, `Changed`, `Deprecated`, `Removed`, `Fixed`,
  `Security`, and a `Packaging` section when packaging behaviour changes.
- Put unreleased work under `## [Unreleased]`; when a release is tagged, rename
  that heading to the version and date and add a compare link.
- Record only changes supported by Git history or verified project information.
  Never invent versions, dates or features.
- Mark breaking changes explicitly.
- The changelog is also packaged, so keep it plain Markdown.

## Packaging and deployment

- `packaging/release.sh` and `packaging/aur/wallflux-git/PKGBUILD` install the
  documentation sources into `/usr/share/doc/wallflux/docs/`. If the content
  directory moves, update both.
- The documentation workflow is `.github/workflows/docs.yml`. It builds with
  Bun, validates pull requests and deploys `master` to GitHub Pages. The base
  path comes from `actions/configure-pages`; do not hardcode repository URLs in
  the build configuration.
- A documentation change is complete when `bun run docs:build` passes, internal
  links resolve and the sidebar lists every new page.
