# 分诊标签

技能提到分诊角色时，将对应的本地标签写入普通工单的 `Status:` 字段。

| 技能角色 | 本地标签 | 含义 |
| --- | --- | --- |
| `needs-triage` | `needs-triage` | 等待维护者评估 |
| `needs-info` | `needs-info` | 等待报告者补充信息 |
| `ready-for-agent` | `ready-for-agent` | 需求明确，可由代理独立实现 |
| `ready-for-human` | `ready-for-human` | 需要人工实现 |
| `wontfix` | `wontfix` | 决定不处理 |

如需更改标签名称，修改“本地标签”列，保留技能角色名称。
