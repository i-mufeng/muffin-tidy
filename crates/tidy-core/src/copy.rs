//! Group execution. The caller owns scan revisions, progress and cancellation.
//! Only a successful group may become a batch deduplication receipt.
use crate::{
    CopyOutcome,
    paths::{is_direct_path, path_key},
    plan::{Member, Placement},
    staging::{hash_path, stage},
};
use anyhow::{Context, Result, ensure};
use std::{collections::HashSet, fs, io, path::Path};

pub fn unchanged_copy(path: &Path, hash: &[u8; 32]) -> Result<()> {
    ensure!(
        is_direct_path(path) && hash_path(path)? == *hash,
        "已有副本已变化：{}",
        path.display()
    );
    Ok(())
}

fn require_vacant(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("无法确认目标状态 {}", path.display())),
        Ok(_) => anyhow::bail!("目标已被占用 {}", path.display()),
    }
}

// Re-read every reused member before checking vacancies. The latter includes
// possible companion names outside the nominal pair (even in flat mode).
pub fn check_group(members: &[Member<'_>], plan: &[Placement], live: bool) -> Result<()> {
    verify_reused_targets(members, plan)?;
    guard_vacancies(plan, live)
}

fn verify_reused_targets(members: &[Member<'_>], plan: &[Placement]) -> Result<()> {
    ensure!(
        members.len() == plan.len() && !plan.is_empty(),
        "成员计划不完整"
    );
    for (m, p) in members.iter().zip(plan).filter(|(_, p)| p.existing) {
        unchanged_copy(&p.dst, &m.hash)?;
    }
    Ok(())
}

fn guard_vacancies(plan: &[Placement], live: bool) -> Result<()> {
    if live {
        let mut bases = HashSet::new();
        for p in plan {
            if bases.insert(p.dst.with_extension("")) {
                guard_companions(&p.dst, plan)?;
            }
        }
    }
    for p in plan.iter().filter(|p| !p.existing) {
        require_vacant(&p.dst)?;
    }
    Ok(())
}

fn guard_companions(first: &Path, plan: &[Placement]) -> Result<()> {
    const EXTS: &[&str] = &["jpg", "jpeg", "jpe", "heif", "heic", "mov", "mp4"];
    #[cfg(windows)]
    for ext in EXTS {
        let other = first.with_extension(ext);
        if !plan.iter().any(|p| path_key(&p.dst) == path_key(&other)) {
            require_vacant(&other)?;
        }
    }
    #[cfg(not(windows))]
    {
        let stem = first.file_stem().context("实况文件缺少主名")?;
        for entry in fs::read_dir(first.parent().context("缺少输出目录")?)? {
            let path = entry?.path();
            if path
                .file_stem()
                .is_some_and(|s| s.eq_ignore_ascii_case(stem))
                && path
                    .extension()
                    .is_some_and(|e| EXTS.iter().any(|ext| e.eq_ignore_ascii_case(ext)))
                && !plan.iter().any(|dst| dst.dst == path)
            {
                anyhow::bail!("实况目标已被占用 {}", path.display());
            }
        }
    }
    Ok(())
}

/// Stage the entire group before publishing any member. `verify` checks the
/// caller's revision, directory authorization and cancellation before commit.
/// The callback is the physical receipt. If a later member fails, previously
/// reported files remain valid but the group is incomplete and must be retried.
pub fn execute_copy(
    members: &[Member<'_>],
    plan: &[Placement],
    live: bool,
    dry_run: bool,
    mut verify: impl FnMut() -> Result<()>,
    mut on_member: impl FnMut(usize, CopyOutcome),
) -> Result<()> {
    let dir = plan
        .first()
        .and_then(|p| p.dst.parent())
        .context("缺少输出目录")?;
    ensure!(
        (1..=2).contains(&members.len())
            && members.len() == plan.len()
            && plan.iter().all(|p| p.dst.parent() == Some(dir)),
        "组成员与输出计划不匹配"
    );
    if let [a, b] = plan {
        ensure!(path_key(&a.dst) != path_key(&b.dst), "组内目标重名");
    }
    let check_dir = || {
        ensure!(
            is_direct_path(dir) && dir.is_dir(),
            "目标目录已变化 {}",
            dir.display()
        );
        Ok::<_, anyhow::Error>(())
    };
    verify()?;
    let mut staged = Vec::new();
    if !dry_run {
        check_dir()?;
        for (member, p) in members.iter().zip(plan) {
            if !p.existing {
                check_dir()?;
                staged.push(
                    stage(member.src, dir, member.bytes, &member.hash)
                        .with_context(|| format!("暂存失败：{}", member.src.display()))?,
                );
            }
        }
        verify()?;
        check_dir()?;
    }
    // Reused sources bypass staging. Re-read them after the slowest copy:
    // a length and mtime match alone cannot justify skipping a member.
    for (member, p) in members.iter().zip(plan) {
        if p.existing {
            ensure!(
                hash_path(member.src)? == member.hash,
                "跳过前源文件已变化 {}",
                member.src.display()
            );
        }
    }
    if !dry_run {
        verify_reused_targets(members, plan)?;
    }
    // The final checkpoint is a fast scan revision and directory check.
    // Always check empty names *after* it, including companion extensions.
    verify()?;
    if !dry_run {
        check_dir()?;
        guard_vacancies(plan, live)?;
    }
    let mut files = staged.into_iter();
    let mut written = None;
    for (i, p) in plan.iter().enumerate() {
        let outcome = if p.existing {
            CopyOutcome::Existing
        } else if dry_run {
            CopyOutcome::Planned
        } else {
            let file = files.next().context("缺少暂存文件")?;
            check_dir()
                .and_then(|()| {
                    file.persist_noclobber(&p.dst)
                        .with_context(|| format!("无法无覆盖写入 {}", p.dst.display()))
                })
                .with_context(|| match written {
                    Some(first) => format!("实况只写入了 {first}，请检查配对后重试"),
                    None => format!("写入失败：{}", p.dst.display()),
                })?;
            written = Some(p.dst.display());
            CopyOutcome::Copied
        };
        on_member(i, outcome);
    }
    Ok(())
}
