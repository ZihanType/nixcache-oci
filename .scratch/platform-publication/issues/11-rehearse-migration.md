Status: ready-for-agent
Blocked by: 10
Resolution: resolved
Resolved on: 2026-12-28

# 11 隔离环境独立恢复演练

完成条件是清空隔离包的可变状态后，仅凭路径清单恢复可读索引并实际验证探针。生产环境不执行该破坏性试验。

## Comments

### 独立恢复

[运行 52269957548](https://github.com/ZihanType/public-nix-ci/actions/runs/52269957548) 第 1 次尝试通过。公共 CI 仓 `8b6aebc`，工具仓 `847fa41`。单台 Linux Runner 移除现行和历史索引、账本与调度标记，核对仅余初始化标记和三份路径清单。原始 CLI 在空目录内仅凭目标、公钥和私有包权限重建，无旧快照、导入材料、白名单、D1 或系统构建。

`rebuild-index` 耗时 14.108 秒。旧目标、未发布的上传和探针共 3 条路径全部可读，前两条共享正文。按摘要核对 2 份正文，实际下载并验签 1 个探针，0 条隔离。回读新索引与调度状态通过。

[发行验收](12-release.md)核实演练后至首次发行的改动没有影响重建。后续若恢复逻辑发生变化，须在隔离环境补验。复查要求见 [15](15-observe-and-cancel.md)。

### 已结束的导入方案

隔离环境演练过导入、验证和中断恢复。本机接续、删除响应丢失与共享正文保留只在回环服务验证。未在真实迁移包执行接续清理。生产切换没有采用该方案，不能把演练结果视为设备实读或生产操作的授权。

[原始验收记录](https://github.com/ZihanType/nixcache-oci/blob/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/platform-publication/issues/11-rehearse-migration.md)
