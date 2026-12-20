//! Resolution for existing roots and destinations with missing suffixes.
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

// Resolve existing parents even when the destination has not been created yet.
// Never allow a missing component followed by ".." to disguise an overlap.
pub fn resolve(path: &Path) -> Result<PathBuf> {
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

// 只用作比较键。Windows 的短路径和长路径可能分别带有普通、扩展长度前缀。
// I/O 仍然保留原生路径，不把规范化的字符串拿去打开文件。
pub fn path_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut components = path.components();
        let prefix = components.next();
        let mut key = match prefix {
            Some(Component::Prefix(p)) => match p.kind() {
                Prefix::VerbatimDisk(disk) => PathBuf::from(format!("{}:\\", char::from(disk))),
                Prefix::VerbatimUNC(host, share) => Path::new(r"\\").join(host).join(share),
                _ => return PathBuf::from(path.to_string_lossy().to_lowercase()),
            },
            _ => return path.to_owned(),
        };
        for part in components {
            if !matches!(part, Component::RootDir) {
                key.push(part.as_os_str());
            }
        }
        PathBuf::from(key.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    path.to_owned()
}

pub fn is_direct_path(path: &Path) -> bool {
    dunce::canonicalize(path).is_ok_and(|real| path_key(&real) == path_key(path))
}

pub fn independent(a: &Path, b: &Path) -> bool {
    let (a, b) = (path_key(a), path_key(b));
    !a.starts_with(&b) && !b.starts_with(&a)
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
