//! Naming of frozen library versions. A complete logical group shares a stem
//! even when its originals arrived in different directories or under other names.
use anyhow::{Result, ensure};
use chrono::{Datelike, NaiveDateTime};
use std::collections::HashSet;

pub struct Part<'a> {
    pub role: &'a str,
    pub ext: &'a str,
    pub owner_ext: &'a str,
}

fn ext(value: &str) -> Result<String> {
    ensure!(
        !value.is_empty() && value.len() <= 32 && value.bytes().all(|c| c.is_ascii_alphanumeric()),
        "无法安全保留扩展名"
    );
    Ok(value.to_ascii_lowercase())
}

/// Directory and unsuffixed base. Never infer local time from the host's timezone.
pub fn series(capture: &str, parts: &[Part<'_>]) -> Result<(String, String)> {
    let first = parts.first().ok_or_else(|| anyhow::anyhow!("空资产"))?;
    let kind = if parts
        .iter()
        .any(|p| matches!(p.role, "motion" | "embedded"))
    {
        "Lpo"
    } else if first.role == "video" {
        "Vdo"
    } else if first.role == "raw" {
        "Raw"
    } else {
        "Img"
    };
    let wall = NaiveDateTime::parse_from_str(&capture.replace('T', " "), "%Y-%m-%d %H:%M:%S%.f")
        .ok()
        .filter(|t| (1..=9999).contains(&t.year()));
    Ok(match wall {
        Some(dt) => (
            dt.format("%Y/%m").to_string(),
            format!("{}-{}", kind, dt.format("%Y%m%d%H%M%S")),
        ),
        None => ("Undated".into(), format!("{kind}-Undated")),
    })
}

pub fn filenames(base: &str, number: u32, parts: &[Part<'_>]) -> Result<Vec<String>> {
    ensure!(
        (1..=999999).contains(&number)
            && !base.is_empty()
            && base.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "导出主名无效"
    );
    let stem = format!("{base}-{number:02}");
    let mut used = HashSet::new();
    let mut names = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        let mut suffix = ext(p.ext)?;
        if p.role == "sidecar" && !p.owner_ext.is_empty() {
            suffix = format!("{}.{suffix}", ext(p.owner_ext)?);
        }
        let mut name = format!("{stem}.{suffix}");
        if !used.insert(name.clone()) {
            ensure!(
                p.role
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_'),
                "成员角色无效"
            );
            name = format!("{stem}-{}-{:02}.{suffix}", p.role, i + 1);
            ensure!(used.insert(name.clone()), "同组文件名冲突");
        }
        names.push(name);
    }
    Ok(names)
}

#[test]
fn owner_extensions_keep_sidecars_distinct() {
    let parts = [
        Part {
            role: "sidecar",
            owner_ext: "DNG",
            ext: "XMP",
        },
        Part {
            role: "sidecar",
            owner_ext: "JPG",
            ext: "XMP",
        },
    ];
    assert_eq!(
        filenames("Raw", 2, &parts).unwrap(),
        ["Raw-02.dng.xmp", "Raw-02.jpg.xmp"]
    );
    assert!(filenames("../escape", 2, &parts).is_err());
    assert!(
        filenames(
            "safe",
            1,
            &[Part {
                role: "photo",
                owner_ext: "",
                ext: "jpg:ads"
            }]
        )
        .is_err()
    );
}
