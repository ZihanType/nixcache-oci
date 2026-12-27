# 缓存元数据备份与恢复

## 备份

[backup Action](../actions/backup/action.yml) 使用独立的 `backup` 受众。指定 `repo`、`metadata-url`、`public-key` 和 `artifact-key`，授予 `contents: read` 和 `id-token: write`。Worker 的 `NIXCACHE_BACKUP_WORKFLOW_REFS` 是受信工作流完整引用的 JSON 数组。只允许定时或手动触发，不能把构建身份列入。每天 GC 后、手动备份和既有 D1 迁移前均在持有同一工作流并发锁时调用。迁移前必须等本次 Action 上传成功，不能派发另一个等待相同锁的工作流。

`nixcache backup --output nixcache-backup.enc` 在内存中核对签名、公钥、引用及保留依据，写入密文并回读核实。Actions 附件 `nixcache-backup-attempt-<尝试>` 保留 30 天。备份保存已发布私有路径、受控归档描述、原始添加及保留时间、官方签名证据，以及仍有已发布路径引用的故障归档。备份不复制 NAR 正文、设备授权、构建批次或操作任务，也不延长归档寿命。

仅在受保护终端打开密文。存在隔离时，`isolated` 列出受影响的全部路径哈希，包含间接依赖方和官方证明。`faults` 按压缩摘要保存正文和清单的缺失情况、确认时间，以及原快照的运行、尝试、轮次、摘要和冻结时间。恢复时才发现的缺失没有原快照，`snapshot` 为 `null`。这些记录只供复核，不能用于重新执行修复。

[普通升级](operations.md#部署元数据服务)采用增量迁移，保留已有设备授权、归档和清单。迁移前验证同轮独立备份。引用关系尚未核实时暂停 GC。

## 暂停服务

管理员先暂停所有构建、修复、GC、备份、自动重试与部署调度，排空运行中和排队的任务。核对当前账户、`nixcache-metadata` Worker 和同名 D1 的 UUID。只有一名管理员可操作，期间禁止另行部署、切换版本或清理 Worker Secret。准备 `cf` 的 D1 与 Worker 管理权限、GHCR 包只读权限、Nix 和足够空间。设置 `NIXCACHE_D1_ID`、`NIXCACHE_METADATA_URL`、`NIXCACHE_REPO` 和 `NIXCACHE_PUBLIC_KEY`，核对 `nixcache device list`，把下方示例设备名换成全部仍在使用的设备。只在受保护的管理员终端执行，使用新的本机会话文件。

以下两种方式任选一种。时间点方式需要与当前 Worker 迁移版本一致的数据库书签。如果回到更早的数据库结构，服务继续维护，需在维护模式下核对并补齐迁移。禁止直接回退运行中的服务。

```fish
nixcache recover --session ./restore.json begin --devices desktop,laptop --bookmark "$bookmark"
```

导入独立备份时先下载并解压指定工作流运行的附件。提供公开工作流的仓库、运行号和实际尝试编号，直接使用密文。附件密钥默认来自系统凭据库，也可通过 `--key-backup artifact-key.age` 交互打开。若环境里已有 `NIXCACHE_ARTIFACT_KEY` 将优先使用它。

```fish
nixcache recover --session ./restore.json begin --devices desktop,laptop \
    --input ./nixcache-backup.enc --repository owner/ci --run "$run" --attempt "$attempt"
```

工具在回退前设置独立的 Worker Secret `NIXCACHE_MAINTENANCE`，并经 D1 随机标识复核目标绑定。回退不会解除维护。普通读取、构建、GC 和备份均暂停。恢复不写 GHCR，不重放临时复用批次、旧修复、待发布或待删除任务。

两种恢复均重新核对签名、完整 Store 路径、引用和归档。即使旧备份缺少隔离字段，也逐一检查存活的受控清单和正文。权限不明、服务故障、身份冲突或正文检查结果不一致时停止并保持维护。

- 从原保留期内的私有路径出发，递归保留其引用的依赖，含官方路径和引用环。元数据缺失导致引用不完整的分支无法导入。
- 确证正文或清单缺失时，保留原账本，隔离该归档的所有共用路径和直接、间接引用方。缺失情况未变时保留原确认时间和快照依据。只有重新核实归档和完整依赖后才可开放读取。
- 工具写回全部路径及引用后，再由 D1 重算隔离范围，回读核对所有条目、期限和故障依据。隔离本身不续期。恢复调度后，GC 在原截止秒仍保护有效路径及其依赖，到期且无保护时才可回收。

## 重签、验收与重新开放

`begin` 成功后 `nixcache device list` 必须为空。用 [设备管理](operations.md#个人设备)流程在受保护终端逐台运行 `nixcache device register desktop`、`nixcache device register laptop`。每个新令牌只交给对应设备，等服务开放后再验证登录。不要更换 GitHub PAT、Nix 签名密钥或删除已有产物。

```fish
nixcache recover --session ./restore.json reopen
```

`reopen` 会核对新设备名单、会话和原始期限，复查 GHCR 受控清单与归档大小，使用只提供已核实路径的回环代理，把普通闭包复制到临时空文件缓存。Nix 无法整组复制引用环，对环及依赖环的路径逐项从回环代理验收。两类验收都由 Nix 解压并核实每条路径的内容和签名。验收期间普通流量仍被拒绝。确认通过后才解除维护。检查新设备可读、全部旧令牌被拒绝、旧授权不能重播，再恢复调度。保管好会话文件，完成后销毁。

中断、验收失败或缺少任何设备时保持维护。原会话有效且范围未变时可补齐设备或修复访问后重试 `reopen`。若恢复未完成、范围已变化或会话丢失，使用新文件重新运行 `begin` 并重新登记设备。没有可开放的私有路径时无法通过完整验收，应保持维护并选择其他可核实的恢复来源。不要手动删除维护标记来绕过验收。

## 重新开放后补建清单

通过主分支的独立修复工作流手动触发 `nixcache snapshot repair-recovered`。作业和构建、GC 共用互斥队列，仅接受新签发的 `workflow_dispatch` 身份。它从 D1 读取维护期间复核并标记的清单故障，核对现行签名条目、故障版本、正文及其原始 NAR。仅在原清单确已丢失且正文完整时补建并回读核实，遇冲突或权限问题保持隔离。若正文也消失则等待下一次受信构建补传。整个过程不需要旧快照、旧任务或附件密钥，不触发续期。
