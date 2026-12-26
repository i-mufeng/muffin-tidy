use anyhow::{Context, ensure};
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Text,
    Json,
}

#[derive(Parser, Debug)]
#[command(
    name = "mtidy",
    version,
    about = "智能媒体文件整理工具",
    long_about = "智能媒体文件整理工具\n\n用法示例:\n  mtidy <目标目录>              # 整理当前目录到目标目录\n  mtidy <源目录> <目标目录>      # 指定源目录和目标目录\n  mtidy -s <源> -t <目标>       # 使用 flag 方式"
)]
pub struct Cli {
    /// 位置参数：[源目录] 目标目录
    /// 若只传一个参数，视为目标目录，源目录默认为当前工作目录
    #[arg(value_name = "PATHS", num_args = 1..=2)]
    pub positional: Vec<PathBuf>,

    /// 源目录路径（支持多个，与位置参数互斥）
    #[arg(short, long, num_args = 1..)]
    pub source: Vec<PathBuf>,

    /// 目标目录路径（与位置参数互斥）
    #[arg(short, long)]
    pub target: Option<PathBuf>,

    /// 配置文件路径（TOML 格式）
    #[arg(short, long)]
    pub config: Option<PathBuf>,

    /// 日志等级
    #[arg(long, env = "MTIDY_LOG")]
    pub log_level: Option<String>,

    /// 日志格式：text | json
    #[arg(long)]
    pub log_format: Option<LogFormat>,

    /// 日志输出文件路径
    #[arg(long)]
    pub log_file: Option<PathBuf>,

    /// 试运行模式
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="true")]
    pub dry_run: Option<bool>,

    /// 跳过去重检查
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="true")]
    pub no_dedup: Option<bool>,

    /// 跳过目标冲突检测（目标存在同名文件时直接加序号，不比较内容）
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="true")]
    pub no_conflict_check: Option<bool>,

    /// 递归扫描子目录
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="true")]
    pub recursive: Option<bool>,

    /// 最大递归深度（0 = 不限制）
    #[arg(long)]
    pub max_depth: Option<usize>,

    /// 是否包含隐藏文件/目录
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="true")]
    pub include_hidden: Option<bool>,

    /// 哈希并行线程数（0 = 自动，手动最多 64）
    #[arg(long)]
    pub threads: Option<usize>,

    /// 显示进度条
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="true")]
    pub progress: Option<bool>,

    /// 导出后输出汇总报告
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="true")]
    pub summary: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LogConfig {
    pub level: String,
    pub format: LogFormat,
    pub file: Option<PathBuf>,
    pub show_progress: bool,
    pub show_summary: bool,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
            format: LogFormat::Text,
            file: None,
            show_progress: true,
            show_summary: true,
        }
    }
}

// ── TOML 配置文件结构 ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct FileConfig {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub logging: LogConfig,
    #[serde(default)]
    pub export: ExportConfig,
    #[serde(default)]
    pub filters: FiltersConfig,
    #[serde(default)]
    pub livephoto: LivePhotoConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GeneralConfig {
    pub recursive: bool,
    pub max_depth: usize,
    pub include_hidden: bool,
    pub threads: usize,
    pub dry_run: bool,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            recursive: true,
            max_depth: 0,
            include_hidden: false,
            threads: 0,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ExportConfig {
    pub no_dedup: bool,
    pub no_conflict_check: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct FiltersConfig {
    pub include_extensions: Vec<String>,
    pub exclude_extensions: Vec<String>,
    pub min_file_size: u64,
    pub max_file_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LivePhotoConfig {
    pub enabled: bool,
    pub match_by_content_id: bool,
    pub match_by_filename: bool,
    pub android_motion_photo: bool,
}

impl Default for LivePhotoConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            match_by_content_id: true,
            match_by_filename: true,
            android_motion_photo: true,
        }
    }
}

impl FileConfig {
    pub fn load(explicit: Option<PathBuf>) -> anyhow::Result<Self> {
        let optional = explicit.is_none();
        let path = explicit.unwrap_or_else(|| PathBuf::from("mtidy.toml"));
        let content = match std::fs::read_to_string(&path) {
            Err(e) if optional && e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            other => other.with_context(|| format!("无法读取配置文件 {}", path.display()))?,
        };
        toml::from_str(&content).with_context(|| format!("配置文件解析失败 {}", path.display()))
    }
}

/// 解析后的最终运行参数（CLI 覆盖配置文件）
pub struct RunConfig {
    pub sources: Vec<PathBuf>,
    pub target: PathBuf,
    pub log: LogConfig,
    pub dry_run: bool,
    pub no_dedup: bool,
    pub no_conflict_check: bool,
    pub recursive: bool,
    pub max_depth: usize,
    pub include_hidden: bool,
    pub threads: usize,
    pub progress: bool,
    pub summary: bool,
    pub filters: FiltersConfig,
    pub livephoto: LivePhotoConfig,
}

impl RunConfig {
    /// 将 CLI 参数与配置文件合并，CLI 优先
    pub fn resolve(cli: Cli) -> anyhow::Result<Self> {
        // 解析位置参数
        let (sources, target) = match (
            cli.positional.len(),
            cli.source.is_empty(),
            cli.target.as_ref(),
        ) {
            // 位置参数：1 个 → target，source = cwd
            (1, true, None) => {
                let target = cli.positional[0].clone();
                let cwd = std::env::current_dir()?;
                (vec![cwd], target)
            }
            // 位置参数：2 个 → source target
            (2, true, None) => {
                let source = cli.positional[0].clone();
                let target = cli.positional[1].clone();
                (vec![source], target)
            }
            // flag 方式
            (0, false, Some(t)) => (cli.source, t.clone()),
            // 混合：有 -s 但没有 -t，且有 1 个位置参数作为 target
            (1, false, None) => (cli.source, cli.positional[0].clone()),
            _ => {
                anyhow::bail!(
                    "请指定目标目录。用法：\n  mtidy <目标目录>\n  mtidy <源目录> <目标目录>\n  mtidy -s <源> -t <目标>"
                );
            }
        };

        let cfg = FileConfig::load(cli.config)?;
        let dry_run = cli.dry_run.unwrap_or(cfg.general.dry_run);
        let mut log = cfg.logging;
        log.level = cli.log_level.unwrap_or(log.level);
        log.format = cli.log_format.unwrap_or(log.format);
        log.file = cli
            .log_file
            .or(log.file)
            .filter(|p| !dry_run && !p.as_os_str().is_empty());
        log.show_progress = cli.progress.unwrap_or(log.show_progress);
        log.show_summary = cli.summary.unwrap_or(log.show_summary);
        ensure!(
            log.level
                .parse::<tracing::level_filters::LevelFilter>()
                .is_ok(),
            "无效日志级别 {}",
            log.level
        );
        ensure!(
            cfg.filters.max_file_size == 0
                || cfg.filters.min_file_size <= cfg.filters.max_file_size,
            "文件大小范围无效"
        );
        let mut run = Self {
            sources,
            target,
            dry_run,
            no_dedup: cli.no_dedup.unwrap_or(cfg.export.no_dedup),
            no_conflict_check: cli
                .no_conflict_check
                .unwrap_or(cfg.export.no_conflict_check),
            recursive: cli.recursive.unwrap_or(cfg.general.recursive),
            max_depth: cli.max_depth.unwrap_or(cfg.general.max_depth),
            include_hidden: cli.include_hidden.unwrap_or(cfg.general.include_hidden),
            threads: cli.threads.unwrap_or(cfg.general.threads),
            progress: log.show_progress,
            summary: log.show_summary,
            log,
            filters: cfg.filters,
            livephoto: cfg.livephoto,
        };
        crate::paths::validate(&mut run)?;
        Ok(run)
    }
}
