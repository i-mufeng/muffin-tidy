use chrono::{DateTime, Local};
use std::path::PathBuf;

pub mod format;
#[cfg(test)]
mod format_test;
pub mod livephoto;
pub mod metadata;

pub use tidy_core::{MediaType, TimeSource};

#[derive(Debug, Clone)]
pub struct MediaFile {
    pub source_path: PathBuf,
    pub media_type: MediaType,
    pub capture_time: DateTime<Local>,
    pub time_source: TimeSource,
    pub content_id: Option<String>,
    pub live_pair: Option<PathBuf>,
    pub file_hash: Option<[u8; 32]>,
    pub file_size: u64,
    pub modified: std::time::SystemTime,
}

impl MediaFile {
    pub fn check_version(&self) -> anyhow::Result<()> {
        let meta = std::fs::symlink_metadata(&self.source_path)?;
        anyhow::ensure!(
            meta.is_file() && meta.len() == self.file_size && meta.modified()? == self.modified,
            "扫描后源文件已变化 {}",
            self.source_path.display()
        );
        Ok(())
    }
}
