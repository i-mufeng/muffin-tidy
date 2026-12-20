mod config;
mod dedup;
mod export;
mod logger;
mod media;
mod paths;
mod scanner;

use anyhow::Result;
use clap::Parser;
use config::{Cli, RunConfig};
use std::collections::HashSet;
use std::io::Write;
use std::time::Instant;
use tracing::info;

fn main() -> std::process::ExitCode {
    match run() {
        Ok(code) => code.into(),
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "错误：{error:#}");
            2.into()
        }
    }
}

fn run() -> Result<u8> {
    let cli = Cli::parse();
    let cfg = RunConfig::resolve(cli)?;

    let log = logger::init_logger(&cfg.log)?;

    let start = Instant::now();
    let mut all_files = Vec::new();

    let mut scan_errors = 0;
    for source in &cfg.sources {
        let (mut files, errors) = scanner::scan(
            source,
            cfg.recursive,
            cfg.max_depth,
            cfg.include_hidden,
            &cfg.filters,
            &cfg.livephoto,
        )?;
        scan_errors += errors;
        all_files.append(&mut files);
    }

    // Sources can overlap, including an explicitly selected subdirectory.
    // Deduplicate the same physical path before pairing across source roots.
    let mut seen = HashSet::new();
    all_files.retain(|file| seen.insert(file.source_path.clone()));
    drop(seen);
    scanner::pair_live_photos(&mut all_files, &cfg.livephoto);
    let total_found = all_files.len();

    info!("开始计算文件哈希");
    dedup::compute_hashes_parallel(&mut all_files, cfg.threads, cfg.progress)?;

    // 3. Export
    let stats = export::run(
        &all_files,
        &cfg.target,
        cfg.dry_run,
        cfg.no_dedup,
        cfg.no_conflict_check,
        cfg.progress,
    )?;

    // 4. Summary
    if cfg.summary && cfg.log.format == config::LogFormat::Json {
        info!(target: "mtidy::summary",
            scanned = total_found,
            dry_run = cfg.dry_run,
            exported = stats.total_exported(),
            skipped_duplicate = stats.skipped_dedup,
            existing = stats.skipped_conflict,
            failed = stats.skipped_error,
            scan_errors,
            incomplete_pairs = stats.incomplete_pairs,
            "汇总"
        );
    } else if cfg.summary {
        let elapsed = start.elapsed();
        let secs = elapsed.as_secs_f64();
        let elapsed_str = if secs < 60.0 {
            format!("{:.1}s", secs)
        } else {
            format!("{}m {:.0}s", secs as u64 / 60, secs % 60.0)
        };

        // helper: left label, right value, total width 40 (between the margins)
        fn row(label: &str, value: &str) -> String {
            let dots = 40usize.saturating_sub(label.len() + value.len());
            format!("  {}{}{}", label, "·".repeat(dots.max(1)), value)
        }
        fn divider() -> &'static str {
            "  ─────────────────────────────────────────"
        }

        let mut out = std::io::stdout().lock();
        let _ = writeln!(out);
        let _ = writeln!(out, "  🧁 Muffin-Tidy");
        let _ = writeln!(out, "{}", divider());
        for src in &cfg.sources {
            let _ = writeln!(
                out,
                "{}",
                row("源目录", &dunce::simplified(src).display().to_string())
            );
        }
        let _ = writeln!(
            out,
            "{}",
            row(
                "目标目录",
                &dunce::simplified(&cfg.target).display().to_string()
            )
        );
        let _ = writeln!(out, "{}", row("耗时", &elapsed_str));
        let _ = writeln!(out, "{}", divider());
        let _ = writeln!(out, "{}", row("扫描文件", &total_found.to_string()));
        let _ = writeln!(out, "{}", divider());
        let _ = writeln!(
            out,
            "{}",
            row(
                if cfg.dry_run {
                    "预演新增"
                } else {
                    "新增文件"
                },
                &stats.total_exported().to_string()
            )
        );
        let _ = writeln!(
            out,
            "{}",
            row("   🖼  Img 图片", &stats.exported_img.to_string())
        );
        let _ = writeln!(
            out,
            "{}",
            row("   🎬 Vdo 视频", &stats.exported_vdo.to_string())
        );
        let _ = writeln!(
            out,
            "{}",
            row("   ✨ Lpo 实况", &stats.exported_lpo.to_string())
        );
        let _ = writeln!(out, "{}", divider());
        let _ = writeln!(
            out,
            "{}",
            row("⏭  跳过", &stats.total_skipped().to_string())
        );
        let _ = writeln!(
            out,
            "{}",
            row("   ♻  内容重复", &stats.skipped_dedup.to_string())
        );
        let _ = writeln!(
            out,
            "{}",
            row("   ⚠  目标冲突", &stats.skipped_conflict.to_string())
        );
        let _ = writeln!(
            out,
            "{}",
            row("   ✗  文件失败", &stats.skipped_error.to_string())
        );
        let _ = writeln!(out, "{}", row("扫描错误", &scan_errors.to_string()));
        let _ = writeln!(
            out,
            "{}",
            row("未完成实况组", &stats.incomplete_pairs.to_string())
        );
        let _ = writeln!(out, "{}", divider());
        let _ = writeln!(out);
    }

    let log_failed = log.is_some_and(|l| l.failed());
    if log_failed {
        let _ = writeln!(std::io::stderr(), "日志写入失败");
    }
    Ok(
        if stats.skipped_error == 0 && scan_errors == 0 && !log_failed {
            0
        } else if stats.total_exported() > 0 || stats.skipped_conflict > 0 {
            1
        } else {
            2
        },
    )
}
