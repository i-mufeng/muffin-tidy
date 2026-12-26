use crate::logger;
use crate::media::MediaFile;
use anyhow::Result;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tidy_core::staging::hash_path as compute_hash;
use tracing::warn;

pub fn hash_source(source: &MediaFile) -> Result<[u8; 32]> {
    source.check_version()?;
    let hash = compute_hash(&source.source_path)?;
    source.check_version()?;
    Ok(hash)
}

// A mistyped thread count must not create thousands of native threads.
fn hash_threads(requested: usize, files: usize) -> usize {
    let limit = match requested {
        0 => std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4),
        n => n.min(64),
    };
    limit.min(files).max(1)
}

/// Compute hashes in a dedicated I/O pool without initializing global Rayon.
/// `show_progress`: whether to display a progress bar.
pub fn compute_hashes_parallel(
    files: &mut [MediaFile],
    threads: usize,
    show_progress: bool,
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }

    let num_threads = hash_threads(threads, files.len());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(num_threads)
        .build()
        .or_else(|_| rayon::ThreadPoolBuilder::new().num_threads(1).build())?;

    let total_files = files.len();
    let total_bytes = files
        .iter()
        .fold(0u64, |n, f| n.saturating_add(f.file_size));

    let pb = if show_progress {
        let pb = Arc::new(ProgressBar::new(total_bytes));
        pb.set_style(
            ProgressStyle::with_template(
                "  {spinner:.cyan} [{elapsed_precise}] [{bar:38.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}) {msg}"
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar())
            .progress_chars("=>-"),
        );
        pb.set_message(format!("0/{} 文件", total_files));
        pb.enable_steady_tick(Duration::from_millis(80));
        logger::set_progress_bar(pb.clone());
        Some(pb)
    } else {
        None
    };

    let completed = Arc::new(AtomicUsize::new(0));

    let hashes: Vec<Option<[u8; 32]>> = pool.install(|| {
        files
            .par_iter()
            .map(|f| {
                let result = match hash_source(f) {
                    Ok(h) => Some(h),
                    Err(e) => {
                        warn!(path = %f.source_path.display(), error = %e, "哈希计算失败");
                        None
                    }
                };
                if let Some(ref pb) = pb {
                    let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                    pb.inc(f.file_size);
                    pb.set_message(format!("{}/{} 文件", done, total_files));
                }
                result
            })
            .collect()
    });

    if let Some(pb) = pb {
        pb.finish_and_clear();
        logger::clear_progress_bar();
    }

    for (f, h) in files.iter_mut().zip(hashes) {
        f.file_hash = h;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn write_temp(content: &[u8]) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        f.write_all(content).unwrap();
        f
    }

    #[test]
    fn hash_workers_remain_bounded_for_large_or_sparse_batches() {
        assert_eq!(hash_threads(usize::MAX, 1_000_000), 64);
        assert_eq!(hash_threads(64, 2), 2);
        assert_eq!(hash_threads(0, 1), 1);
        assert!((1..=4).contains(&hash_threads(0, 200)));
    }

    #[test]
    fn same_content_same_hash() {
        let a = write_temp(b"hello world");
        let b = write_temp(b"hello world");
        assert_eq!(
            compute_hash(a.path()).unwrap(),
            compute_hash(b.path()).unwrap()
        );
    }

    #[test]
    fn different_content_different_hash() {
        let a = write_temp(b"hello");
        let b = write_temp(b"world");
        assert_ne!(
            compute_hash(a.path()).unwrap(),
            compute_hash(b.path()).unwrap()
        );
    }
}
