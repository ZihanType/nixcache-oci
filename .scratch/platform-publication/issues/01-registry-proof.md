Status: ready-for-agent
Resolution: resolved
Resolved on: 2026-12-28

# 01 验证长注解和共享正文的保留行为

在独立测试包验证 GHCR 是否能可靠保存按路径描述归档的长注解，并确认删除旧版本不会影响其他清单引用的同一份正文。

关联[规格](../spec.md)中的用户故事 12、29。

无前置工单，可直接开始。

## 验收条件

- [x] 只使用本次运行分配的隔离包、合成路径和无私有数据的正文，严格核对目标，拒绝使用生产包。上传和删除由 CI 执行。
- [x] 分别写入 16 KiB、64 KiB、256 KiB 和 1 MiB 的多行注解，按标签及摘要逐字节回读，保留末尾换行。分开报告服务拒绝、客户端限制和传输故障。
- [x] 三份清单共用一份正文。按已核实的版本编号删除其中一份，回读其余清单并重新下载正文核对内容。
- [x] 补充回环拒绝场景，在真实 GHCR 留下可复核的运行记录。精确清理测试包，未通过时明确记录边界，不截断、不降级、不声称通过。

## Comments

在[隔离包](https://github.com/ZihanType/nixcache-oci/actions/runs/52249564828)中逐字节回读至 1 MiB，删除一份清单后其余两份及共享正文可读。包已清理，样本大小不能用作服务上限。

[原始验收记录](https://github.com/ZihanType/nixcache-oci/blob/e99f08a02a146f8ef65dc724c235f75e48d5b65d/.scratch/platform-publication/issues/01-registry-proof.md)
