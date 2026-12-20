//! CPU rendering backend for Lugwall.
//!
//! Owns the software pixel path: cover-fit scaling and per-effect transition
//! rendering. `lugwall-wallpaper` owns media decoding, frame storage, pacing
//! and presentation; its `CpuRenderer` adapter calls the operations here. The
//! GPU backend (`lugwall-gpu`) implements the same [`Transition`] semantics
//! through shared contract types in `lugwall-core`.

mod transition;

pub use transition::Transition;

mod scale;

pub use scale::cover_fit_bgra;
