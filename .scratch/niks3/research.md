# niks3 对 nixcache-oci 的借鉴

2026-12-30 核对 [niks3 main 的 b00774a](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/VERSION)（版本文件为 1.20.0）与本仓库 `5792068`。本文保留调研时的对照。最终采用的范围和验收依据见[规格](spec.md)。

**建议保留 GHCR 和统一发布。** niks3 由[服务端签发 S3 上传地址，PostgreSQL 跟踪引用](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/README.md#L13-L37)。本项目依赖 [GitHub Packages 核实版本归属](../../docs/adr/0008-ghcr-only.md)，用[同一生产清单切换索引和账本](../../docs/adr/0038-return-to-ghcr-publication.md)，已有[跨平台依赖保护](../../docs/adr/0032-protect-reachable-private-dependencies.md)。下面四项都可以独立借鉴。

## 1. 先补发布和回收的组合测试

niks3 的 [FuzzPushGC](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/server/push_gc_model_test.go#L486-L645) 用固定种子生成操作序列，组合提交、放弃、到期、回收和[删除响应丢失](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/server/push_gc_model_test.go#L118-L141)，每一步检查可达对象和引用。另有 [Quint 模型](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/spec/pushes.qnt#L283-L316)描述操作交错和中断。

**建议**从已有的[回收故障用例](https://github.com/ZihanType/nixcache-oci/blob/5792068/test/retention.py#L96-L180)和[隔离用例](../../test/isolation.py)生成可重放序列，遵守[写任务互斥与共享正文保护](https://github.com/ZihanType/nixcache-oci/blob/5792068/docs/operations.md#L333-L335)。先试“两条路径共享正文 → 一条到期时仍保留正文 → 最后一条到期后删除响应丢失 → 重试 → 再发布”。逐步核对受保护依赖未被误删、未发布路径不可见、重试不重复续期，失败时输出种子和操作顺序。

## 2. 同轮相同内容只压缩一次

niks3 [按原始 NarHash 定位正文](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/client/upload.go#L20-L32)，[复用正文时单独处理路径元数据](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/client/parallel.go#L137-L198)，[回归测试](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/server/metadata_upload_test.go#L40-L77)核实第二条路径仍有自己的 narinfo 和目录清单。本仓库[按原始哈希串行处理](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache/src/server/build/upload.rs#L280-L328)，但每条进入导出器的新路径仍要 [dump 和压缩](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache/src/nix/exporter.rs#L534-L590)，之后才[按压缩摘要免传](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache-ghcr/src/client/upload.rs#L120-L130)。

[一次生产重建](../platform-publication/issues/13-production-cutover.md#故障与修复依据)中有 1,930 条路径和 1,683 份归档。这个差距说明共享正文确实存在，无法据此推算同一构建机同轮能省下的压缩时间。

**建议**在同一构建机同轮内，用原始哈希、大小和压缩设置查找已核实的压缩摘要及大小。只省重复压缩，仍逐路径核实授权、本机内容、引用和远端正文，独立签名、回读[受控清单](../../docs/adr/0039-store-narinfo-per-path.md)。扩展[现有 129 个同内容输入的用例](https://github.com/ZihanType/nixcache-oci/blob/5792068/test/streaming.py#L933-L961)，正常情况下这组输入只压缩一次，每个路径都要有自己的清单。保留[等长损坏拒签测试](https://github.com/ZihanType/nixcache-oci/blob/5792068/test/ghcr_snapshot.py#L251-L275)。

同一路径产出不同内容时，建议继续按 [ADR 0038](../../docs/adr/0038-return-to-ghcr-publication.md) 拒绝整轮提交。niks3 的[并发构建测试](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/server/claim_test.go#L144-L195)允许第二次推送发布先取得签名的那份结果。这会掩盖本项目需要报告的跨平台冲突。

## 3. 大归档限制缓冲字节，先确认导出成功

niks3 [每份大归档最多同时处理四个分段，分配缓冲区前先取名额，生产者成功后才完成上传](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/client/multipart.go#L145-L226)，[测试覆盖分段中途和边界处失败](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/client/multipart_parallel_test.go#L155-L198)。本仓库 CI [原始大小达到 8 MiB 单独走一路](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache/src/server/build/upload.rs#L37-L59)，[小归档默认 2–4 路](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache/src/nix/exporter.rs#L228-L236)。但 [push_stream](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache-ghcr/src/client/upload.rs#L146-L164) 会把整个压缩流存进内存，[导出器](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache/src/nix/exporter.rs#L579-L607)在上传后才检查压缩任务和 dump 退出状态。

若 `nix store dump-path` 输出部分字节后以非零状态退出，读取管道仍可能正常结束，导致先上传无用的正文。按[后续检查顺序](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache/src/nix/exporter.rs#L586-L668)，这种失败会阻止为该路径签名和写入受控清单。这是按源码推断的可能情形，尚未复现。

**建议**在[输入流显式报错测试](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache-ghcr/tests/client_blobs.rs#L235-L252)之外，补测上述退出情形，要求先读完压缩流并确认压缩和导出成功，再创建上传会话。另用难压缩的大文件测量峰值内存，必要时试验超过预算后写入受限临时文件，保留摘要预查和原有 PUT，核对磁盘不足和取消时的清理行为。

## 4. 限流频繁时再做共享退避

niks3 [分开控制服务端和 S3 的请求速率](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/client/retry.go#L151-L192)，[遇到 429 或 503 降速，成功后逐步恢复](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/ratelimit/adaptive.go#L68-L125)，[测试排除把 400 计为成功](https://github.com/Mic92/niks3/blob/b00774a189717bc82828c7e3074f3687002012ae/client/ratelimit_test.go#L82-L123)。本仓库[普通 GET/HEAD](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache-ghcr/src/client/request.rs#L19-L59)固定退避 250/500 毫秒，临时状态码不含 429。[存储盘点](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache-ghcr/src/tokio_reqwest.rs#L135-L174)单独处理 429 和 Retry-After，[导出器](https://github.com/ZihanType/nixcache-oci/blob/5792068/crates/nixcache/src/nix/exporter.rs#L49-L127)则按路径重试。

**建议**先统计 429、503 和等待时间。若频繁出现，先让同一进程访问同一服务的只读请求共享冷却时间，保留现有次数与预算限制，避免多层叠加重试。写入和删除仍按各自的提交、回查规则处理。
