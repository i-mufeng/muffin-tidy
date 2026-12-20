# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## 项目概述

Muffin-Tidy (`mtidy`) 是一个 Rust 跨平台 CLI 媒体文件整理工具。扫描源目录中的图片/视频，智能识别 LivePhoto，按日期分类，SHA-256 去重，复制到目标目录。

**核心原则：绝对不修改、移动或删除源路径的任何文件。**

## 常用命令

```bash
# 构建
cargo build                          # 开发构建
cargo build --release                # 发布构建（LTO + strip）

# 测试
cargo test                           # 运行所有测试
cargo test -- --nocapture            # 带标准输出
cargo test format_test               # 运行单个模块测试

# 运行
cargo run -- <目标目录>               # 最简用法（源=当前目录）
cargo run -- <源目录> <目标目录>       # 指定源和目标
cargo run -- -s <源> -t <目标>        # flag 方式
cargo run -- <源> <目标> --dry-run    # 试运行
MTIDY_LOG=debug cargo run -- <源> <目标>   # 调试日志

# 按锁文件运行完整测试
cargo test --locked --all-targets
```

## 架构

数据流：`main → config → scanner → dedup → export`

```
src/
├── main.rs          CLI 入口，流程编排，汇总报告输出
├── config.rs        CLI 参数(clap derive) + TOML 配置合并，RunConfig 为最终运行参数
├── paths.rs         规范化路径、检查目录重叠与重定向
├── scanner.rs       walkdir 递归扫描 → 格式过滤 → 时间提取 → LivePhoto 配对
├── media/
│   ├── mod.rs       MediaFile/MediaType/TimeSource 核心类型定义
│   ├── format.rs    扩展名匹配识别（IMG_EXTS/VDO_EXTS 常量表）
│   ├── metadata.rs  nom-exif 提取拍摄时间（图片 EXIF 或视频容器时间，回退文件时间）
│   └── livephoto.rs XMP 解析：Android Motion Photo 识别 + iOS ContentIdentifier 读取
├── dedup.rs         rayon 并行 SHA-256 哈希计算与源版本复核
├── export.rs        按组去重与冲突规划，回读校验、无覆盖落位并保留时间戳
└── logger.rs        自定义 tracing Layer，Spring Boot 风格终端彩色日志
```

### 关键设计决策

- **CLI 用法**：支持位置参数（`mtidy <target>` 或 `mtidy <source> <target>`）和 flag 方式（`-s`/`-t`），多个源使用 -s 指定
- **配置文件**：默认 `mtidy.toml`，CLI 参数优先级高于配置文件
- **时间提取**：`nom-exif` 读取图片 EXIF 和部分视频元数据，每次限制读取 8 MiB。QuickTime 家族按容器边界读取 creationdate 和 mvhd v0/v1，视频时间转换到本地时区
- **LivePhoto 配对**：两策略 — ① ContentIdentifier（Apple MakerNote 17、EXIF 0x9999、XMP apple-fi:Identifier 和 MOV 对应标识）② 文件名回退（同目录同名 图片+.mov）
- **去重**：导出前计算 SHA-256，自动模式最多 4 个线程，可用 --threads 覆盖
- **目标路径格式**：`{target}/{yyyy}/{MM}/{Type}-{yyyyMMddHHmmss}-{nn}.{ext}`，扩展名强制小写
- **Live Photo 序号对齐**：配对的图片和视频共享同一序号
- **路径处理**：所有已存在的上级路径使用 `std::fs::canonicalize()`，仅在展示时简化 Windows 前缀
- **进度条**：日志通过 `pb.println()` 输出以配合 indicatif 进度条
- **nom_exif 噪音抑制**：logger filter 中硬编码 `nom_exif=error` 抑制未知 tag 的 WARN

### 错误处理

- 单文件错误 → `ERROR` 日志后跳过，继续处理
- 不可恢复错误 → `anyhow::bail!` 退出
- 退出码：`0` 成功，`1` 部分成功，`2` 完全失败

### 依赖要点

| 依赖 | 用途 |
|------|------|
| `nom-exif` | 图片 EXIF + 视频容器元数据统一读取 |
| `quick-xml` | 解析 JPEG APP1 中的 XMP 属性与动态照片偏移 |
| `tempfile` | 目标同目录暂存，无覆盖落位 |
| `rayon` | 并行哈希计算 |
| `filetime` | 复制后保留源文件 mtime/atime |
| `dunce` | Windows 路径展示简化 |
| `owo-colors` | 终端彩色输出（supports-colors feature） |
| `indicatif` | 进度条 |

### 测试

- 单元测试：各模块内 `#[cfg(test)]`，`format_test.rs` 作为独立测试模块
- 集成测试：`tests/integration_test.rs` 和 `tests/safety.rs` 通过运行编译好的 `mtidy` 二进制验证端到端行为
- 测试覆盖：格式识别、路径生成、序号递增、去重、干运行、源文件不变性
- CI 支持手动运行 7 个目标的测试与构建（Linux GNU、musl、ARM64，macOS Intel、ARM64，Windows x64、ARM64）。仅推送与 Cargo.toml 版本一致的 `v*` 标签才会发布。

### 日志格式

```
{timestamp}  {LEVEL}  {icon} --- [{target}] {module} : {message}  {key=value}
```

使用 `tracing` 自定义 Layer 实现，颜色通过 `owo-colors` 渲染。日志级别图标：`✅ INFO` `⚠️ WARN` `❌ ERROR` `🔍 DEBUG` `🔬 TRACE`
