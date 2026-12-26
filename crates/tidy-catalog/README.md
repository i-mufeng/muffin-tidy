# 本地图库和脱机恢复

`tidy-catalog` 提供桌面端与 `mtidy-library` 共用的本地图库。无需 GPU、网络或 Immich。常规 `mtidy` 命令和发布包保持原有用途，单独构建图库工具。

```sh
cargo build --locked --release -p tidy-catalog --bin mtidy-library
cargo test --locked -p tidy-catalog --all-targets
```

使用 `target/release/mtidy-library`，Windows 追加 `.exe`。先用可丢弃副本试跑。每个操作串行执行，打开桌面图库时先关闭该会话再用命令行访问同一库。

## 接收与筛选

提前创建互不包含的空目录。示例中 `INDEX` 是本机索引目录，`MEDIA` 是受管原片目录，`SOURCE` 是来源的绝对路径。原片卷须支持同卷硬链接和独占锁。保留两个根的隐藏标记，避免将活动数据库放在同步文件夹中。

```text
mtidy-library init INDEX MEDIA
mtidy-library inventory INDEX MEDIA SOURCE --operation-id scan-01
mtidy-library items INDEX MEDIA BATCH_ID 0 100
mtidy-library receive INDEX MEDIA SOURCE BATCH_ID --operation-id receive-01
mtidy-library assemble INDEX MEDIA BATCH_ID
mtidy-library page INDEX MEDIA
mtidy-library stats INDEX MEDIA
```

用盘点结果的 `batch_id` 替换 `BATCH_ID`，先核对枚举完整性、候选数、错误、排除项和空间估计。默认排除隐藏和未知项，桌面端可显式勾选接收。所有决定只影响筛选，不会清理来源或原件。盘点或接收不完整时读标准输出中的逐批结果，用 `batches` 和 `items` 定位问题。丢失响应可原样重用操作 ID，修复故障后重试剩余项要换新操作 ID。已复制内容在组装前也能封入快照。

`page` 的可选查询文件是 UTF-8 JSON，例如 `{"filter":"review","sort":"oldest","limit":48,"offset":0}`。用 `confirm INDEX MEDIA review-01 revisions.json` 确认待匹配组或合并，输入是含 `asset_id`、`asset_rev`、`decision_rev` 的对象数组。先核对成员，缺件须先补齐。用 `decide INDEX MEDIA edit-01 changes.json` 提交决定，数组中每项另加 `action`，如 `select`、`reject`、`restore` 或 `rate`（附 `rating`，0–5）。每次处理返回的逐项冲突，再用最新修订。

`plan INDEX MEDIA TARGET request.json --operation-id plan-01` 可预演。例 `{"scope":"selected","representation":"originals","query":{"filter":"all"}}`。全查询用 `all`，跨页指定项用 `checked` 并附同名修订数组。默认建议交付完整组，`primary` 只交付主表示。核对每项映射后执行 `deliver INDEX MEDIA PLAN_ID DIGEST --operation-id export-01`。遇到变化保留已成功项，核对错误后重新预演。非零退出或没有结果时请勿假定已完成。

## 两种脱机恢复路径

```text
mtidy-library snapshot INDEX MEDIA EMPTY_BACKUP --operation-id snapshot-01
mtidy-library verify BACKUP DIGEST
mtidy-library restore BACKUP DIGEST NEW_INDEX NEW_MEDIA
mtidy-library restore BACKUP DIGEST OTHER_INDEX OTHER_MEDIA --json-only
```

每代选择另一块物理盘上的独立空目录，单独保管返回的 `digest`、`generation_id` 和所用工具版本。目录里有明文原件、来源路径、SQLite 副本、逐表 JSONL 与引导文件。上云前须另行加密元数据和原件。待封存计数反映本地封代进度，无法证明设备独立、当前仍可读或异地成功。

常规核验要求 `bootstrap.json`、`catalog.sqlite`、`library.jsonl` 和清单中的全部原件同时有效，恢复时按已核对的 JSONL 重建业务数据。仅数据库损坏或丢失时可用 `--json-only`。两条路径均要求可信的外部摘要，保留原库 ID、来源、历史版本、决定和评分，生成新实例和根标识。旧任务、导出计划、撤销指针与备份进度不会生效。恢复中断时保留现场，换新空目录重试，通过内容与状态对账后重新备份。恢复或异地回读取证前始终保留原始来源。

设置 `MTIDY_SECOND_DISK_TEST` 指向另一块盘的可写测试目录后，运行 `cargo test --locked -p tidy-catalog --test offline -- --nocapture`，可在该目录下自动创建临时快照并验证恢复。测试只操作自建的临时子目录。

## 图库格式 v4

新库使用 v4。v1–v3 需明确确认升级。先用旧程序在独立磁盘封存完整快照并另存摘要，然后关闭其他客户端。

```text
mtidy-library probe-upgrade INDEX MEDIA
mtidy-library upgrade INDEX MEDIA PLAN_DIGEST
```

第一步只读。返回 `null` 表示无需升级，否则核对版本、图库 ID 和变更序号，将返回的 `digest` 传给第二步。确认后程序先在索引目录生成并独立核验 `migration-v*-before.sqlite`，再在事务中迁移。该副本仅含索引，不含原片。失败时保留现场和副本，停止写入并检查磁盘。旧程序无法打开 v4。回退请用旧程序将升级前的完整快照恢复到新目录，保留升级后的库以核对增量。v4 可核验并还原 v2、v3、v4 快照。

## 离线候选与评测

P9 的可选语义特征、缓存受理与 B/S/L 对照见[离线对照记录](SEMANTIC.md)。

交互入口在桌面端。Rust 调用方可在展示建议前从中性浏览结果构造 [TrialPlan](src/analysis/trials.rs)。每个真实组是一条版本清单，`events` 可为空或与组数相等，相同编号合并拍摄事件，不能解除系统已有的关联。训练组必须恰好两张。开发集标注封存后可冻结一次 CPU 基线，测试集在冻结个人候选前保持封存。先看推荐再打分只作为辅助反馈。升级前的历史曝光无法还原，旧模型停用并需重新评估。

[候选](src/analysis/shortlist.rs) 使用现有评分，保留未评分成员。跨页明确范围只投影勾选成员。返回建议前先记录展示，`exposure_seq` 独立于 `change_seq`，备份还要比较 `charge_seq`。快照包含人工分组、事件、偏好和已封存的报告。恢复后无法获知截止时间之后的展示，旧事件不可用于新盲评，未完成试验失效。合成基线在 [vision-v1](../../tests/fixtures/vision-v1/)。

下列能力通过 Rust 库和桌面端提供，原有 `mtidy` 和 `mtidy-library` 命令行参数不变。

| 模块 | 行为和限制 |
| --- | --- |
| [publish](src/publish.rs) | 仅执行经过计划、确认并仍然有效的精选子集。核对绑定、成员、版本、摘要及回执。网络传输、凭据和允许的类型由原生适配器提供。恢复后保留历史，旧授权失效 |
| [analysis](src/analysis.rs) | 为静图生成可重建的本地建议，人工覆盖、偏好记录进入快照。盲评按事件与训练隔离，启用候选模型需另行确认 |
| [protection](src/protection.rs) | 按目的地冻结、加密、回读并验证独立代次。Restic 0.20.0 由宿主显式提供。离线恢复需要另存引导、摘要及密钥。远端可读性和物理盘独立性各自核验 |
| [inbox](src/inbox.rs) | 仅按本次授权检查同步目录，核验完成清单、文件集合及逐件内容后登记批次回执 |
| [intake::portable](src/intake/journal/portable.rs) | 记录设备枚举及逐项接收结果。重连重新授权，保留所有来源。设备回调不能替代手机端原件核验 |

可运行 `cargo test --locked -p tidy-catalog --all-targets` 复测模拟传输、重启、迁移、回执重放和 JSONL 恢复。涉及独立物理盘或本地隔离 HTTPS 服务的测试单列，缺少对应环境时不会报告外部目标已验证。备份中包含私密的来源及目标信息，请保护整个备份目录。

## 本地个人排序与静态第二意见

[个人学习](src/analysis/personal.rs)只接收已封存的显式训练对。规则分支要求至少 30 个独立事件、100 对。语义分支要求 100 个事件、500 对和同一契约的归一化特征。先用 `preference_inputs(false)` 准备 CPU 分析，不展示推荐。用 `preference_prepare`、`Training::fit`、`preference_finish` 在原生边界外完成拟合计算，也可同步调用 `preference_fit`。语义模型会同时拟合同样本技术对照。两者都只创建未激活候选。

[生命周期](src/analysis/preference.rs)以图库实例、模型键、明确看到的报告摘要与当前业务序号绑定切换。只有真正的独立留出资料才能用于正式验收。确认后 `preference_test` 一次性消耗所有有效静态测试事件，成功保存成绩后不能重跑。启用使用独立测试的新摘要，调用 `preference_activate`。一次只允许一种排序源。非 CPU 的 S03 需先手动回滚。新样本仅提示可更新，撤回依赖或混入其他事件会使相关结果失效。重建图库不恢复模型，旧快照中的未消费测试事件作废。

[融合](src/analysis/fusion.rs)只对同一批静态候选计算第二意见。双图并列，三四张可看模拟融合。它没有发送、写入决定或发布的权限。[评估](src/analysis/validation.rs)按事件配对重采样，单独提供冻结候选消融和独立计时实验。合成用例见 [个人排序](tests/preference.rs) 和 [分析至恢复](tests/vision_chain.rs)。
