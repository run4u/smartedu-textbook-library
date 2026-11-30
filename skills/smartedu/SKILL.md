---
name: smartedu
description: 在本机 Windows x64 上查询国家智慧教育平台的教材，按学制、版别和年度区分同名教材，并通过 SmartEdu Lite 下载用户选定的教材。适用于能运行本机 PowerShell 的 Agent。
---

# 智慧教育平台教材

在用户的 Windows 本机用 PowerShell 调用本技能目录下的 `scripts/smartedu.ps1`。脚本输出 JSON，成功结果在 `data`，失败原因为 `error`。如果执行环境无法访问用户的 Windows 桌面，请说明需改用本机 Agent。若默认执行策略阻止本地脚本，可以用 `powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File '<技能路径>/scripts/smartedu.ps1'` 加上同样的命令参数。组织策略仍适用。

1. 把需求拆成独立检索词，例如 `& '<技能路径>/scripts/smartedu.ps1' search -Query '人教版 七年级 数学 上册' -DownloadLite`。首次查询带 `-DownloadLite`，脚本会复用可连接的 Lite，必要时优先从 Gitee Release 下载并校验；Gitee 不可用时回退到 GitHub Release，然后启动 Windows x64 便携版。已有支持 CLI 的解压版时，可用 `-LitePath` 指定其 `smartedu-library-lite.exe`。若旧版窗口阻碍连接，请用户关闭旧版后重试。
2. 依据返回的 `stage` 区分普通学制和五四学制。同名版别在不同学制下对应不同教材，分别列出和统计。检索五四制时可用关键词 `学制`，再核对 `stage`，因为目录可能带有间隔符。用册次、年度、大小和完整 `contentId` 区分同学制内的候选。查询最多返回 25 条，若 `total` 更大，缩小查询范围。
3. 下载前请用户确认具体教材。执行 `session` 查询 `data.hasSavedSession`。如需登录，请用户在 Lite 窗口点「登录平台」并自行登录。凭据始终留在 Lite 里。
4. 用 `download -ContentId '<完整 contentId>'` 提交。多个已确认的 ID 用逗号分隔。记录返回的 `data.tasks[].id`。已有进行中或已暂停的批次时，让用户处理当前批次。提交超时后先在 Lite 检查队列，避免重复创建任务。
5. 用 `task -TaskId '<任务 ID>'` 查询 `data.task.status`、字节进度和 `data.path`。有限轮询后仍在下载时，汇报当前状态和任务 ID。只有状态为 `complete` 且存在 `data.path` 时才报告文件已保存到该路径。
