mod backend;
mod cache;
mod cli;
mod community;
mod doctor;
mod engine;
mod error;
mod paths;
mod prefix;
mod recipe;
mod runner;
mod tui;

pub use cli::run;
pub use engine::download::{DownloadConfig, DownloadOutcome, compute_file_sha256, download_file};
pub use error::{PhotonError, Result};
pub use paths::PhotonPaths;
pub use prefix::deps::ensure_winetricks;
