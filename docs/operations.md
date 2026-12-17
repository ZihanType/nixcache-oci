# v3 缓存操作手册

## 官方缓存查询

从 v3.3.0 起，`build` 和 `session capture` 默认查询官方缓存，适用于所有捕获模式。生产索引命中的路径仍先核对内容和签名，继续复用和续期。其余路径按以下规则处理。

- 已有官方签名时，使用 [Nix 默认的官方公钥](https://nix.dev/manual/nix/stable/command-ref/conf-file.html#conf-trusted-public-keys) 在本地验签。验签通过即可免上传。只有签名名称相同无法通过验证。
- 仅有第三方签名时，向 `https://cache.nixos.org/<路径哈希>.narinfo` 发起匿名 GET。查询只发送路径哈希，不携带注册表凭据，不跟随重定向，不下载或探测 NAR。无签名、含本仓库签名、已有官方签名、探针及忽略的文件均不触发查询。
- 只有当官方 Ed25519 签名有效，且完整路径、NAR 散列、未压缩大小和引用集合与本地一致时才跳过上传。压缩方式可以不同。同一路径的官方签名有效但内容不同，整次捕获在上传前停止。404、超时、签名无效、元数据格式错误或响应超过 1 MiB 时，保留本地上传流程。
- 每次捕获按路径哈希去重，最多 8 路并发，单次请求最多 5 秒，整批最多 60 秒。Summary 单列发起查询次数、经查询免上传和回退上传的路径数。回退包含超过整批时限而未发出请求的路径。

官方可替代路径仍在捕获集合中，计入 `substituted_paths`，不计入新增上传或私有缓存续期。回执保留官方签名，发布和验收会离线复核，即使私有缓存使用无签名模式也一样。查询只确认官方签名的元数据，读取方仍需能从官方缓存取得对应归档。完整验收会实际下载运行时闭包。详见 [ADR-0006](adr/0006-verify-official-substitutes.md)。

要避免向官方服务发送第三方产物的路径哈希，使用 `--check-official-cache=false` 或 `NIXCACHE_CHECK_OFFICIAL_CACHE=false`。`build` 和 `capture` 的 `with` 支持 `check-official-cache: 'false'`。关闭网络查询不影响本地验签和生产索引复用。

## 从 v3.0.0 升级

v3.0.0 传入 `build-json` 就会捕获已实现的构建依赖。v3.1.0 默认只捕获运行时闭包。要保持原范围，在 `capture` Action 中加 `capture-mode: build-closure`，或在命令行加 `--capture-mode build-closure`。新回执用 `capture.build_json_mode` 记录模式。升级后请整轮重跑，严格发布会拒绝缺少模式的旧回执。现有索引、上传时间账本和 NAR 可直接沿用。

## 从 v2 升级

把同一工作流中的全部 Action 固定到 `v3.3.1`。使用现有生产索引 v8、上传时间账本 v1 和 NAR，无需初始化或迁移存储。旧平台清单的长度占位值 0 仍按摘要校验，新写入的清单同时记录并校验实际长度。构建回执独立升级到 v8。升级时重新运行全部构建任务，避免把 v2 任务留下的回执混入 v3 发布。回退工具时也应完整重跑，避免混用版本。

发布者要持有独立可信公钥。构建任务可从 `NIXCACHE_SIGNING_KEY_FILE` 取得签名密钥，并将派生公钥与 `NIXCACHE_PUBLIC_KEY` 比较。发布任务只需要后者。工具不会把回执自报的公钥作为信任根。使用无签名测试缓存时，捕获和发布都要显式设置 `NIXCACHE_UNSIGNED=true` 或 Action 输入 `unsigned: 'true'`，同时移除签名密钥和公钥。不要在生产缓存上切换此选项。

## 命令行

下面的例子使用 fish。事先设置 `NIXCACHE_REPO`、`NIXCACHE_PUBLIC_KEY`、`NIXCACHE_SIGNING_KEY_FILE` 和注册表凭据。仓库名不带 `/nix-cache` 后缀。`NIXCACHE_INPUT_ID` 是调用方选择的非秘密输入标识，例如源码与锁文件的联合摘要。捕获和发布时传入相同的值。

```fish
nix build --json --no-link .#app > build.json
nixcache-builder session capture --build-json build.json --capture-mode build-closure --system x86_64-linux --output-receipt receipt.json
nixcache-builder promote --receipt receipt.json
```

### 选择捕获范围

`build-json` 指向 `nix build --json` 的输出文件。工具取每项的 `outputs.out`，去重后作为根产物。`capture-mode` 决定沿哪些依赖查找路径。

| `capture-mode` | 捕获范围 | 完整验收 |
| --- | --- | --- |
| `runtime-closure`（默认） | 根产物及其递归运行时引用。仅构建时需要的工具不会被上传或续期 | 运行时闭包 |
| `build-closure` | 在运行时闭包之外，按每项的 `drvPath` 加入已实现的构建依赖。跳过 `.drv` 文件，不触发额外构建 | 运行时闭包 |
| `roots-only` | 仅根产物 | 不支持 |
| `diff-all` | 按构建前后的 store 快照取差集，不能和 `build-json` 同用 | 不支持 |

可用 `--probe /nix/store/…` 额外指定本次必须新上传的无引用小产物。工具单独记录探针，使用 `verify --probe-only` 验收。已有路径仍须核对内容和签名，命中目标缓存时复用归档。

### 发布与续期

- `build` 与 `session capture` 生成同一种回执。`stats.built_paths` 表示过滤后待上传路径数。完成时它必须与 `uploaded_blobs` 和新增条目数一致。上传遇到临时错误只重试失败的路径，最多再试两次。部分上传返回非零，诊断回执不能发布。
- `promote` 在写入前核对全部回执和已提交平台索引，包括路径、NAR 散列、未压缩大小、引用、压缩对象摘要与 Ed25519 签名。旧尝试复用的归档逐个 HEAD 核对大小。失效、内容冲突或回执不完整时应重新运行整个构建，先排查上游是否生成了不同内容。切勿手改回执或清空索引。
- 普通 OCI 后端使用单写者发布。GHCR 的按上传时间保留模式使用 `promote --track-uploads`，启用后每次发布都要带此选项。所有写入者和 GC 共用一个互斥组。通过 `gc --policy last-uploaded --retention-days 3 --dry-run` 预览三天策略，实际保留天数及删除上限由调用方指定。
- `NIXCACHE_EXPECT_SYSTEMS` 接受逗号分隔的平台清单。该模式面向已有基线的 GitHub 构建，每个平台恰好一份回执，必须用 `build-json` 和 `runtime-closure` 或 `build-closure` 捕获，且包含运行时闭包、运行尝试和独立探针。初次初始化不要传入它。

### 读取索引时的临时故障

从 v3.3.1 起，GC 和发布读取 OCI 元数据时，连接中断、超时和 HTTP 502、503、504、522、524 共享两次重试机会，分别等待 250 毫秒和 500 毫秒。客户端只重读失败的对象，成功后仍校验大小和摘要。重试耗尽后返回最后一次错误。存储盘点沿用自身的请求预算和重试规则。写入和删除操作不受此调整影响。

## GitHub Actions

本手册的示例固定在 `v3.3.1`。使用开发版时请参阅 [Action 路径迁移](./releases.md#action-路径迁移)。

| Action | 调用方提供 | 结果 |
| --- | --- | --- |
| `proxy` | `operation: start`、`repo`、`system`、可选 `upstream` | 等回环服务就绪再追加 Nix 配置。结束时用 `if: always()` 和 `operation: stop` 清理同一平台 |
| `capture` | `build-json`、`capture-mode`、`probe`、`system`、`input-id`、`signing-key`、`public-key` | 保存平台回执一天。传入 `build-json` 时另存捕获清单七天 |
| `promote` | `repo`、`public-key`、可选 `systems`、`input-id`、`track-uploads` | 从本轮工作流下载各平台回执，校验通过后发布一次。也可用 `receipts-dir` 指定本地目录 |
| `verify` | 与 `promote` 相同的 `systems`、`repo` 和 `public-key` | 在发布任务的默认回执目录验收探针。`full: 'true'` 改为验收完整运行时闭包 |
| `gc` | `policy`、`retention-days`、`max-deletions` | 按调用方的策略回收，`report-file` 输出逐项明细 |
| `report` | `kind: metrics` 或 `kind: inventory` | 写入 Summary 并保存 JSON 七天，包括不完整的报告 |
| `worker` | `path` | 校验并解压同版本 Worker 核心。客户端认证、路由和部署由使用方负责 |

给 `capture`、`promote` 和 `gc` 设置 `metrics: 'true'` 可逐次保存计量。在独立的 `if: always()` 任务中调用 `report`，传入工作流使用的步骤名。构建任务名默认形如 `Build x86_64-linux`，前缀可通过 `build-prefix` 配置。

```yaml
permissions:
  actions: read
  contents: read
steps:
  - uses: ZihanType/nixcache-oci/report@v3.3.1
    with:
      kind: metrics
      capture-step: 上传缓存
      publish-step: 发布索引
```

计量根据任务名和实际起止时间识别 GitHub 复用的成功任务，重试上传按实际发送量分别累计。CLI `metrics --directory logs --expected sources.json --output uploads.json` 读取每个来源子目录中的 `*.jsonl`。可选的 `sources.json` 是来源目录名到展示名称的映射。缺文件、重复请求编号或日志截断时，报告给出可证实的下限并返回失败。

## 存储盘点

`nixcache-builder inventory --output storage.json` 只支持 GHCR，需要可枚举包版本的读取权限。先读取已提交索引，再枚举历史版本，支持 v7、v8 分片和 v1 账本。全包按摘要去重，元数据计压缩后大小，归档只发 HEAD。当前索引的归档、其他可读归档、当前元数据和历史元数据分别计量。仅历史账本引用的已删除清单允许返回 404。无引用孤立对象、服务端后台保留和上传中间数据不在可观测范围。

读取最多并发八项，最多枚举两百页，每页一百个版本。单次尝试最长九十秒，临时错误额外重读至多两次。报告开始和结束时核对生产入口与版本首页。预算耗尽、对象校验失败或扫描期间版本变化都会保存部分报告并退出失败。只有读取成功且内容不同时才报告变化。

v3.2.0 起可用 `inventory --request-budget 60000` 或 `report` Action 的 `request-budget: '60000'` 调整单次统计的 HTTP 请求上限。该值必须是正整数，省略时沿用 30000 次。认证、分页、重定向、重试和最终复核共用预算，一个对象可能消耗多次请求。JSON 中的 `inventory.requests` 和 `inventory.requestBudget` 分别记录已用次数和上限。大型包可按历史用量留出余量，同时调整任务超时。上传计量不受此选项影响。

## 下载和验证

在独立终端运行 `nixcache-proxy --system x86_64-linux --listen 127.0.0.1 --port 37515 --upstream https://cache.nixos.org`，随后用 `nixcache-builder verify --receipt receipt.json --to file:///tmp/verified-cache`。目标文件缓存必须为空。验收会先复制并验证签名，再逐路径比对下载闭包的内容、原始大小与引用。`--probe-only` 只验收本次探针，代理应以 `--upstream ''` 关闭回退。`probe --system x86_64-linux --suffix=-probe --max-bytes 65536 --output probe.json` 可从生产快照选取一个无引用、压缩前后都不超过指定大小的探针。

本地代理对整包校验 SHA-256，续传核对 206 的范围及长度。Worker 设置 `NIXCACHE_NAR_DELIVERY=proxy` 时由平台原生流转交正文，`redirect` 仅允许 GHCR 的受限 HTTPS 临时地址，返回禁止缓存的 307。跨域不传递注册表认证。两种方式都由 Nix 客户端完成最终内容和签名验证。详见 [Worker 决策](adr/0005-forward-native-nar-streams.md) 和 [发行步骤](releases.md)。
