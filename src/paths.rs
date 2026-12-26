use crate::config::RunConfig;
use anyhow::{Context, Result, ensure};
use tidy_core::paths::{independent, path_key as key, resolve};
use tidy_core::staging::outside_libraries;

pub fn check_dir(dir: &std::path::Path) -> Result<()> {
    tidy_core::paths::check_dir(dir)?;
    outside_libraries(dir)
}

pub fn validate(cfg: &mut RunConfig) -> Result<()> {
    for src in &mut cfg.sources {
        *src = std::fs::canonicalize(&*src)
            .with_context(|| format!("无法访问源目录 {}", src.display()))?;
        ensure!(src.is_dir(), "源路径不是目录 {}", src.display());
    }
    cfg.target = resolve(&cfg.target)?;
    outside_libraries(&cfg.target)?;
    ensure!(
        !cfg.target.try_exists()? || cfg.target.is_dir(),
        "目标路径不是目录"
    );
    let target_key = key(&cfg.target);
    if let Some(log) = &mut cfg.log.file {
        ensure!(!log.try_exists()?, "日志已存在，拒绝覆盖 {}", log.display());
        *log = resolve(log)?;
        outside_libraries(log.parent().context("缺少日志目录")?)?;
        ensure!(!target_key.starts_with(key(log)), "日志路径与目标目录冲突");
    }
    for src in &cfg.sources {
        let source_key = key(src);
        ensure!(
            independent(&cfg.target, src),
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
