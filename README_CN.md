# Muffin-Tidy

[English](README.md)

需要长期保存原件、筛选决定和历史版本时，可另行构建 [本地图库与脱机恢复工具](crates/tidy-catalog/README.md)。常规 `mtidy` 仍只执行目录整理。

请将导出目录和日志放在图库及快照之外。从 v0.2.0 起，`mtidy` 会检查目标、生成的年月子目录及其上级目录中的 `.muffin-root` 和 `bootstrap.json`，避免误写受管文件。

用 Rust 编写的跨平台媒体文件整理命令行工具。

扫描源目录中的照片和视频，智能识别 iOS 实况照片与 Android 运动照片，通过内容哈希去重，并将文件按日期目录结构复制到目标位置 — **绝不修改源文件**。

## 功能特性

- 按拍摄日期整理照片和视频（`YYYY/MM/类型-YYYYMMDDHHmmss-nn.ext`）
- 从图片 EXIF 或视频容器获取拍摄时间，缺失时回退到文件时间
- 通过 `ContentIdentifier` 识别并配对 **iOS 实况照片**（HEIC/JPEG + MOV）
- 通过 XMP 元数据识别 **Android 运动照片**（JPEG 内嵌视频）
- SHA-256 内容去重 — 自动跳过完全相同的文件
- 试运行模式 — 预览操作计划，不执行任何复制
- 仿 Spring Boot 风格的彩色结构化终端日志
- 进度条与汇总报告
- 基于 Rayon 的并行哈希计算

## 支持格式

**图片：** JPEG、PNG、GIF、BMP、TIFF、HEIC/HEIF、WebP，以及各品牌 RAW 格式（CR2、CR3、NEF、NRW、ARW、DNG、ORF、RW2、RAF、PEF、RWL、SRW……）

**视频：** MP4、MOV、AVI、MKV、3GP、MPEG、WebM、WMV、FLV、MTS/AVCHD……

**实况照片：** iOS 实况照片对、Android 运动照片

## 安装

```bash
cargo install --path .
```

或手动构建：

```bash
cargo build --release --locked
# 二进制文件位于：target/release/mtidy
```

需要 Rust 1.85+。

## 使用方法

```bash
# 一个位置参数指定目标，源目录默认为当前工作目录
mtidy ../output --dry-run

# 两个位置参数依次指定源和目标
mtidy ./photos ./output

# 也可以显式使用选项
mtidy --source /path/to/photos --target /path/to/output

# 多个源目录
mtidy --source /path/a --source /path/b --target /path/to/output

# 试运行（不复制文件）
mtidy --source ./photos --target ./output --dry-run

# 设置日志等级
MTIDY_LOG=debug mtidy --source ./photos --target ./output

# JSON 格式日志
mtidy --source ./photos --target ./output --log-format json
```

## 安全与退出状态

源与目标目录不可重叠。源内隐藏条目默认跳过，显式选中的源目录不受其上级目录名称影响。每个新文件写入同目录临时文件，读回核对 SHA-256 后无覆盖落位。双文件实况以图片时间分配同一序号，已有一半且内容相同时可补齐另一半。中断后请保留原件并用原参数重试，检查未完成实况组。

支持删除挂起标记的 Windows 文件系统可在进程强停后回收未提交的暂存文件。其他文件系统、断电或落位前清除标记的短暂窗口仍可能留下 `.mtidy-*.partial`。程序不会扫描并删除这些文件。归档年份必须在 0001–9999 内，拍摄时间异常时回退到文件修改时间，修改时间也越界时报告扫描错误。

多个源会先按路径去重，再统一尝试实况配对。目标中的同名 XMP、JSON 等侧车文件会原样保留。只有侧车而没有媒体文件时，该序号仍视为已占用。

同目录同名图片和 MOV 仅在视频轨道有效且时长不超过 5 秒时按文件名配对。标识精确匹配时仍须包含可识别的视频轨道。安卓运动照片还须有有效的 XMP 偏移和 MP4 文件头。

隐藏项包括点号开头的名称及 Windows 隐藏属性。空文件会报告扫描错误。导出前后复核长度与修改时间，对跳过项再核对内容。批内按整组哈希去重，目标侧只比较同一时间戳命名下的候选组。JSON 汇总独立于日志级别，可用 `--summary=false` 关闭。

日志路径需位于源目录外且尚未存在。预演仅输出到终端，不创建日志。命令行覆盖同名配置，布尔值可用 `--recursive=false`、`--progress=false` 等方式关闭。配置无法解析时终止，避免意外使用默认值。

返回码 0 表示处理完成（含已存在和筛选排除），1 表示部分失败，2 表示参数错误或完全失败。

## 输出目录结构

```
output/
└── 2024/
    └── 05/
        ├── Img-20240512143022-01.jpg
        ├── Vdo-20240512150000-01.mp4
        ├── Lpo-20240512160000-01.heic   ← 实况照片对
        └── Lpo-20240512160000-01.mov    ← 与上方序号对齐
```

类型前缀：`Img`（图片）、`Vdo`（视频）、`Lpo`（实况照片 / 运动照片）

## 参数说明

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `-s, --source` | 位置参数或当前目录 | 用选项指定源目录时可重复传入 |
| `-t, --target` | 位置参数或显式指定 | 使用源目录选项时建议同时使用此选项指定目标 |
| `-c, --config` | `mtidy.toml` | 配置文件路径 |
| `--dry-run` | false | 仅预览，不复制 |
| `--no-dedup` | false | 跳过批次内去重 |
| `--no-conflict-check` | false | 同名时不比较内容，直接另取序号 |
| `--recursive` | true | 递归扫描子目录 |
| `--max-depth` | 0（不限） | 最大递归深度 |
| `--include-hidden` | false | 包含隐藏文件/目录 |
| `--threads` | 0（自动） | 哈希计算自动最多 4 个线程，手动指定最多 64 个 |
| `--log-level` | info | error / warn / info / debug / trace |
| `--log-format` | text | text / json |
| `--log-file` | — | 同时输出日志到文件 |
| `--progress` | true | 显示进度条 |
| `--summary` | true | 输出汇总报告 |

## 配置文件

```toml
[general]
recursive = true
max_depth = 0
include_hidden = false
threads = 0
dry_run = false

[logging]
level = "info"
format = "text"
file = ""
show_progress = true
show_summary = true

[export]
no_dedup = false
no_conflict_check = false

[filters]
include_extensions = []
exclude_extensions = []
min_file_size = 0
max_file_size = 0

[livephoto]
enabled = true
match_by_content_id = true
match_by_filename = true
android_motion_photo = true
```

## License

MIT
