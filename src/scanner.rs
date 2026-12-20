use crate::config::{FiltersConfig, LivePhotoConfig};
use crate::media::{MediaFile, MediaType, format, livephoto, metadata};
use anyhow::Result;
use std::path::Path;
use tidy_core::{
    MemberRole, Observation,
    pairing::{self, Decision, Options},
};
use tracing::{debug, info, warn};
use walkdir::WalkDir;

fn is_hidden(entry: &walkdir::DirEntry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x02;
        if entry
            .metadata()
            .is_ok_and(|meta| meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0)
        {
            return true;
        }
    }
    entry.file_name().to_string_lossy().starts_with('.')
}

pub fn scan(
    source: &Path,
    recursive: bool,
    max_depth: usize,
    include_hidden: bool,
    filters: &FiltersConfig,
    livephoto_cfg: &LivePhotoConfig,
) -> Result<(Vec<MediaFile>, u64)> {
    let source = std::fs::canonicalize(source)?;
    info!(source = %source.display(), "开始扫描");

    let mut walker = WalkDir::new(&source);
    if !recursive {
        walker = walker.max_depth(1);
    } else if max_depth > 0 {
        walker = walker.max_depth(max_depth);
    }

    let mut files: Vec<MediaFile> = Vec::new();

    let mut errors = 0;
    for entry in walker
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| include_hidden || e.depth() == 0 || !is_hidden(e))
    {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                errors += 1;
                warn!(error = %e, "无法访问条目");
                continue;
            }
        };

        let path = entry.path();
        if !entry.file_type().is_file() {
            continue;
        }

        let media_type = match format::detect_media_type(path) {
            Some(t) => t,
            None => {
                debug!(path = %path.display(), "跳过不支持的格式");
                continue;
            }
        };

        let (file_size, modified) =
            match std::fs::symlink_metadata(path).and_then(|m| Ok((m.len(), m.modified()?))) {
                Ok(stamp) => stamp,
                Err(e) => {
                    errors += 1;
                    warn!(path = %path.display(), error = %e, "无法读取文件元数据");
                    continue;
                }
            };

        // Apply FiltersConfig
        {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_lowercase())
                .unwrap_or_default();
            if !filters.include_extensions.is_empty()
                && !filters
                    .include_extensions
                    .iter()
                    .any(|e| e.to_lowercase() == ext)
            {
                debug!(path = %path.display(), "跳过（扩展名不在白名单）");
                continue;
            }
            if filters
                .exclude_extensions
                .iter()
                .any(|e| e.to_lowercase() == ext)
            {
                debug!(path = %path.display(), "跳过（扩展名在黑名单）");
                continue;
            }
            if filters.min_file_size > 0 && file_size < filters.min_file_size {
                debug!(path = %path.display(), size = file_size, "跳过（文件过小）");
                continue;
            }
            if filters.max_file_size > 0 && file_size > filters.max_file_size {
                debug!(path = %path.display(), size = file_size, "跳过（文件过大）");
                continue;
            }
        }

        if file_size == 0 {
            errors += 1;
            warn!(path = %path.display(), "跳过空文件");
            continue;
        }

        let (capture_time, time_source) = match metadata::extract_time(path) {
            Ok(t) => t,
            Err(e) => {
                errors += 1;
                warn!(path = %path.display(), error = %e, "无法提取时间，跳过");
                continue;
            }
        };

        // Check Android Motion Photo and read XMP ContentIdentifier in one file read
        let (is_motion_photo, xmp_content_id) = if matches!(media_type, MediaType::Img)
            && livephoto_cfg.enabled
            && path.extension().is_some_and(|e| {
                matches!(
                    e.to_ascii_lowercase().to_str(),
                    Some("jpg" | "jpeg" | "jpe")
                )
            }) {
            livephoto::read_xmp_data(path)
        } else {
            (false, None)
        };

        // Read iOS ContentIdentifier from EXIF or XMP (XMP already read above)
        let content_id = if livephoto_cfg.enabled && livephoto_cfg.match_by_content_id {
            metadata::read_content_identifier(path)
                .or(xmp_content_id)
                .map(|id| id.trim().to_ascii_lowercase())
                .filter(|id| !id.is_empty())
        } else {
            None
        };

        let effective_type = if is_motion_photo && livephoto_cfg.android_motion_photo {
            MediaType::Lpo
        } else {
            media_type
        };

        debug!(path = %path.display(), media_type = ?effective_type, "发现文件");

        files.push(MediaFile {
            source_path: path.to_path_buf(),
            media_type: effective_type,
            capture_time,
            time_source,
            content_id,
            live_pair: None,
            file_hash: None,
            file_size,
            modified,
        });
    }

    info!(count = files.len(), "扫描完成");
    Ok((files, errors))
}

pub fn pair_live_photos(files: &mut [MediaFile], cfg: &LivePhotoConfig) {
    if !cfg.enabled || (!cfg.match_by_content_id && !cfg.match_by_filename) {
        return;
    }
    let observations: Vec<_> = files
        .iter()
        .map(|file| Observation {
            path: &file.source_path,
            media_type: file.media_type.clone(),
            content_id: file.content_id.as_deref(),
            make: None,
            duration: None,
        })
        .collect();
    let plan = pairing::pair(
        &observations,
        Options::cli(cfg.match_by_content_id, cfg.match_by_filename),
        livephoto::valid_companion,
        || false,
        |_| {},
    )
    .expect("the CLI has no cancellation callback");
    for (image, member) in plan.members.iter().enumerate() {
        if member.role != MemberRole::Still {
            continue;
        }
        if let Decision::Paired { partner: video, .. } = member.decision {
            files[image].live_pair = Some(files[video].source_path.clone());
            files[video].live_pair = Some(files[image].source_path.clone());
            files[image].media_type = MediaType::Lpo;
            files[video].media_type = MediaType::Lpo;
            debug!(image=%files[image].source_path.display(),video=%files[video].source_path.display(),"LivePhoto 配对成功");
        }
    }
}
