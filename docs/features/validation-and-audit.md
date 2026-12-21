# Validation and audit

Behavior contracts in these pages are validated at three levels: automated
unit/integration tests, the live memory regression probe, and the production
performance audit. Changes to observable behavior update the feature contract
and the matching validation.

## Required transition validation

The test suite covers:

- a single transition completing with the configured effect, duration and
  easing and releasing all resources;
- latest-request-wins: a new request discards the older pending preparation or
  active transition on the same output and only the newest transition renders;
- rapid workspace switching keeping at most one active transition per output,
  discarding superseded transitions and converging on the final wallpaper;
- a request arriving while a frame is rendered or presented never resurrecting
  the superseded transition;
- older blocked media preparation not blocking the newest request;
- completion, discard and failure cleanup releasing frame/render targets and
  playback references;
- static-to-static, static-to-dynamic, dynamic-to-static and
  dynamic-to-dynamic changes with multiple animated wallpapers;
- independent transitions and switches across multiple outputs;
- presentation backpressure, slow first presentation and preparation delay
  preserving the visible animation timeline;
- runtime animation setting changes applying only to future transitions.

The production audit additionally submits a rapid mixed burst of 14 workspace
requests and reports max active transitions (bounded by one per output),
completed, discarded, released and failed counters while measuring CPU,
RSS/PSS/USS and GPU telemetry.

## Automated checks

Run from the repository root:

```bash
cargo fmt --all -- --check
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo build --release --locked -p lugwall --features live,gpu
python3 -m unittest discover -s scripts/audit -p 'test_*.py'
bash -n scripts/setup.sh scripts/setup_lugwall_git.sh
```

Documentation site changes additionally require `bun run docs:build`; release
docs must keep English and Spanish pages in sync. Packaging validation builds
the relevant PKGBUILD (`makepkg --noconfirm` in an isolated directory) without
installing during the check.

## Production audit

```bash
python3 scripts/audit/main.py
```

The audit:

1. verifies the binary is the release build (`./target/release/lugwall`) and
   uses the real user configuration and assignments;
2. stops any existing daemon safely, starts exactly one daemon and verifies its
   identity and health;
3. runs static, dynamic, mixed (including rapid transition stress) and idle
   scenarios;
4. collects continuous `/proc` RSS/PSS/USS/CPU/thread samples and available GPU
   telemetry, reporting unavailable metrics explicitly;
5. restores the original workspace, verifies configuration/assignment files are
   unchanged and cleans up on errors or interruption;
6. fails on static steady RSS `>= 10 MiB`, dynamic playback RSS `>= 70 MiB`,
   failed scenarios, crashes, wrong assignments, stale active work, unbounded
   transition lifecycle counts or an unverifiable daemon.

Only the latest result is written into the delimited section in `README.md`.
Skipped sub-scenarios (for example dynamic-to-dynamic with one animated
wallpaper or multi-monitor when only one monitor is configured) are reported as
skipped, never passed.

## Deployment validation

`scripts/setup.sh bin|git` requires an existing valid configuration, builds the
selected package without installing it, validates the exact candidate binary
with the production audit before installation, then installs the package,
verifies package ownership and a byte-identical binary, and starts/verifies the
installed daemon. A failing audit leaves the old installation and configuration
recoverable and never restarts production with an unvalidated binary.
