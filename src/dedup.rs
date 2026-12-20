use crate::logger;
use crate::media::MediaFile;
use anyhow::Result;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tracing::warn;

pub fn compute_hash(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    hash_reader(&mut file)
}

pub fn hash_source(source: &MediaFile) -> Result<String> {
    source.check_version()?;
    let hash = compute_hash(&source.source_path)?;
    source.check_version()?;
    Ok(hash)
}

pub fn hash_reader(file: &mut impl Read) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Compute hashes for all files in parallel using rayon.
/// `threads`: 0 = auto (capped at 4 to avoid I/O flooding), otherwise use specified count.
/// `show_progress`: whether to display a progress bar.
pub fn compute_hashes_parallel(
    files: &mut [MediaFile],
    threads: usize,
    show_progress: bool,
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }

    // Hash computation is I/O-bound; cap at 4 to avoid disk flooding.
    let num_threads = match threads {
        0 => 4.min(rayon::current_num_threads()),
        n => n.min(files.len()).min(rayon::max_num_threads()),
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(num_threads)
        .build()
        .or_else(|_| rayon::ThreadPoolBuilder::new().num_threads(1).build())?;

    let total_files = files.len();
    let total_bytes: u64 = files.iter().map(|f| f.file_size).sum();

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

    let hashes: Vec<Option<String>> = pool.install(|| {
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
