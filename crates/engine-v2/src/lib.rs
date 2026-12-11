//! V2 engine (strategyV2.md): a Rao-Blackwellised particle filter with a
//! per-particle UKF over `[x, μ, h, φ, ℓ]`, a KDE market potential, Kramers
//! escape rates and a Kelly-optimal long decision, wrapped by `V2Engine`
//! (entry gate + ordered exit cascade + per-coin recalibration).

pub mod config;
pub mod core;
mod engine;
pub mod estimate;
mod exits;
mod flow;
pub mod kramers;
mod percoin;
pub mod potential;
pub mod rbpf;
pub mod regime;
pub mod ukf;

pub use config::{ResolvedV2, SDE_KEYS, V2Config};
pub use engine::V2Engine;
