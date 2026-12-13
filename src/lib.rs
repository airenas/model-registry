pub mod commands;
pub mod hotreload;
pub mod models;
pub mod parallel;
pub mod progress;
pub mod storage;
pub mod capture;

use std::path::Path;

pub use commands::ls::human_size;

pub trait LoadableModel: Send + Sync + 'static {
    type Error: std::error::Error + Send + Sync + 'static;
    fn load_from_disk(path: &Path, name: &str, version: &str) -> Result<Self, Self::Error>
    where
        Self: Sized;
    fn validate(&self) -> Result<(), Self::Error>;
}
