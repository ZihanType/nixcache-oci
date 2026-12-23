# 由 Cloudflare CLI 管理网关请求统计的查询身份

本机已登录 Cloudflare CLI 时，单独要求账户 ID 和 API 令牌会让用户为同一项查询再配置一套凭据。沿用 [ADR-0021 的本地查询边界](0021-query-observations-locally.md)，`nixcache report` 将网关查询统一交给 `cf analytics-engine sql query`，移除直接 HTTP 查询。这样只需维护一套身份选择规则，代价是查询网关数据的机器需要安装支持该命令的 `cf`。

## 查询身份

报告可在任意项目中运行。为避免所在项目的 `.env`、`cloudflare.config.ts` 或目录绑定改变查询身份，工具在独立临时目录运行 `cf`。保留显式环境变量，由 `cf` 按[原生优先级](https://developers.cloudflare.com/cf/get-started/#credential-order)选择 `CLOUDFLARE_API_TOKEN`、`CLOUDFLARE_AUTH_PROFILE` 指定的登录配置或默认登录。账户唯一时可直接查询，有多个可选账户且无法确定目标时提示设置 `CLOUDFLARE_ACCOUNT_ID`。

查询保留 30 秒超时，采用[非交互模式](https://developers.cloudflare.com/cf/environment-variables/)，不自动打开登录页面。未安装、未登录、登录失效、账户不明确、权限不足、数据集缺失和网络故障应尽可能给出对应的中文处理提示。无法可靠识别的错误给出通用排查建议。终端、JSON 和 HTML 均不转发 `cf` 原始报错，不输出账户标识或凭据。

## 查询结果

调用方应能直接区分没有请求记录、查询失败和未请求网关统计，无需解析中文提示。下表假定其他数据源和输出操作正常。

| 查询情形 | JSON 中的 `worker` | 退出码 | 指定 `--html` 时的行为 |
| --- | --- | --- | --- |
| 查询成功且有记录 | 按日汇总的非空数组 | 0 | 生成报告 |
| 查询成功但没有记录 | `[]` | 0 | 生成报告，说明该时段没有观测记录 |
| `report worker` 查询失败 | `null` | 非零 | 不创建或覆盖文件，保留上次成功的报告 |
| `report overview` 网关查询失败 | `null` | 0 | 生成报告，展示其他可用统计并注明网关数据缺失 |
| `uploads`、`reuse`、`retention` | 省略该字段 | 0 | 按原有方式生成报告，全程不调用 `cf` |

两种失败情形下，`--json` 都向标准输出写入完整的 JSON 对象，`issues` 包含经过脱敏的失败原因。这样脚本既能用退出码判断单项查询是否成功，也能在总览中识别不可用的数据源。

## 适用范围

变更限于本地报告查询及工具仓库和公共 CI 仓库的使用说明。保留 `nixcache_gateway` 数据集、历史数据、北京时间自然日、采样加权方式和现有指标。无需重新部署 Worker 或修改 `nix-configs`。使用本机已登录的 `cf` 核对终端、JSON 和离线 HTML 中的统计结果。
