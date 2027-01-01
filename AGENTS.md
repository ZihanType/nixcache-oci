# Coding Guidelines and Instructions for Agents

**IMPORTANT:** Always use Simplified Chinese (简体中文) when communicating and providing explanations.

## Rust 规范要求

- **目录结构与模块系统**:
    - **禁止使用 `mod.rs`**: 严格遵循 Rust Edition 2018 推荐的目录结构（即项目应使用 `name.rs` 配合 `name/` 文件夹的形式，而非 `name/mod.rs`）。
- **版本与特性**:
    - 本项目采用 **Rust Edition 2024**。CI 和发行工作流统一使用 Rust `stable` 工具链。
    - 在编写代码时，请充分利用新特性并严格遵循 Edition 的相关要求。

## 代码质量要求

- **质量与测试**: 注重代码质量、可测试性和测试覆盖。
- **编码规范**:
    - **禁止长路径**: 禁止在代码中使用全限定命名空间（尤其是以 `crate::` 开头的路径）超过 15 个字符。必须通过 `use` 语句导入后再调用。
    - **cfg属性分组与换行隔离**: 所有 `#[cfg(...)]` 内的条件相同的use语句必须放在一起，并且与其他不同条件或不带 `cfg` 的use语句显式使用空行分隔。
    - **禁止在use嵌套导入内使用cfg**: 禁止在 `use {...}` 的 `{...}` 内部使用 `#[cfg(...)]`。

- **数值转换与运算**遵循[显式处理数值转换和算术边界](docs/adr/0042-explicit-numeric-operations.md)。包括测试和常量，禁用 `as` 转换、二元四则及其复合赋值。转换用 `From` 或 `TryFrom`，运行时失败传递类型化错误。按业务边界选择运算方法，核对迭代器和原子累加的溢出行为。

## Rust 类型与错误

以下约束适用于新增和已有的 Rust 代码，包括测试。设计依据见[用类型约束业务值和错误](docs/adr/0041-typed-values-and-errors.md)。

- 已知 JSON 结构用具名类型读写，有限取值用枚举。禁止用 `serde_json::Value`、`json!`、字符串索引或散落的字符串比较表达已知结构和类别。
- **解析而非校验（Parse, don’t validate）**。在输入边界把原始数据解析为满足业务约束的类型。后续接口必须接收解析所得的值、其借用或由它派生的类型。禁止丢弃解析结果后继续把原始输入当作有效业务值使用。
- 对必须由后续流程使用的解析结果和状态转换结果类型标注 `#[must_use]`。禁止用 `let _ =`、无意义的绑定或 `drop` 绕过。需要逐字节验签或诊断时，将原文与解析结果绑定保存。权限、可见性和有效期等外部条件在操作时重新核对。
- 原始接收类型仅在解析模块内表达外部协议允许的状态。拒绝重复 JSON 键、冲突参数和无效的显式输入。只有缺省参数可使用默认值。
- 不同业务身份使用不同类型，业务调用全程传递这些类型。只在序列化、系统调用和第三方接口等边界提取底层值。
- 类型的每个实例都必须满足该类型的约束。优先选用能表达约束的标准类型和枚举。其余使用私有字段和 `TryFrom`、`try_new` 等受校验的构造入口。反序列化、默认值、转换和修改同样必须保持约束。禁止提供绕过校验的公开接口。拒绝用例从原始输入构造。
- 默认复用所属 crate 的主错误枚举。调用方需要穷尽判断更小范围的失败时才单独定义枚举。按业务含义区分变体，仅位置不同的错误共用变体，运行时上下文用字段表达。区分错误场景的 `match` 显式列出变体。禁止通过字符串、兜底变体、`Box<dyn Error>`、`anyhow::Error`、`BoxedError2` 或 `ViaRoot` 抹去业务错误类别。
- 按[错误传播决策](docs/adr/0043-error-propagation.md)统一使用 `error2`。创建、转换及每次跨函数传播各记录一次位置。跨错误类型转换在调用处显式使用 `.context(...)` 或 `.with_context(...)`，禁止为错误类型实现 `From` 让裸 `?` 隐式转换。同型传播用 `.attach()`，包括异步调用和尾返回。创建或转换已记录本次位置时不再追加。纯判断返回 `bool`，禁止为此构造错误再转为布尔值。仅取成功值的可选查询不追加位置，禁止 `.attach().ok()`。需要区分未命中和失败时返回 `Result`。保留具体来源，包装前排除敏感信息。持久化分类从业务错误穷尽映射，传播链文本仅供排查。
- 函数、方法和 trait 声明默认不直接返回 `Option<T>`。确实需要时，用函数自己的文档行写明 “`None` 表示……”，说明为何不需要另报错误。可能失败的查询使用 `Result<Option<T>, E>`。不得用别名隐藏返回类型。使用 `Result::ok` 时仅允许在单次调用所在的语句上用 `#[expect(clippy::disallowed_methods, reason = "...")]` 说明理由，不得用通用函数替代。
- 仅当外部程序缺少结构化错误接口时，允许适配层识别固定短语并立即转为枚举。优先使用结构化错误、系统错误码和退出码。
- 独立校验和只读操作尽量收集全部失败。依赖未满足或继续执行可能产生副作用时及时停止。完整保留已观察到的错误及列表，在本地诊断和加密诊断中逐项显示。公开 CI 只展示明确允许的字段。工具持有的凭据和私钥禁止进入日志。外部原始输出按敏感数据处理，仅可原样加密保存，不依赖通用文本脱敏。
- 命令文本、进度、提示和诊断使用[专用输出宏](crates/nixcache-core/src/output.rs)，按[可见性约定](docs/adr/0043-error-propagation.md#诊断和处理)选用。禁止在业务代码中直接打印或重复填写输出目标。

## 参数传递

业务参数由调用方显式传入，入口统一解析，内部按职责传递类型化参数。可选参数的默认值集中在定义处。环境变量仅用于对接外部平台和工具，业务逻辑不得从进程环境补值。凭据只传来源，禁止将秘密值写入命令行。

## Rust 依赖管理

- 依赖统一在根 `Cargo.toml` 的 `[workspace.dependencies]` 中声明版本或路径。每项都设置 `default-features = false`，根清单不启用功能。
- 成员使用 `依赖名 = { workspace = true }` 继承依赖，按需补充 `features` 和 `optional`。同一规则适用于开发、构建和平台专用依赖。
- 更新时同步维护 `Cargo.lock`，运行 `python3 test/test-workspace-deps.py`。编译原生 `nixcache`，单独运行 `cargo nextest run --locked -p nixcache-ghcr`，避免工作区合并功能后掩盖单个成员缺少的功能。

## 发行与文档

本仓库更新频繁，不为旧版本保留兼容入口。代码、注释和使用文档只描述当前支持的行为及面向未来的约束，版本变更历史由 Git 提交记录。

面向 AI 的领域文档、架构决策、规格和工单保留仍有参考价值的设计理由、方案取舍、验收依据和执行上下文。及时清理失效的决策和重复的过程记录，明确区分当前约束与历史背景。历史操作授权不得沿用。

## 验证方式

本机可执行 Rust 的格式化、Clippy、测试和构建。Nix 和其他平台的验证在 GitHub Actions 执行。工作流统一使用 `cachix/install-nix-action` 安装 Nix。

允许推送临时分支和临时提交，在临时分支运行 CI。验证成功后，先把全部临时提交合并为一份完整改动，再按独立目的拆分为可单独审查、验证和回退的原子提交。每项功能与对应的测试和文档一同提交。确认最终文件树与通过验证的版本一致后，将全部正式提交推送到 main 并清理临时分支。相关测试方法见 [README](README.md#本地验证)。

临时验证分支可以更新自己的 GitHub Actions 缓存。清理分支时，先确认该分支的工作流已结束，再用 `gh cache list --ref refs/heads/<临时分支>` 核对范围。用 `gh cache delete --all --ref refs/heads/<临时分支> --succeed-on-no-caches` 清理该分支的缓存并复查，不得省略完整 ref 或清理其他分支。

## 按需阅读索引

Nix 二进制缓存采用单一上下文。探索代码前，按[领域文档规则](docs/agents/domain.md)阅读共用的[术语表](GLOSSARY.md)，再按任务查阅相关[架构决策](docs/adr/)。遇到相互冲突的记录，核对当前实现和决策的适用范围，指出具体冲突。

| 任务                                       | 优先阅读                                                                                                                                            |
| ------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| 设计 Rust 类型、解析数据或处理错误         | [业务值和错误的类型约束](docs/adr/0041-typed-values-and-errors.md)、[显式传参](docs/adr/0040-explicit-inputs.md)                                     |
| 调整错误分类、传播或诊断交付               | [错误传播决策](docs/adr/0043-error-propagation.md)、[三仓迁移规格与工单](.scratch/error-propagation/spec.md)                                       |
| 修改 CLI、Action 输入、凭据来源或 Nix 包装 | [显式传递业务参数](docs/adr/0040-explicit-inputs.md)、[工具和 Action 的分工](docs/adr/0004-own-cache-operations-and-actions.md)                     |
| 配置缓存目标、初始化或删除缓存包           | [GHCR 与包归属](docs/adr/0008-ghcr-only.md)、[初始化](docs/operations.md#初始化缓存包)、[整包删除条件](docs/operations.md#明确要求销毁整个缓存包时) |
| 捕获构建结果、收尾补漏或判断免传           | [捕获范围](docs/operations.md#捕获构建结果)、[官方签名与同派生输出](docs/adr/0006-verify-official-substitutes.md)                                   |
| 统一发布、验收或重试                       | [生产索引和账本的提交](docs/adr/0038-return-to-ghcr-publication.md#空包初始化与提交)、[发布与验收](docs/operations.md#发布与验收)                   |
| 修改路径清单、隔离故障、重建索引或回收归档 | [按路径保存 narinfo](docs/adr/0039-store-narinfo-per-path.md)、[故障恢复](docs/recovery.md)、[查询与回收](docs/operations.md#查询与回收)            |
| 接入个人代理或 Nix 项目                    | [个人设备](docs/operations.md#个人设备)、[Nix 接入](nix/README.md)                                                                                  |
| 分析缓存复用、上传量或存储占用             | [历史报告](docs/operations.md#历史报告)、[构建观测](docs/operations.md#构建观测)、[存储盘点](docs/operations.md#存储盘点)                           |
| 更新依赖、构建或发行工具                   | [依赖更新](docs/releases.md#依赖更新)、[本地验证](README.md#本地验证)、[验证与发布顺序](docs/releases.md#验证与发布顺序)                            |

### 规格与工单

规格和工单以 Markdown 保存在 `.scratch/<feature>/`。创建、领取或更新工单时查阅[工单规则](docs/agents/issue-tracker.md)。普通工单的 `Status` 使用[五个默认分诊标签](docs/agents/triage-labels.md)。

落实“解析而非校验”时，按[规格和分项工单](.scratch/parse-domain-values/spec.md)核对已复现的反例、现有保护和验收条件。[附件密钥读写工单](.scratch/parse-domain-values/issues/01-artifact-key.md)仅记录历史凭据库实现。

接续纯 GHCR 统一发布工作时，先读[规格](.scratch/platform-publication/spec.md)和[当前方向](.scratch/platform-publication/decisions.md#当前方向)，再按任务核对工单中的前置条件、验收结果和待办。

- 生产切换和个人代理验收见[工单 13](.scratch/platform-publication/issues/13-production-cutover.md)。
- 七轮构建性能验收见[工单 14](.scratch/platform-publication/issues/14-measure-seven.md)。
- 三日观测和取消付费条件见[工单 15](.scratch/platform-publication/issues/15-observe-and-cancel.md)，复核[隔离恢复演练证据](.scratch/platform-publication/issues/11-rehearse-migration.md#独立恢复)。
