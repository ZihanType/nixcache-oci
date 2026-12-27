Status: ready-for-agent
Blocked by: 11, 12
Resolution: resolved
Resolved on: 2026-12-27

# 13 验证三仓协同交付和原名切换流程

维护者能按固定版本装配原生工具、Rust Worker、迁移和通用 Action。构建、生产部署和个人读取分别由对应的仓库管理，可在本地完成切换前验证。

关联[规格](../spec.md)中的用户故事 1、4、19、26、27、28、41、42、43、44、45、46、47 和决定 Q1、Q2、Q3、Q10、Q11、Q12、Q13、Q15、Q17、Q18、Q20、Q23、Q24、Q27、Q28、Q29、Q32。

前置工单为 [11 从备份或时间点恢复缓存并作废旧设备令牌](11-backup-restore.md)、[12 区分构建复用来源并报告发布耗时和免费额度](12-usage-report.md)。

## 验收条件

- [x] nixcache-oci 提供可校验的发行产物。public-nix-ci 按固定版本完成部署预检和构建调度，nix-configs 使用配套客户端、服务地址、公钥和部署入口。版本或内容校验失败时停止装配。
- [x] 用 cf 预检独立部署流程，Worker 和独立 D1 均命名为 nixcache-metadata，使用新的 workers.dev 地址。首次单独建库，后续先备份再迁移，部署前核实 D1 权限。普通构建没有管理凭据，构建与部署不使用 Wrangler。
- [x] 移除旧 GHCR 在线索引、分片、Merkle 树和上传时间账本读写链路，不迁移旧格式、不双写。同步更新三个仓库的用法和发行说明，旧云资源保留。
- [x] 沿用真实 Nix 端到端入口，运行本地 Rust Worker、同版 D1 迁移、回环 GHCR 与 GitHub Packages 模拟服务。用独立环境、临时签名和可控阻塞验证规格全部 11 个场景，不另建线上测试资源。
- [x] 补测工作流的身份隔离、附件留存、调度恢复、维护互斥、每日验收和公开日志，以及个人凭据和重复部署。Apple Silicon 二进制直接在本机验证，不为该验证单独启动 macOS Actions 作业。
- [x] 记录切换顺序、每一步的成功条件和失败时的停止位置。核对发行产物、Worker 绑定和迁移，再按工单 02 核对原名重建范围和私有性，随后安排 Linux 和 macOS 完整构建验收及本机只读验证。真实 Darwin 配置构建使用 macOS Runner。
- [x] 交付验证与生产操作分开记录。测试和预检期间不删除真实包、不签发生产令牌、不部署生产资源。准备好正式验收所需的记录方式，以便按平台记录可比负载、上传重叠、收尾等待、可读延迟和免费额度消耗，并依据实测调整参数。

## Comments

本轮仅发布工单。用户已预授权后续实施并验证通过后自动上线。届时可将 nixcache-oci、public-nix-ci、nix-configs 合入并推送 main，发布版本，使用 cf 创建或迁移 nixcache-metadata 的 D1 并部署 Worker，配置必要的项目变量与密钥，为本机登记只读令牌并接入，运行 Linux 和 macOS 两平台构建验收。仅使用免费额度，保留旧云资源。整包删除仅适用工单 02 的一次性授权。

[交付验证](../../../test/test-e2e.sh)覆盖规格的 11 个场景。安装器拒绝错版或损坏的发行件，[部署预检](../../../test/deploy-worker.test.mjs)、工作流权限与调度测试、个人重复部署和本机 Apple Silicon 校验均通过。测试只使用隔离资源。

正式切换时，公共 CI 和个人配置均锁定工具 [v12.0.0](../../../docs/releases.md#变更记录)。管理员在本机核实独立空库后应用 11 项迁移并部署 Worker，线上绑定及后续工作流只读预检通过，旧云资源保留。两次预览一致后按工单 02 的授权删除旧包一次。原名包初次公开时仅写入空标记，改为私有并确认拒绝匿名拉取后才开始构建。

Linux 和 macOS 真实配置均完成[构建、发布和完整验收](https://github.com/ZihanType/public-nix-ci/actions/runs/52039009370)。本机临时与常驻代理分别从空 Store 复制两平台探针并验签。首轮已分平台记录上传重叠、收尾等待和可读延迟，免费额度报告的存储缺项保留为未知。

[v12.0.1](https://github.com/ZihanType/nixcache-oci/releases/tag/v12.0.1) 正式发布后，public-nix-ci 的 main 在 [6b92ec9](https://github.com/ZihanType/public-nix-ci/commit/6b92ec93748df113311b974b42b51e45af741214) 固定了新版 Action。两版 Worker 构建文件和 11 项 SQL 迁移逐字节一致，未重复部署或迁移。线上 Worker 与个人客户端沿用已验收的 v12.0.0。

[部署预检](https://github.com/ZihanType/public-nix-ci/actions/runs/52056917913)（`deploy=false`）与[非空索引加密备份](https://github.com/ZihanType/public-nix-ci/actions/runs/52056994547)均通过。2026-12-27 04:31 UTC 起已启用日常调度（`NIXCACHE_ROLLOUT=enabled`）。确认未设置 `NIXCACHE_PREWARM_RESUME_AT`，定时预热按原计划执行。
