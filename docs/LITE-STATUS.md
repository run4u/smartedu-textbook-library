# Lite 开发状态与接手入口

更新时间：2026-10-30。标准版记录见 `DEVELOPMENT-STATUS.md`。

## 当前阶段

Windows 测试包可以构建，身份验证与下载仍待真实账号验收。

- 分支为 `tauri-prototype`；本轮恢复工作前最新提交为 `c716eca`。
- `c019fad` 于 2026-09-18 通过 Windows CI 的 Rust 检查、测试和安装包生成：[构建 35298685202](https://github.com/run4u/smartedu-textbook-library/actions/runs/35298685202)。
- 该历史安装包保存在本机 `.github-artifacts/lite-35298685202/`，大小 3,188,456 字节。用户对该包实测失败：捕获 707 个请求，未能解析 PDF 地址，提示未出现授权信息。CI 成功不代表下载可用。
- 后续 `c716eca` 扩展请求来源监听，解析停滞 15 秒后显示详情窗口；本次已确认[构建 35301227638](https://github.com/run4u/smartedu-textbook-library/actions/runs/35301227638)的 Windows 检查、Rust 测试和打包均成功，但没有用户复测结论。
- 本轮修复已提交为 `9a210c7`。新代码通过[Windows 构建 41034688333](https://github.com/run4u/smartedu-textbook-library/actions/runs/41034688333)的前端测试、类型检查、Rust 格式/检查/测试和安装包生成。
- 新安装包位于本机 `.github-artifacts/lite-41034688333/SmartEdu-Textbook-Library-Lite-Windows-x64-9a210c70aa4ac9ee9381c516eb0de3f9577cf3c8/`，大小 3,189,326 字节（约 3.04 MiB）；SHA-256 为 `8ee59f3e9c21f6f21129ff152513d529beb8586feea34633110c492561a213a5`。构建身份和校验和在同目录 `build-info.json`、`SHA256SUMS.txt`。安装包版本号相同，设置页现在显示短提交号用于区分。
- `.github-artifacts/` 不提交 Git；纯文档改动不会再触发耗时的 Lite Windows 构建。

## 已实现

- 官方目录、筛选、检索，共用 React 界面和桥接契约。
- 独立持久化登录 WebView、Cookie 检测和档案清理；Cookie 存在不代表服务端会话有效。
- 单本和批量顺序任务、暂停/继续/取消、重试、历史和重启恢复。
- 独立临时文件、PDF 头及大小校验、文件替换、资料库索引。
- 目录选择/重置、打开及定位文件，仍需打包版人工验收。
- GitHub Actions Windows 检查和 NSIS 打包，本机无需安装 C++ Build Tools。

## 最新复测现象

`9a210c7` 安装包的错误提示显示下载站点声明 `Content-Type: application/pdf`，但实际文件头是 `<!doctype html>`。这说明服务器返回了 HTML 网页而非 PDF；“登录完成并自动返回”并不能证明教材 CDN 请求已获授权。仅凭截图还不能区分会话授权、验证/阅读确认和账号权限问题。

本地后续改动会将该情形明确标记为 HTML 响应，并显示 HTTP 状态及 PDF 请求是否携带 `X-Nd-Auth`，不保存响应正文或授权值。需 Windows CI 重新构建后才能用真实账号验证。

## 本轮优化

1. 授权等待从该 PDF 地址首次出现计时，切换候选后重新计时，避免慢加载跳过授权等待。
2. 探针注入所有 frame，读取同源阅读器的请求和嵌入资源，跨域请求由原生钩子观察。
3. 按地址记录 fetch/Request 和并发 XHR 授权，不误用其他接口的授权头；限制采集内存。
4. 显示详情窗口时同步更新任务提示，表明等待登录或阅读确认。
5. 错误仅显示下载站点，不将完整签名地址写入界面和队列文件。
6. CI 包设置页显示短提交号，附件带构建信息与 SHA-256，保留配置改为 90 天。

验证：41 项 Vitest 通过，含 6 项直接执行 Lite 探针脚本的回归；TypeScript、前端构建和 Rust 格式检查通过。Windows CI 已通过 Rust 编译检查、库测试（包含新增等待状态及诊断脱敏回归）和 NSIS 打包，本地复核了安装包 SHA-256。本机仍缺少 MSVC `link.exe`，继续使用 CI 打包。真实账号故障尚不能标记为解决。

安装包代码对应已推送提交 `9a210c7`。构建后的状态记录和“纯文档不触发打包”规则已保存在本地，尚未推送，不影响以上安装包。

## 下一步验收

1. 使用本轮提交的 CI 包，在设置页核对短提交号。
2. 重试之前失败的“普通高中教科书·物理必修 第一册”。如果弹出详情页，确认是登录、验证、教材阅读还是错误页面。
3. 单本成功且 PDF 能打开后，再测大文件、两本顺序下载、解析中取消、取消后重试。
4. 最后测重启恢复、目录切换和文件打开。Lite 暂停后从头下载当前文件，不支持断点续传。

## 后续优先级

- P0：完成单本授权下载闭环，根据详情窗口实际表现定位失败。
- P1：验证或替换 WebView2 同步读流，补齐受控响应、重定向、附件、取消和大文件测试。
- P2：断点续传、崩溃后的孤立临时文件清理、通知、设置归一化及模块拆分。

实现入口：`src-tauri/src/lib.rs`、`request_probe.rs`、`scripts/`、`browser_download.rs`、`download_file.rs`；脚本回归在 `tests/lite-detail-probe.test.ts`。
