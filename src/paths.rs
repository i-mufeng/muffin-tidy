use crate::config::RunConfig;
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

// Resolve existing parents even when the destination has not been created yet.
// Never allow a missing component followed by ".." to disguise an overlap.
fn resolve(path: &Path) -> Result<PathBuf> {
    ensure!(!path.as_os_str().is_empty(), "路径不能为空");
    let absolute = std::path::absolute(path)?;
    let mut current = absolute.as_path();
    let mut tail = Vec::new();
    loop {
        match std::fs::symlink_metadata(current) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let name = current.file_name().context("无法解析不存在的上级目录")?;
                #[cfg(windows)]
                if let Some(s) = name.to_str() {
                    ensure!(
                        !s.contains(':') && !s.ends_with(['.', ' ']),
                        "无效目标文件名"
                    );
                }
                tail.push(name);
                current = current.parent().context("缺少有效根目录")?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let mut resolved = std::fs::canonicalize(current)?;
    if !tail.is_empty() {
        ensure!(resolved.is_dir(), "上级路径不是目录 {}", resolved.display());
    }
    for name in tail.into_iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}

// All existing ancestors retain their platform canonical forms. In particular,
// do not simplify a Windows verbatim prefix on only one side of a comparison.
fn key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        path.to_owned()
    }
}

pub fn validate(cfg: &mut RunConfig) -> Result<()> {
    for src in &mut cfg.sources {
        *src = std::fs::canonicalize(&*src)
            .with_context(|| format!("无法访问源目录 {}", src.display()))?;
        ensure!(src.is_dir(), "源路径不是目录 {}", src.display());
    }
    cfg.target = resolve(&cfg.target)?;
    ensure!(
        !cfg.target.try_exists()? || cfg.target.is_dir(),
        "目标路径不是目录"
    );
    let target_key = key(&cfg.target);
    if let Some(log) = &mut cfg.log.file {
        ensure!(!log.try_exists()?, "日志已存在，拒绝覆盖 {}", log.display());
        *log = resolve(log)?;
        ensure!(!target_key.starts_with(key(log)), "日志路径与目标目录冲突");
    }
    for src in &cfg.sources {
        let source_key = key(src);
        ensure!(
            !target_key.starts_with(&source_key) && !source_key.starts_with(&target_key),
            "目标目录与源目录重叠 {}",
            src.display()
        );
        if let Some(log) = &cfg.log.file {
            ensure!(
                !key(log).starts_with(&source_key),
                "日志路径不得位于源目录内"
            );
        }
    }
    Ok(())
}

/// Reject symlinks and directory junctions in the generated year/month tree.
pub fn check_dir(dir: &Path) -> Result<()> {
    let actual = resolve(dir)?;
    ensure!(
        dir == actual && (!actual.try_exists()? || actual.is_dir()),
        "目标目录已重定向或无法使用 {}",
        dir.display()
    );
    Ok(())
}
