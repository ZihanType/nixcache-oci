# 工具发行与消费

发行产物包括三个平台的 `nixcache`。稳定标签指向包含已验证产物清单的提交，`release-manifest.json` 的 `version` 记录编译这些产物的源码提交。

## 变更记录

### v14.0.3

从 v14.0.2 升级时，等旧任务结束后将通用 Action 和原生工具固定到同一版本。沿用现有缓存包、生产索引和上传时间账本，无需重新初始化。

- 构建前，代理将已选派生声明的其余输出记为候选，仅限登记时已知完整路径的输出，不主动构建。收尾时须确认同一派生中已实现的选定输出直接或间接引用了候选，且候选已在本机实现、完整路径与登记值精确匹配。
- 优先复用当前私有条目。已有可信官方证明的候选免传。缺证时只向 `cache.nixos.org` 发送路径哈希，核实官方签名和完整指纹后免传。只有官方明确返回 HTTP 404，代理才可为符合上述条件的候选签名并补传到私有缓存。超时、响应无效、内容冲突或路径被隔离都会阻止签发平台回执。其他图外依赖即使收到 404 也不能私有签名或上传。

### v14.0.2

从 v14.0.1 升级时，等旧任务结束后将通用 Action 和原生工具固定到同一版本。沿用现有缓存包、生产索引和上传时间账本，无需重新初始化。

- 收尾时若 Nix 闭包查询失败，构建代理会同时核实登记路径和按派生及输出名离线预演得到的路径，避免漏掉本轮选定且已实现的固定输出。仅依赖成功时，未实现根的预演路径只作为失败证据保留，不纳入捕获集合。代理仍会拒绝用构建报告中的其他路径替换选定输出。
- 受信 CI 收尾时，只向 `cache.nixos.org` 发送已登记产物实际引用、缺少可信证明的图外运行依赖的路径哈希。完整指纹及官方签名一致才免传。图外路径不得私有签名或上传，缺证、隔离或冲突仍会阻止该平台签发回执。
- 加密捕获诊断按取证失败原因保留逐项路径和计数，另列图外补查成功的路径。开启观测后，可从加密平台样本和回执对照成功补查的依赖。

### v14.0.1

从 v14.0.0 升级时，等旧任务结束后将通用 Action 和原生工具固定到同一版本。沿用现有缓存包、生产索引和上传时间账本，无需重新初始化。

- 后台永久拒绝某条路径或收尾时发现同路径内容冲突后，即使引用它的产物已经上传，代理也能继续为独立路径补漏。捕获集合中仍有路径未通过核验时，代理拒绝签发该平台的构建回执。
- 捕获失败时，加密诊断记录后台拒绝、索引刷新与归档读取的底层错误链、GHCR 读取和导出各自的重试决定、受影响的路径数量和后续补漏结果。

### v14.0.0

- 构建代理登记固定输出时，若派生详情只提供哈希，就按派生和选定输出名在本机离线预演。登记路径与预演不一致时拒绝启动，尚未实现的预演路径不能进入回执。
- 构建期间向私有 GHCR 上传归档和路径清单。每个平台交付加密回执，统一提交分片索引和上传时间账本。增量或完整验收与上传、复用报告并行，共用冻结的发布记录。
- 个人代理只需独立的 GHCR 只读 PAT 和缓存签名公钥。支持固定快照、无交互读取凭据、分段下载和断点续传。存储盘点也直接核实 GHCR 生产快照。
- 单台 Linux Runner 可从路径清单重建索引并统一续期三天。私有归档故障按共享正文或单独清单隔离，回收保护所有平台的有效引用。
- 移除 Worker、D1、设备注册、旧元数据备份、复用登记模式和 Cloudflare 用量统计。旧部署须先按[首次切换](adr/0038-return-to-ghcr-publication.md#首次切换)执行独立迁移和双平台完整验收。仅一次性导出调用 v13.0.4，不能直接用新工具重置旧包。

### v13.0.4

从 v13.0.3 升级时排空旧任务，完成同轮独立备份后同步更新原生工具、Worker 和通用 Action。无需新增迁移，保留现有索引、归档和设备授权。

- 每批本机离线预演最多 512 个派生输出选择器，参数合计不超过 64 KiB。最多两批并行，逐批核对派生、输出名、返回路径和本次已实现集合。
- 复用和补漏分别优先处理已就绪且有最长后续引用链的路径。依赖门、环外放行条件、预检与发布并发上限均保持不变。

### v13.0.3

从 v13.0.2 升级时排空旧任务，完成同轮独立备份后同步更新原生工具、Worker 和通用 Action。无需新增迁移，保留现有索引、归档和设备授权。

- 本机预登记在队列有空位后继续处理原批剩余路径，优先响应新产物通知和排空。
- 收尾时无当前私有条目且签名内容一致的官方路径按依赖就绪顺序共用复用预检窗口。补漏统计、图外只读限制和全部授权核验保持不变。
- 后台排空后最多同时预检八批复用元数据。每批仍最多六项，保留构建期间原有窗口和新产物传输、发布并发。

### v13.0.2

从 v13.0.1 升级时排空旧任务，完成同轮独立备份后同步更新原生工具、Worker 和通用 Action。无需新增迁移，保留现有索引、归档和设备授权。

- 代理收尾时分批离线预演派生图中未列路径的选定输出，逐项核对派生、输出名、路径和本轮已实现集合。无效或不完整的预演不能签发回执。
- 关轮后分段并行读取生产索引，核对公钥、游标、重叠条目和全部回执，再统一续期。
- 验收按原在途请求上限分别检查正文和受控清单，保留全部独立故障。成功样本另列登记范围、闭包查询、回执传输与原始快照验收分项。

### v13.0.1

从 v13.0.0 升级时排空旧任务，完成独立备份后同步更新 Worker、通用 Action 和原生工具。无需新增迁移，保留现有索引、归档和设备授权。

- 修复图外运行依赖缺少本地签名时，即使已有可复核的官方证明仍不能生成回执的问题。受信构建只按哈希读取现有证明，复验官方签名及完整指纹后才进入复用预检。图外路径仍不能签名或上传。
- 收尾只从本地 Store 获取路径明细，单批查询失败时只拆分该批，其他成功批次无需重新查询。
- 捕获失败时通过加密诊断保留处理阶段和缺口计数，便于区分授权、查询、发布和回执错误。

### v13.0.0

从 v12.0.1 升级时先排空旧工作流，确认本轮独立加密备份可用，再原地应用迁移 0013 至 0020。同步固定通用 Action、Worker 和原生工具，避免混用不同版本的回执和快照。保留现有归档、时间账本和个人设备授权。批量登记回归时用 `nixcache reuse-mode` 切回逐项处理，勿降级到无法识别隔离状态的旧版。

- 私有复用预检在途上限从两批调至四批，每批六项、首项等待上限 5 ms。即时发布保持两批上限。见[云端对照](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/crates/nixcache-worker/README.md#云端登记参数)。
- 应用 D1 迁移 `0020_recovered_faults.sql` 并同步更新工具、Worker 和独立修复工作流，支持[维护结束后手动补建清单](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/recovery.md#重新开放后补建清单)，保留原时间账本和隔离证据。
- 新产物与探针在发布前复用导出时核实的受控清单，完整下载并验签后无需额外 HEAD。修复清单写入成功但按标签不可读时仍可能发布的问题。当前尝试的已有依赖由快照统一核对，旧回执仍在沿用前实际检查归档。
- 管理员可用 [`nixcache reuse-mode`](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/operations.md#在线切换复用登记) 在线查询、关闭和恢复批量登记。先应用 `0018_reuse_policy.sql` 并同步更新 Worker 与工具。
- 整轮取消时使用 `nixcache publish-close --cancel`，拒绝迟到的续期。正常关轮保留未交付回执平台的有效发布和登记，重跑时按原尝试核实旧回执。部署前应用 D1 迁移 `0015_cancel_round.sql`，同步更新客户端、Worker 和收尾 Action。
- [免费额度报告](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/usage.md)按整次运行、尝试和 UTC 日对照匿名阶段成本与 GraphQL 实测。独立验收支持固定截止时间、延迟复查和单独的只读账单核对。部署完成后回读日志、追踪和外发设置。
- 应用 D1 迁移 `0017_archive_restore.sql` 并同步更新原生工具和 Worker 后，受信构建可以[补传确证缺失的正文](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/crates/nixcache-worker/README.md#受信构建补传正文)。重新压缩的不同归档独立发布，原验收快照不变。
- D1 迁移 `0016_dependency_isolation.sql` 将已有和新增的归档隔离扩展到所有平台的直接及间接引用方，按剩余缺口逐步恢复可见性。同步升级 Worker 和原生客户端。代理下载遇到缺失时立即刷新，内存命中期限仍默认 300 秒。
- [独立修复工作流](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/operations.md#独立复核缺失归档)核实加密诊断、原快照及现有归档，隔离共用缺失归档的路径。部署时配置独立的 `NIXCACHE_REPAIR_WORKFLOW_REF` 并应用 D1 迁移 `0014`。
- `nixcache snapshot repair` 验证原正文后自动补建缺失的受控清单。独立修复作业需要 `packages: write`，验收仍只读。补建不发送 NAR，不更改归档身份和保留期限。
- 应用迁移 `0019_snapshot_retry.sql` 并同步升级 Worker、原生工具及工作流，允许相同归档身份恢复后在原冻结窗口内[自动只读复验一次](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/operations.md#修复后自动复验)。新压缩身份须在新一轮构建中验收。
- 构建代理在构建期间批量登记私有复用和官方证明，整轮续期采用已核实的批次。新归档仍即时核实和发布，已有归档在快照验收时集中核对。先应用增量迁移 `0013_reuse_batches.sql`，同步更新原生客户端和 Worker。保留现有条目、归档和设备令牌。
- [独立加密备份](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/recovery.md)保留隔离范围、原始期限和故障依据。恢复时重新核实存活归档和引用，缺失的归档及其引用方保持隔离。旧备份也执行相同检查。同步更新 Worker 与原生恢复工具。
- CI 代理在[登记目标](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/operations.md#登记-ci-构建通知)时核对清单摘要，并行遍历派生图和加载验签索引。复用本机已有路径及已验签的覆盖率基线，分别报告构建前准备总耗时、遍历和加载耗时。
- 两级验收按压缩摘要合并各平台的私有归档，逐路径验签，分别核对正文和受控清单。公开摘要报告检查量、实际下载量和故障分类，加密诊断绑定原快照及故障归档。
- Worker 部署配置保留调用日志和 10% 的请求追踪，隐藏 URL 查询参数。采样设置及核对方法见[运行手册](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/operations.md#worker-日志与追踪)。
- 构建代理在收尾时沿用本轮已核实的私有发布和官方证明，同时检查完整捕获集合。修复归档上传响应丢失且另一平台抢先发布时，本机上传被误计为复用、轻量验收漏下载的问题。
- 增加[构建阶段和远端操作计量](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/operations.md#构建观测与免费额度)。随 Worker 响应汇总 D1 实际查询及读写行，按请求记录 GHCR 清单、正文检查与下载，分列探针之外的上传、补漏与实际复制。缺失计量标未知，无需迁移。

### v12.0.1

- 构建时提前登记本机已验签的官方依赖。收尾按实际运行引用先补齐依赖，允许两批元数据并行提交，减少独立产物的等待。
- 本机新发布的路径即使复用了已有归档，只要构建前未覆盖、收到构建通知且能确认由本机在本次尝试首次发布，也计入可读延迟。复用归档不增加上传量。
- `nixcache usage` 只需账户分析读取权限。D1 存储改用近 24 小时内各库的最新样本，报告列出观测库数和采样时间，实时总量和剩余额度仍未知。
- 从 v12.0.0 升级时同步更新 Action 和工具版本，保留现有缓存包和 D1 数据，无需新增迁移。

### v12.0.0

- 切换到独立的 Rust Worker 和 D1。删除旧 GHCR 分片、Merkle 树、在线索引和账本的读写。停写后按[原名重建手册](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/operations.md#从旧版切换)清空旧包并重新验收，旧云资源保留。
- 原生代理在构建时上传、验签并发布已就绪的闭包，收尾时校验回执和续期。验收通过冻结的原始快照只读重试。个人设备另需元数据只读令牌。
- 发行清单同时锁定工具版本、源码提交和 Worker 包。升级时同步固定 Action、原生客户端、Worker 和迁移的版本。

- 增加 [独立加密备份及受控恢复](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/recovery.md)，两种恢复方式都作废所有旧设备令牌，重签并完成验收后才能开放。
- 分开统计构建前覆盖、同轮跨机复制和重跑复用，记录构建期间的实际上传量、传输重叠和收尾耗时。存储盘点由 D1 与 GHCR 共同核对，`nixcache usage` 独立报告 Cloudflare 账户与项目的免费额度用量。
- `nixcache init` 仅向 GHCR 写入固定空标记。初始化和发布都要核实包归属、私有可见性和匿名拉取遭拒。关闭 `NIXCACHE_REQUIRE_PRIVATE` 不能跳过写入保护。
- 原名重建的 `delete-package --dry-run` 在本机列出版本和标签。执行时必须提供同一份预览的确认值，目标或范围变化时停止，空包跳过删除。

### v11.1.0

- 临时代理自动复用与发行清单匹配的本地程序。修复 Flake 插值后找不到相邻脚本、临时端口冲突和重试重复登录的问题。
- 个人代理按命令隔离构建前检查。索引或归档校验失败时禁止降级，完整响应提前结束也会报错。`--private-only` 故障时只允许重试或退出。
- 注销时同时报告凭据、会话和残片清理结果。CI 的传输策略、存储格式和签名不变。

### v11.0.0

- Home Manager 的临时代理命令改为 `nixcache exec-temporary`，对应的脚本为 `nix/exec-temporary.sh`，Flake 导出 `lib.execTemporary`。配置中的临时端口改为 `temporaryPort`。
- 凭据选择前显示存储方式、已有会话受到的影响和常驻服务的凭据要求。目录模式仍须显式指定闲置保留小时数。
- 原生代理、缓存格式和 CI 传输方式不变。

### v10.0.0

- 个人代理必须明确选择内存或目录模式。目录模式的绝对路径、共享配额和闲置保留小时数不再提供默认值。Home Manager 还需指定 `requireTmpfs`。
- 首次部署支持 `--partial-ttl-hours`。交互时逐项询问，非交互时缺少必要参数会在启动代理前退出。
- CI 保持普通传输。缓存格式与签名不变，无需清空缓存。

### v9.0.0

- Home Manager 提供 `nixcache exec -- 命令` 和 `nixcache bootstrap 参数 -- 命令`。单文件工具仍可用于代理和 CI。源码引导脚本通过 `--config` 接收缓存配置。
- 移除项目发现、实例选择以及系统切换接口。调用方自行确定目标与命令，需要提权或验证常驻服务时显式选择。故障时可通过 `--require` 为仅复制模式指定需要预取的完整闭包。
- 缓存格式、签名、CI Action 和原生程序调用方式不变，无需清空缓存。

### v8.0.1

- 官方归档从已验签元数据读取压缩文件的摘要与大小。直接发起分段请求，遇到源忽略 Range 时复用并校验完整响应。内存盘卸载后回退到进程内存，无法满足的预留不再驱逐可续传的闲置分段。
- 个人代理启动时通过 `--trusted-key` 指定私有签名公钥。Home Manager 和引导命令自动传入。分片或归档读取失败时阻止新构建并询问，内容或签名校验失败时停止。修复全局选项被识别成命令以及临时凭据无法重试的问题。
- 非提权构建会核对目标 daemon 的信任状态。引导和常驻服务统一使用工具自带的发行清单。CI 保持普通传输，存储格式不变。

### v8.0.0

- 提供不固定调用方 nixpkgs 的发行包和 Home Manager 模块。在用户服务启动前可独立引导，日常命令在缓存故障时由用户选择是否继续。

- 个人机器通过本地代理直接读取缓存。加入系统凭据管理、本地认证、分段并发、磁盘续传和手动清理。CI 默认按普通方式传输。
- 移除 Worker 发行产物、配套 Action 和网关统计。缓存存储格式与签名不变，升级无需重建缓存包。使用方需单独安排客户端迁移及旧服务退役。

### v7.3.1

- GHCR 归档和清单的 HEAD 请求在临时断连、超时或网关错误时最多重试两次。保留归档大小、权限和请求预算检查。
- 发布计划准备失败时保存加密未提交凭据。只重跑发布可沿用原回执重新准备，前提是能逐次证明未进入提交。已有计划或发布记录仍只读恢复，旧运行无法追补凭据。无需迁移缓存或重建索引。

### v7.3.0

- 支持从失败构建的目标图捕获已实现的依赖。即使全部系统根失败，仍可发布成功产物，按原始快照检查签名、私有归档和独立探针。没有成功产物时跳过空发布。
- 发布和验收 Action 增加必填的 `receipt-attempts`，按回执来源区分补发新构建与只读重试。升级时同步切换捕获、发布和验收步骤，保留现有缓存、账本及读取网关。

### v7.2.0

- 支持轻量和完整两级验收。发布计划与记录冻结原始快照和验收级别，重跑不进行二次发布。切换时等待旧工作流结束，并统一更新发布和验收 Action，保留现有缓存。
- 轻量验收流式核对新上传的运行时归档，避免递归复制旧依赖。完整验收按需清理磁盘。摘要展示验收级别、原因、分阶段耗时和实际下载量。

### v7.1.0

- `report worker` 和 `report overview` 通过 Cloudflare CLI 复用已有登录。查询网关统计的机器需安装支持 `cf analytics-engine sql query` 的版本。无需重新部署 Worker，已有统计和采样口径保持不变。
- 查询无记录时返回空数组，失败时返回 `worker: null` 并给出脱敏提示。单独查询网关失败时以非零状态退出，保留上次成功的 HTML。总览仍展示其余可用数据。

### v7.0.0

- 新平台回执按路径保存单一处理结果，拒绝不完整捕获。生产索引、上传时间账本和归档保持原格式，无需清包。
- 提交前冻结生产清单，支持只读核对和恢复发布记录。独立验收按原始摘要下载，窗口从 GHCR 提交成功起算 24 小时。
- 新增本地历史报告、独立加密观测、复用率与保留策略模拟，以及读取网关的来源标记。
- 原生代理与 Worker 共用归档定位和分片校验规则。
- GC 的孤立归档和历史快照共用候选版本列表，实际删除仍重新复核。

### v6.0.2

- 上传计量区分未获分配 Runner 和实际执行后缺失的日志。计量异常不再导致有效上传失败，原始日志保留 7 天，汇总与加密存储报告保留 30 天。
- 以结构化进度记录发布阶段耗时。生产存储格式不变，升级保留现有缓存。

### v6.0.1

- 修复全部 32 个分片非空时无法发布和读取的问题。v10 生产清单需容纳根索引、账本以及 32 个分片，共 34 层。新增完整清单的提交和读取测试，并验证第 35 层仍被拒绝。发布端和读取端都应使用修复版。
- v6.0.0 的首次发布若在提交清单前失败，保留已经初始化的包并使用修复版重新构建。未提交的分片不会成为生产入口。

### v6.0.0

- 索引升级为 v10，按 32 片存储。一次提交根索引、独立账本层和内容分片。按[切换流程](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/operations.md#从旧版切换)清空旧包、原名重建，所有调用方和 Worker 一起升级。
- 新增 `nixcache artifact`，支持加密回执、报告和诊断，使用本地凭据库和密码加密备份。Action 通过 `artifact-key` 和 `input-id-file` 接收密钥与输入文件，上传计量按任务匹配。
- 代理启动时刷新索引，同机捕获复用元数据。Worker 按目标和凭据复用客户端，仅在明确缺失时向官方缓存回源。
- 无变化的 GC 跳过提交。超过 72 小时的受控无标签历史版本和 NAR 共用删除上限。盘点按请求完成顺序补入工作。

- 三个平台的原生工具固定 mimalloc 的编译时间。Apple Silicon 工具在生成 Mach-O UUID 前排除临时路径和目标文件修改时间。
- 原生、Loom 和 Wasm 测试使用 nextest。文档测试仍由 Cargo 单独执行。CI 原生单测只保留行号调试信息。
- Linux 构建和安装验证统一使用 Ubuntu 26.04。在同一台 ARM64 runner 上先构建并运行 Linux 工具，再交叉编译和检查 Apple Silicon 工具。两份产物各自上传。
- CI 共享 Cargo 下载缓存，按任务更新编译缓存，普通 PR 只读。x86_64 正式工具和 GHCR 测试工具共用编译环境。

### v5.0.1

- `nixcache init` 和 `actions/init` 分别提示目标包为公开、企业内部可见或无法确认可见性。错误包含目标包名、排查方法和重试指引。私有性要求、初始化写入条件和缓存格式不变。

### v5.0.0

- 新增 `nixcache init` 和 `actions/init`。新缓存包首次使用前单独初始化一次，重复执行保留现有索引和账本。v4 缓存无需迁移或清空。
- 移除 `capture --prepare-private` 和普通捕获时的隐式建包。调用方移除逐次准备任务，新包按[初始化手册](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/operations.md#初始化缓存包)操作。初始化计量在独立工作流里沿用 `report` 的 `prepare-step`。
- Worker 本地开发和 CI 运行时验证改用 Cloudflare CLI 的 `cf dev` 和 Cloudflare Vite 插件。发行包仍包含 `worker-build` 生成的 `build/` 目录。
- 工具和 Worker 共用仓库根目录的 [`release-manifest.json`](../release-manifest.json)。安装验收和清单提交都会核对候选清单的源码提交。
- 移除 Nix 打包、示例和手动查询本仓库构建结果的 `outputs` 选项。其他项目仍可使用 `nixcache list --flake-path` 配合 `--attributes` 查询构建结果。
- `actions/install` 只使用 Action 自带的发行清单，删除 `repository`、`version`、`force` 输入和环境变量覆盖。复用已有工具前先校验 SHA-256。

### v4.0.0

- 各平台共用一个生产索引。新格式不读取旧版缓存，也不会自动删除旧数据，详见[操作手册](https://github.com/ZihanType/nixcache-oci/blob/v13.0.4/docs/operations.md#从旧版切换)。
- 将 `nixcache-builder` 和 `nixcache-proxy` 合并为 `nixcache`。Nix 软件包统一为 `nixcache` 和 `nixcache-bin`。
- 将 Action 集中到 `actions/<名称>/`，移除根 Action 和 `build`、`setup`、`list`、`purge` 四个入口。命令行保留 `nixcache list` 条件查询。

## 产物与安装

| 系统 | 发行文件 |
| --- | --- |
| x86_64-linux | `nixcache-x86_64-linux` |
| aarch64-linux | `nixcache-aarch64-linux` |
| aarch64-darwin | `nixcache-aarch64-darwin` |

在工作流中用完整发行标签选择 Action 及其配套工具。`actions/install` 通过 Node.js 26 读取同版清单，按当前平台校验 PATH 中的 `nixcache`。SHA-256 匹配时复用并输出 `installed=false`。工具缺失、不可读或校验不符时下载到独立目录，校验通过后才设置执行权限、加入 PATH 并输出 `installed=true`。两种情况都通过 `bin-path` 返回工具目录。安装过程不调用 Nix。

## 验证与发布顺序

1. 在维护分支完成格式化、Clippy、依赖更新和功能修复；功能修复与回归测试一同提交。
2. Rust 检查可以在本机执行。CI 验证原生工具、Loom、安装器和 OCI 集成，并用真实 Nix 检查缓存的读写与签名。
3. 推送 main 后，[发行工作流](../.github/workflows/release-and-cache.yml) 再次通过质量门禁，在 Linux 上生成全部产物。Linux x86_64 工具复用质量门禁的产物。Apple Silicon 工具必须通过静态检查，构建失败或产物缺失时停止发布。
4. 发布不可覆盖的 `bin-<源码提交>` 预发行。机器人从三份真实资产生成候选清单。`release` 是 CLI 版本，`version` 是 40 位源码提交，`nixcache` 按平台记录 URL 和 SHA-256 SRI。Linux x86_64 和 ARM64 分别在禁用 Nix 的环境中下载、校验并运行工具，两者通过后才能将清单单独提交到 main。
5. 核对清单和源码提交之间只有该文件变化。重新下载全部三份资产并复算摘要，在 Apple Silicon 本机按下文运行实际发行件。全部通过后，才在清单提交创建稳定标签和 GitHub Release。预发行和带 `[skip ci]` 的清单提交不会自动创建稳定发行。
6. 公共工作流的 Action 与私有配置的 Flake 输入固定到同一稳定标签。仅更新对应的锁节点，核实锁定提交等于清单提交。首次切换前维持旧版服务，等迁移和验收完成再恢复新调度。

在真实资产可用前，源码版本可以领先仓库中上次生成的清单。此时使用源码构建验证，不能拿旧清单安装新版，不能用测试版或手填摘要替代实际发行件。标签发布前在清单提交核对以下条件。

```fish
set -l revision (jq -er .version release-manifest.json)
git diff --exit-code "$revision" HEAD -- . ':(exclude)release-manifest.json'
and jq -e '.release == "14.0.3" and (.nixcache | keys) == ["aarch64-darwin","aarch64-linux","x86_64-linux"]' release-manifest.json
```

## 在 Linux 构建 Apple Silicon 工具

发行工作流使用 Rust 的 `aarch64-apple-darwin` 目标、Zig 0.17.1 和 `cargo-zigbuild` 0.25.1，最低系统版本为 macOS 11。无需完整 Apple SDK。[框架声明](../scripts/darwin)只列出工具引用的系统符号及加载路径，macOS 运行时通过系统的 Security 和 CoreFoundation 框架校验证书、访问钥匙串。附件密钥和读取凭据的管理需要 [Security.tbd](../scripts/darwin/Security.framework/Security.tbd) 声明 `SecItemAdd`、`SecItemCopyMatching`、`SecItemUpdate` 和 `SecItemDelete`。Linux 仅负责链接，交叉编译时不会接触用户的钥匙串。依赖升级后若链接失败，核对实际新增的接口及最低系统版本，再更新声明。保持未解析符号导致链接失败的默认行为。

无交互读取还用到 `SecKeychainGetUserInteractionAllowed`、`SecKeychainSetUserInteractionAllowed`、`SecKeychainFindGenericPassword` 和 `SecKeychainItemFreeContent`。本机检查帮助信息无需访问任何凭据。

已安装上述工具时，可在仓库根目录用 fish 复现构建和检查。

```fish
bash scripts/build-release-tool.sh aarch64-apple-darwin
set target_dir (cargo metadata --locked --no-deps --format-version 1 | jq -r .target_directory)
node scripts/verify-darwin.mjs "$target_dir/aarch64-apple-darwin/release/nixcache"
```

构建后和生成发行清单前都会检查 Mach-O 可执行格式、ARM64 架构、系统库依赖和临时签名的代码页摘要。临时签名用于本机执行，不提供开发者身份认证或 Apple 公证。

## 在 Apple Silicon 本机验证候选清单

检出清单提交，在本机按清单校验真实发行件。无需生产凭据。无需单独的 macOS Actions 任务。真实 Darwin 配置仍须在 macOS Runner 上构建。

```fish
set -l check (mktemp -d)
env RUNNER_TEMP=$check GITHUB_OUTPUT=$check/output bash actions/install/install.sh
and set -l tool (string replace "bin-path=" "" (string match "bin-path=*" <$check/output))/nixcache
and codesign --verify --strict "$tool"
and "$tool" --version
and "$tool" --help
and "$tool" proxy --help | grep -- --non-interactive
and "$tool" artifact decrypt --help | grep -- --non-interactive
```

## 依赖更新

工作区依赖由根 `Cargo.toml` 统一关闭默认功能并声明版本，各成员显式启用所需功能。运行 `python3 test/test-workspace-deps.py` 检查清单。原生工具的构建与测试统一使用 Rust `stable`。三个发行目标通过[同一安装脚本](../scripts/install-zigbuild.sh)固定 Zig 和 `cargo-zigbuild` 的版本。后者优先使用 Python 包 `ziglang` 提供的编译器，升级时在脚本中一起核对两者。

Dependabot 检查 Cargo 和 GitHub Actions 更新。

## Release 构建

三个原生工具共用[发行构建脚本](../scripts/build-release-tool.sh)。在仓库根目录运行 `bash scripts/build-release-tool.sh <目标>`，目标可选 `x86_64-unknown-linux-musl`、`aarch64-unknown-linux-musl` 或 `aarch64-apple-darwin`。

脚本设置 `SOURCE_DATE_EPOCH=1`，让 mimalloc 诊断信息中的编译时间固定为 UTC 1970 年 1 月 1 日 00:00:01。这样只改文档或工作流时，提交时间不会改变工具内容。Zig 本地缓存按该值隔离。x86_64 任务先校验并上传正式工具，再以 `test-ghcr` 模式构建测试工具，避免切换编译环境导致原生依赖重复编译。

Darwin 链接时额外给 Zig 传入 `-s`。Zig 计算 Mach-O UUID 时会读取符号表，其中的 `N_OSO` 记录可能含有 Rust 临时目录名和目标文件修改时间。等到 Cargo 在链接后剥离符号时，UUID 已经确定。复核可复现性时，使用相同源码、工具链和目标，在两个独立的干净环境中构建，逐字节比较完整的可执行文件，保留 UUID 和签名。

[Cargo 缓存](../.github/actions/cargo-cache/action.yml)由静态检查统一保存下载的包、索引和 Git 数据库。根据[三种缓存方案的实测结果](ci-cache.md)，ARM64 发行构建和 Loom 只读下载缓存。原生单测和 x86_64 工具在保存前清除工作区成员的编译产物，Clippy 保留完整的 `target/`。

编译缓存按 runner 架构、任务和 Rust 安装步骤的 `cachekey` 分开。x86_64 工具的恢复前缀还包含 Zig 安装脚本和构建脚本的摘要。依赖版本变化时由 Cargo 判断哪些包需要重新编译。

main 和临时验证分支在任务成功后用运行编号和尝试编号保存新缓存。普通 PR 只读。CI 汇总任务确认新缓存已存在，再按 ID 清理同一分支、架构和任务下更早的缓存。临时分支读取 main 的缓存时不会删除 main 的记录。删除临时分支时按 [AGENTS.md](../AGENTS.md#验证方式) 清理剩余缓存。

根清单启用完整 LTO、单个编译单元和 `panic = "abort"`，以更长的链接时间换取较小的产物。原生工具发生 panic 时进程直接退出。Cargo 通过 `strip = "symbols"` 剥离原生工具的符号。

## 传输与验收

受控 NAR 清单的归档描述符按 `OciReadLimits.max_streamed_blob_bytes` 校验，默认上限为 16 GiB。配置和普通元数据仍使用 64 MiB 的缓冲上限。`NIXCACHE_METADATA_CACHE_DIR` 只保存按摘要校验的不可变 OCI 清单副本。可变标签和包版本实时读取。

`NIXCACHE_UPLOAD_JOURNAL` 指定上传请求计量文件，按 HTTP 客户端实际消费的请求体计入重试。HEAD 命中记零，缺失结束记录标记为不完整。上传量与存储净增量分开统计。候选核实延迟、复用率和实际请求见[操作手册](operations.md#构建观测)。
