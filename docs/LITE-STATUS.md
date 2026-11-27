# Lite 开发状态与接手记录

核对日期为 2026-11-27。Lite 与标准版共用 React 界面，Windows 上使用独立的 Tauri、Rust 和 WebView2 后端。标准版此前可正常使用，开发记录见 [标准版状态](DEVELOPMENT-STATUS.md)。

**Lite 原生下载方案已完成 Windows 打包和用户实机验收。2026-11-27 用户确认登录、教材下载、暂停续传、取消清理和重启恢复五项均正常。实现与验收证据见 [LITE-NATIVE-DOWNLOAD.md](LITE-NATIVE-DOWNLOAD.md)。**

## 代码与安装包

分支为 `tauri-prototype`，GitHub 仓库为 `run4u/smartedu-textbook-library`。原生下载实现已推送，CI 构建及用户实机验收通过。

| 提交 | 当前状态 | 内容 |
| --- | --- | --- |
| `ce76fa3` | 最新已推送、CI 打包并由用户实机验收 | WebView2 只负责登录和读取令牌；Rust 原生签名下载。 [构建 45936129298](https://github.com/run4u/smartedu-textbook-library/actions/runs/45936129298) |
| `9a210c7` | 历史版本 | WebView2 请求观察与下载传输方案，原生下载替代后已从当前代码删除。 |

本机保存的最新安装包版本为 `0.1.3-alpha.1`，大小 3,204,005 字节（约 3.06 MiB），SHA-256 `0551ba15967796364aaf22778ec3536a0f1098c7f0a834a716e536c6de5a2e07`。用户已安装并完成五项验收。[本机安装包](<../.github-artifacts/lite-45936129298/SmartEdu-Textbook-Library-Lite-Windows-x64-ce76fa354da76e1f9d212d414e79e195f2c9df53/SmartEdu Textbook Library Lite_0.1.3-alpha.1_x64-setup.exe>)

`.github-artifacts/` 由 Git 忽略。后续未验证项仅包括 macOS 构建和运行（G4）；本项目目前不承诺 macOS 支持。

## 下载实测

在 `9a210c7` 上，登录窗口自动返回，界面提示登录档案已保存。随后测试人教版九年级化学上册（资源 ID 前缀 `8c419b19`）和下册（`1998204c`），两项均失败。下载站点 `r2-ndr-private.ykt.cbern.com.cn` 声明 `Content-Type: application/pdf`，实际内容以 `<!doctype html>` 开头，PDF 校验拒绝保存这个网页。

这次测试已拿到下载地址并收到响应。登录档案保存和教材请求获授权是两个阶段，返回网页的原因仍待定位。`a9fed9d` 会报告 HTTP 状态，以及 Lite 发起请求时是否设置了 `X-Nd-Auth`。这项诊断记录应用配置请求头的情况，服务端是否收到并接受授权仍需复测。

更早的 `c019fad` 测试包在“普通高中教科书·物理必修 第一册”上停在解析阶段，观察到 707 个请求但未找到 PDF 地址。随后 `c716eca` 扩展原生请求监听，并在解析停滞 15 秒后显示详情窗口，供用户完成登录、验证或阅读确认。该提交通过了 Windows CI，暂无人工复测记录。 [c019fad 构建](https://github.com/run4u/smartedu-textbook-library/actions/runs/35298685202) · [c716eca 构建](https://github.com/run4u/smartedu-textbook-library/actions/runs/35301227638)

## 已有验证与打包阻塞

- `9a210c7` 通过 41 项 Vitest 测试（含 6 项 Lite 探针测试）、TypeScript 检查、前端构建、Windows Rust 检查与库测试，以及 NSIS 打包。 [构建记录](https://github.com/run4u/smartedu-textbook-library/actions/runs/41034688333)
- `a9fed9d` 的本地验证覆盖现有前端测试、TypeScript 检查和 Rust 格式检查。本机缺少 MSVC `link.exe`，完整 Rust 测试在依赖编译阶段停止，新增诊断仍待 Windows CI 编译和测试。
- 用户选定 GitHub Actions Windows 打包方案，可以继续使用远端 Windows 构建环境。上次自动审批拒绝将 `d6d1f4f` 和 `a9fed9d` 推送到指定仓库及分支，理由是“打包”未明确授权向该目的地发送源码。两个提交留在本机，新的 Windows 构建尚未启动。

## 接手顺序

1. 取得对推送 `d6d1f4f` 和 `a9fed9d` 至 `run4u/smartedu-textbook-library` 的 `tauri-prototype` 分支的明确授权。推送后查看 `Tauri Lite prototype` 工作流，确认 Rust 测试与 NSIS 打包结果。
2. 取回 CI 安装包，用 `build-info.json` 与 `SHA256SUMS.txt` 核对提交号和校验值，安装后在设置页核对短提交号。
3. 先复测人教版九年级化学上册 `8c419b19`。若弹出详情窗口，记录它停在登录、验证、阅读确认还是错误页面。若仍失败，记录任务错误中的 HTTP 状态、下载站点和授权头提示。
4. 确认单本下载完成且 PDF 可打开后，再测化学下册、此前失败的高中物理教材、两本顺序下载、取消后重试和重启恢复。

## 功能与代码入口

以下为 2026-11-27 工作区代码（原生签名方案）。旧的 WebView2 下载传输、请求观察和详情探针已删除，仅保留在 Git 历史。

- [登录、令牌读取和队列](../src-tauri/src/lib.rs)
- [令牌解析与 X-Nd-Auth 签名](../src-tauri/src/signing.rs)
- [详情解析、签名下载、Range 续传](../src-tauri/src/download.rs) · [PDF 校验与文件保存](../src-tauri/src/download_file.rs)
- [Windows 构建工作流](../.github/workflows/tauri-lite-prototype.yml)

## 2026-11-26 方案更新：原生签名下载已验证

标准版对照、原生详情解析、MAC 签名、两本教材完整下载和 Range 拼接均已在真实账号下验证。旧 Lite 失败的直接原因是授权头为空；另外，Lite 自己档案中的令牌已于 2026-11-06 过期，旧包今天复测前需要重新登录。新方案不再用 WebView2 下载 PDF，改为 WebView2 只负责登录和读取令牌，Rust 按 URL 现算 `X-Nd-Auth` 并用原生客户端流式下载。

完整证据、架构、实施门禁和验收清单见 [LITE-NATIVE-DOWNLOAD.md](LITE-NATIVE-DOWNLOAD.md)。本文上面的“接手顺序”是旧传输方案的记录，不再作为下一步执行依据。
