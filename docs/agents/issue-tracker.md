# 本地 Markdown 工单

每个功能使用独立目录 `.scratch/<feature>/`。发布规格或工单时，按需创建目录并写入对应文件。

- 规格写入 `spec.md`。
- 实施工单写入 `issues/<NN>-<slug>.md`，每张工单一个文件。编号从 `01` 开始，前置工单排在依赖它的工单之前。
- 在文件开头用 `Status:` 记录分诊状态，取值见 [分诊标签](triage-labels.md)。有前置工单时，用 `Blocked by: 01, 02` 列出编号。
- 普通工单和规格通过验收后，在开头另记 `Resolution: resolved` 和 `Resolved on: YYYY-MM-DD`，保留原有分诊状态和依赖。
- 在文件末尾的 `## Comments` 下追加影响决策或验收的讨论。结案时可合并重复过程，保留方案取舍、失败原因、验收结论和证据链接。被取代的方向要标明适用范围，不得把历史授权当作当前授权。
- 读取工单时按路径查找。只给出编号时，在当前功能的 `issues/` 下查找并阅读完整文件。

## Wayfinding operations

`/wayfinder` 使用 `.scratch/<effort>/map.md` 记录目标、说明、已做的决定和尚待明确的问题。

- 每个决策问题单独写入 `issues/<NN>-<slug>.md`。用 `Type:` 标明 `research`、`prototype`、`grilling` 或 `task`。
- 决策工单的 `Status:` 只记录领取和解决状态。尚未领取时省略该字段。
- 按编号选择第一张未领取、未解决且没有阻塞的决策工单。`Blocked by:` 列出的工单全部为 `resolved` 后，阻塞解除。
- 开始工作前先写入 `Status: claimed` 并保存。
- 解决后在 `## Answer` 下追加答案，将状态改为 `Status: resolved`，并在 `map.md` 的 `## Decisions so far` 下补充结论摘要和工单链接。
