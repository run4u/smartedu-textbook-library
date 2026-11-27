# Lite 原生下载方案

核对日期：2026-11-27。分支：`tauri-prototype`。本文记录 Lite 下载链路的重新验证结果、根因、目标架构和验收门禁。产品代码已推送并由用户完成安装包验收。

## 结论

1. **不再让 WebView2 下载 PDF。** WebView2 只负责登录、读取平台 localStorage 里的 `ND_UC_AUTH` 令牌；PDF 由 Rust 原生 HTTP 客户端下载。
2. **每次请求按 URL 现算 `X-Nd-Auth`。** 详情 JSON、PDF 地址、令牌格式和签名算法已经用真实账号验证；两本此前失败的教材均完整下载。
3. **旧 Lite 的失败不是账号问题。** 完全不发送 `X-Nd-Auth` 会返回 401 HTML；旧 Lite 正好在候选等待 6 秒后把空字符串当作授权值，最终没有发送该头。旧 Lite 档案里的令牌还已于 2026-11-06 过期，今天直接复测旧包会先遇到过期问题。
4. **安装包不捆绑 Chromium。** Tauri 使用 Windows 自带的 WebView2 运行时，安装包仍然只有几 MB；原生下载反而可以删掉 WebView2 COM 传输代码。

## 1. P0 对照实验与现状

### 为什么做对照

对照实验不是为了怀疑标准版，而是把故障范围切开：

- 如果标准版和 Lite 同时失败，优先怀疑账号、会话、教材权限或平台侧变化。
- 如果标准版成功、Lite 失败，差异就落在 Lite 的代码路径。

2026-11-26 的对照结果：标准版登录正常，教材下载正常，文件已保存到下载目录。同日检查标准版会话，令牌签发时间为 18:32，到期时间为 2026-12-03 18:32，本次样本是 7 天有效；这至少说明不是每天都要登录。是否会自动续期、能否稳定超过一周，本次没有验证。实现按 `expires_at` 和 401 处理，不写死天数。

这次对照还有一个实际价值：Lite 自己的 WebView2 档案里，令牌签发于 2026-10-30，到期于 2026-11-06，已经过期。若今天直接拿旧 Lite 包复测，401 可能来自“令牌过期”，而不是原始的缺少授权头缺陷。先看会话，再看传输，才不会把两个问题混在一起。

### P0 结果

| 项目 | 状态 | 说明 |
| --- | --- | --- |
| P0-1 标准版对照 | 已完成 | 用户实测：登录正常、下载正常、文件存在 |
| P0-2 详情与签名协议 | 已完成 | 真实账号下解析详情 JSON、生成授权头、下载 PDF |
| P0-3 完整下载 | 已完成 | `8c419b19` 与 `1998204c` 两本均通过 |
| P0-4 Range 续传 | 已完成 | 1 MiB + 剩余分片拼接，SHA-256 与整文件一致 |
| P0-5 令牌来源 | 已确认 | Lite 的 WebView2 localStorage 中存在同格式令牌；旧令牌已过期 |
| P0-6 代码集成 | 待实施 | 本轮只验证协议，不改产品代码 |
| P0-7 打包与体积 | 待实施 | 删除旧传输后重新打包测量 |

## 2. 已验证的协议

### 详情 JSON

教材详情不依赖登录 Cookie，普通电子教材使用：

```text
https://s-file-1.ykt.cbern.com.cn/zxx/ndrv2/resources/tch_material/details/{contentId}.json
```

`s-file-2` 也可作为备用主机。返回的 `ti_items` 中，目标项满足：

- `ti_is_source_file == true`
- `ti_format == "pdf"`
- `ti_file_flag == "source"`
- `ti_storages` 至少有一个非空 URL
- `ti_size` 是完整文件字节数，可直接作为下载校验值

本次两本书的 `ti_items` 都包含 5 项：`ebook_mapping` 文本、图片目录、PDF 源文件、缩略图目录、缩略图。选择器不能只看“包含 contentId 的 URL”，必须按上述字段选源 PDF。

如果 `ti_storage` 是 `cs_path:${ref-path}/...`，替换为 `https://r1-ndr-private.ykt.cbern.com.cn/...`；否则优先取 `ti_storages[0]`。三台 CDN 主机（`r1/r2/r3-ndr-private`）本次都返回同一文件，可作为故障转移候选。

### 令牌

平台登录后，`https://basic.smartedu.cn` 的 localStorage 中存在键名匹配：

```text
^ND_UC_AUTH-.*&token$
```

值是一个 JSON 对象，至少包含：

| 字段 | 用途 |
| --- | --- |
| `access_token` | MAC 的 `id`，也是 `Authorization: Bearer ...` 的值 |
| `mac_key` | HMAC-SHA256 密钥 |
| `diff` | 本地时钟相对平台服务器时间的毫秒差 |
| `expires_at` | 令牌到期时间，带 `+0800` 偏移 |
| `server_time` | 平台返回的服务器时间 |

不要把整个 JSON 写入应用自己的设置、队列或日志。应用只需要在内存里保留 `access_token`、`mac_key`、`diff` 和到期时间；WebView2 的 localStorage 已经是持久化副本。

### 签名

对每个请求的完整目标 URL 现算，不能复用抓到的旧头：

```text
nonce = (当前毫秒时间戳 + diff) + ":" + 8 位随机字符
随机字符表 = 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ

签名原文 =
  nonce + "\n" +
  "GET" + "\n" +
  decodeURIComponent(path) + (query ? "?" + query : "") + "\n" +
  hostname + "\n"

mac = Base64(HMAC-SHA256(mac_key, 签名原文))
X-Nd-Auth = MAC id="{access_token}",nonce="{nonce}",mac="{mac}"
```

关键细节：

- `path` 先做百分号解码，再签名；中文文件名必须解码后才能对上。
- `query` 原样保留在 path 后面；不要解码 query。
- `hostname` 不含端口。
- 末尾必须有一个换行。
- 没有 `mac_key` 时可以退回 `MAC id="{access_token}",nonce="0",mac="0"`；但占位头只对部分资源有效，不能作为默认实现。

已知答案向量（用于 Rust 单测）：

```text
mac_key = test-mac-key
URL = https://r1-ndr-private.ykt.cbern.com.cn/edu_product/esp/assets/test.pkg/教材 上册.pdf?x=1
nonce = 1700000000000:ABCDEFGH
签名原文 = 1700000000000:ABCDEFGH\nGET\n/edu_product/esp/assets/test.pkg/教材 上册.pdf?x=1\nr1-ndr-private.ykt.cbern.com.cn\n
mac = i9ssd1jEY/gKTIerWB1iY6cwue9PFOD7eCX5mNdUFoA=
```

### 请求头

本次通过的原生请求头：

```text
Authorization: Bearer {access_token}
X-Nd-Auth: MAC id="...",nonce="...",mac="..."
Origin: https://basic.smartedu.cn
Referer: https://basic.smartedu.cn/
Accept: application/pdf,*/*
User-Agent: 浏览器 UA
```

实测结论：

- 不带 `Authorization` 也能下载；`X-Nd-Auth` 是必要条件。
- 不带 Cookie 也能下载；原生客户端不需要共享 WebView2 的 Cookie。
- 这两本教材对 `mac` 内容不敏感：错误 MAC、占位 MAC 都返回 PDF；但错误的 `id`、垃圾值或完全缺失 `X-Nd-Auth` 返回 401 HTML。
- 这说明 CDN 至少校验令牌 id 和授权头存在；不能据此推断所有资源都不校验 MAC。社区资料记录过更严格的资源会拒绝占位头，所以仍实现真实 MAC。

### 实测数据

| 教材 | 详情大小 | 完整下载 | SHA-256 |
| --- | ---: | ---: | --- |
| `8c419b19` 九年级化学上册 | 22,372,171 | 22,372,171，`%PDF-1.7` | `59a9f4aeac5599f9e2db43e31028a450ee69c0be6436cf02102d34e572ab6209` |
| `1998204c` 九年级化学下册 | 13,874,922 | 13,874,922，`%PDF-1.7` | `d6d86ca7b3578d337ec9d1a893c8bf395cbbdb1817d7253a246ae2c2e77f7df5` |

其他实测：

- Range：首段 `bytes 0-1048575/22372171` 返回 206；续段 `bytes 1048576-22372170/22372171` 返回 206；拼接后字节数和 SHA-256 与整文件一致。
- `r1`、`r2`、`r3` 三个 CDN 主机均返回 200 PDF，无重定向。
- 完全不发送 `X-Nd-Auth`：401，`Content-Type: text/html`，346 字节，正文以 `<html>` 开头。旧 Lite 的“PDF 类型但内容是 HTML”很可能就是这一类未授权响应；判断文件不能只看 `Content-Type`，必须看状态码和文件头。

## 3. 旧 Lite 的根因

旧 Lite 不是“登录没成功”，而是下载传输层的三个问题叠加：

1. `src-tauri/src/request_probe.rs:34-45` 的 `CandidateWait` 在候选出现 6 秒后，即使没有捕获到授权头也会返回 ready。
2. `src-tauri/src/lib.rs:753-754` 随后执行 `exact_auth.unwrap_or_default()`，把“没有授权头”变成空字符串。
3. `src-tauri/src/browser_download.rs:318-321` 只在 `auth` 非空时添加 `X-Nd-Auth`；空字符串等于完全不发送授权头。服务端返回 401 HTML，PDF 校验拒绝保存。

另外两个结构性问题：

- `src-tauri/src/browser_download.rs:218` 使用 WebView2 `GetContent` 把整个 PDF 读进内存，并阻塞 COM 回调；没有流式、Range 或可中断读取。
- `src-tauri/src/lib.rs:1285` 的 `session_status` 只看 Cookie，不看令牌是否过期；旧实现没有把 `expires_at` 作为会话状态，所以不能证明令牌仍可下载。Lite 档案里的令牌已于 2026-11-06 过期。`src-tauri/src/lib.rs:1294` 的登录自动关闭也以 `UC_TOKEN` Cookie 为准，而不是 localStorage 中的 `ND_UC_AUTH` 令牌。

标准 Electron 版之所以能用，是它在 `electron/download.cjs:16` 捕获最近一次真实页面请求的 `X-Nd-Auth`，并立即在 `:38-40` 用 Chromium 的 `session.fetch` 重放。这个头与 URL、方法、主机和 nonce 绑定；Lite 既没有稳定捕获到同一个 PDF 请求的头，又额外经历了 WebView2 的响应读取，所以不能靠“再等久一点”修好。

## 4. 目标架构

```text
登录窗口（WebView2）
    │  平台页面写入 localStorage: ND_UC_AUTH
    ▼
令牌探针（隐藏/可见的 platform WebView）
    │  evalWithCallback 读取 access_token / mac_key / diff / expires_at
    ▼
Rust TokenState（仅内存）
    │
    ├── 详情解析：公开 JSON → ti_storages / ti_size
    └── 签名器：按最终 URL 现算 X-Nd-Auth
            │
            ▼
reqwest 流式下载 → .part → PDF 头/大小校验 → 原子改名
```

### 模块边界

- `session.rs`：平台 WebView 窗口生命周期、localStorage 令牌探针、到期判断、登录/刷新、`session_status`、清除会话。
- `signing.rs`：`TokenCredentials`、nonce、签名原文、HMAC、`X-Nd-Auth`；只做纯函数，便于单测。
- `resolver.rs`：详情 JSON 请求、`ti_items` 选择、`cs_path` 替换、`ti_storages` 备用主机。
- `download.rs`：`reqwest` 客户端、手动重定向、Range 续传、流式写入、进度、取消/暂停、错误分类。
- `download_file.rs`：保留现有 PDF 头/大小校验和原子提交。
- 删除：`browser_download.rs`、`request_probe.rs`、`response_route.rs`、详情页探针脚本、隐藏详情窗口、`CandidateWait`、五分钟浏览器传输上限。

### 令牌状态机

```text
Unknown → Valid（内存中有未过期令牌）
Unknown → Expired / Missing（需要平台页面刷新或用户登录）
Valid → Expired（下载 401 或到期检查失败）
Expired → Valid（平台页面/登录窗口刷新成功）
任意状态 → Missing（用户清除会话）
```

实现要点：

- 启动时创建一个隐藏的平台窗口，加载 `https://basic.smartedu.cn/`，轮询 localStorage。读到有效令牌就关闭；没有令牌或已过期，则显示登录窗口让用户完成登录。
- 登录窗口只在读到“含 `access_token` 和 `mac_key` 且未过期”的令牌后自动关闭；Cookie 变化不再作为完成条件。
- `session_status` 以令牌是否存在且在有效期内为准，不以 Cookie 为准。
- 下载返回 401 时，丢弃内存令牌，重新探测一次；若仍无有效令牌，任务失败并提示“登录已失效，请重新登录”，保留 `.part` 供登录后继续。403 先重试一次签名/刷新，仍失败则提示账号可能没有该教材权限，不要循环弹登录。
- 令牌、`mac_key`、`X-Nd-Auth` 不写入 `settings.json`、`queue.json`、`library.json`，不发给渲染层，不写日志。

### 下载状态机

```text
queued → resolving → downloading → verifying → complete
                  ↘ paused（保留 .part）
                  ↘ canceled（删除 .part）
                  ↘ error（按错误类型决定保留/删除）
```

实现要点：

- 详情解析不依赖登录；拿到 `ti_size` 和多个 `ti_storages` 后，按主机顺序尝试。
- 每个请求（包括重定向后的新 URL）重新计算 `X-Nd-Auth`；不要复用旧头。
- 手动处理 301/302/303/307/308，最多 5 跳；每一跳都重新签名。若某主机网络失败，换下一个 `ti_storages`。
- 暂停保留 `.part`；继续时发送 `Range: bytes={已有长度}-`，206 追加，200 则截断重下，416 先校验是否已完整。
- 取消删除 `.part`；异常退出后启动时恢复队列，按任务状态清理孤儿 `.part`。
- 用 `ti_size` 作为最终大小校验；若详情没有大小，再用 `Content-Length` 或 `Content-Range` 的总长度。
- 进度每 256 KiB 或每秒上报一次；`receivedBytes` 从已有 `.part` 长度起算。
- `reqwest::Error` 输出前移除 URL，错误只显示主机、HTTP 状态和错误类别，避免签名 query 进入日志。

### 安全与隐私

- 令牌只在内存中保留必要字段；`clear_session` 除清除 WebView2 浏览数据外，还要清空 `TokenState`。
- 不记录完整 PDF URL、`X-Nd-Auth`、`access_token`、`mac_key`、`refresh_token`。
- 渲染层只接收 `hasSession`、到期时间和脱敏错误；不接收令牌或签名头。
- 调试构建也只记录长度、状态码和主机，不记录头部值。

## 5. 实施门禁（不设日历期限）

不设“三周”之类的日历期限。按可验证证据推进，每个门禁完成后更新本文和状态文档；真正的约束是令牌/上下文预算，不是周数。

### 当前进度（2026-11-27）

| 门禁 | 状态 | 说明 |
| --- | --- | --- |
| G0 | 完成 | 见下文 |
| G1 | 完成 | `signing.rs` 解析令牌（含嵌套 `value`、`+0800` 时区、60 秒余量）；`lib.rs` 用隐藏窗口 `smartedu-session` 读 `ND_UC_AUTH-*&token`，令牌只存内存；登录窗口自动关闭，侧栏显示有效期；用户在打包版确认登录正常 |
| G2 | 完成 | `download.rs` 解析详情（s-file-1 失败回退 s-file-2）、逐跳重签名手动跟随重定向、凭据只发平台主机、Range 续传到固定 `.part`、镜像回退；401/403 重读令牌一次；用户确认教材下载、暂停/继续、取消均正常 |
| G3 | 完成 | 旧传输文件与 `webview2-com`/`windows`/`windows-core` 依赖已删；`ce76fa3` 的 [CI 构建](https://github.com/run4u/smartedu-textbook-library/actions/runs/45936129298) 通过 Rust 测试与 NSIS 打包，安装包 3,204,005 字节（约 3.06 MiB），SHA-256 `0551ba15…2e07`；用户安装后完成五项验收，包括重启恢复 |
| G4 | 未开始 | 仅文档 |

已验证：

- 模块单元测试 20 项通过（HMAC RFC 4231 向量、签名文本、令牌解析、详情选源、本地 TCP 服务器上的重定向/Range/HTML 拒收）。
- 全应用 `cargo check --lib --tests` 0 警告；前端 35 项 Vitest 与 `tsc` 通过。
- 用用户 Lite 新登录令牌（有效至 2026-12-03）原生下载两本教材：`8c419b19` 22,372,171 字节、`1998204c` 13,874,922 字节，SHA-256 与 G0 记录一致。过程中未打印、未落盘令牌。

打包版五项验收由用户于 2026-11-27 确认全部通过：登录状态/自动关闭、三本教材下载、暂停续传、取消清理、重启队列恢复。除 G4 macOS 未验证外，本轮 Windows Lite 验收完成。

旧版截图证据（2026-11-27，`9a210c7` 重新登录后）：`r2-ndr-private` 返回 `Content-Type: application/pdf`，文件头 `3C 21 64 6F 63 74 79 70 65 20 68 74 6D 6C 3E 0A`（即 `<!doctype html>\n`）。这与“缺 `X-Nd-Auth` 时服务端返回 401 HTML”一致，说明重新登录也救不了旧传输。新实现把“声明 PDF 但内容是 HTML”归为 `Unauthorized`，提示重新登录，不保存文件。

本机构建绕行（无 MSVC）：用 `stable-x86_64-pc-windows-gnu` + MinGW，并把 `src-tauri` 镜像到 ASCII 路径（`%TEMP%\lite-build`，windres 不支持中文路径）后执行 `cargo check`。GNU 下完整应用测试 exe 无法启动，模块测试在独立小 crate 中运行；正式测试与打包以 Windows CI（MSVC）为准。

### G0：协议与对照（已完成）

- 标准版登录 + 下载成功。
- 两本教材原生签名下载成功，大小和 PDF 头正确。
- Range 分片拼接哈希一致。
- 不发送 `X-Nd-Auth` 复现 401 HTML。

### G1：令牌读取与会话状态

- 平台隐藏窗口能读取 localStorage 的 `ND_UC_AUTH`。
- 令牌 JSON 解析、到期判断、`diff` 提取有单元测试。
- 登录窗口只在有效令牌出现后自动关闭。
- `session_status` 不再以 Cookie 作为“已登录”依据。
- 通过标准：清除会话后显示未登录；登录后重启应用仍能读到令牌；过期令牌被判定为需要登录。

### G2：原生详情解析与下载

- `resolver` 能从两本教材的详情 JSON 选出 PDF 源文件。
- `signing` 通过已知向量、中文路径、query、hostname 无端口测试。
- `download` 能完整下载两本教材，大小和 SHA-256 与本文记录一致。
- 暂停/继续使用 Range 206；取消删除 `.part`；重启恢复队列。
- 通过标准：打包版两本教材可打开；无令牌、无 `X-Nd-Auth`、无完整签名 URL 进入日志或应用数据。

### G3：删除旧传输并打包

- 删除 `browser_download.rs`、`request_probe.rs`、`response_route.rs`、详情探针脚本和隐藏详情窗口。
- 删除 `webview2-com`、`windows`、`windows-core` 直接依赖（若没有其他使用）。
- Windows CI 通过 Rust 测试、前端测试、类型检查、构建和 NSIS 打包。
- 安装包体积实测并记录；目标不超过 6 MiB，且不包含 Electron/Chromium 文件。
- 通过标准：真实账号完整验收；安装包和运行目录扫描无 Chromium/Electron。

### G4：平台与多端

- Windows 为唯一承诺平台。
- macOS 使用 Tauri/WKWebView；原生下载核心无 Windows COM 依赖，移植成本比旧方案低，但没有真实 Mac 设备验证，不宣称支持。
- 社区可自行打包或基于项目开发；文档记录已知限制。

### 失败/回退规则

- G1 若隐藏平台窗口无法稳定执行 localStorage 脚本：改为显示登录窗口并轮询，仍不回到 WebView2 下载。
- G2 若原生 HTTP 在某些网络被 TLS/代理阻断：增加代理/证书设置或切换到 rustls；不恢复浏览器传输。
- 某个特殊资源确实要求浏览器专有流程：单独记录并做例外处理，不作为通用下载路径。
- 同一门禁连续失败时先记录证据并换方案，不用“再重试几次”掩盖根因。

## 6. 验收清单

- [x] 标准版和 Lite 使用同一账号、同一本教材，Lite 能从登录到 PDF 完整闭环。
- [x] `8c419b19` 下载为 22,372,171 字节，SHA-256 为 `59a9f4...6209`，可打开。
- [x] `1998204c` 下载为 13,874,922 字节，SHA-256 为 `d6d86c...7df5`，可打开。
- [x] 暂停后继续使用 Range 206；用户确认暂停/继续正常。
- [x] 取消清理临时文件；用户确认重启恢复队列。
- [ ] 令牌过期或服务端 401 时提示重新登录，不保存 HTML。
- [ ] 日志、`queue.json`、`library.json`、`settings.json`、渲染层均无令牌、`mac_key` 或 `X-Nd-Auth`。
- [x] 安装包不含 Electron/Chromium；体积记录在构建产物中。
- [x] `npm test`、`npm run check`、Rust 测试、`npm run lite:build` 全部通过。

## 7. 对四个拍板项的回答

1. **安装包小、不含 Chromium**：按“不捆绑 Chromium”执行。Tauri 在 Windows 上使用系统 WebView2（Edge 运行时），安装包只含应用和 Rust 二进制；当前 Lite 安装包约 3.04 MiB。若要求“连 WebView2 都不使用”，应用界面和内置登录都无法工作，需要改用原生 UI + 手动导入令牌，属于另一个产品，不建议在 Lite 上做。
2. **浏览器重放 vs 原生签名**：浏览器重放是让 WebView2 发 PDF 请求并抓响应，受 URL、请求头、nonce、重定向和 COM 读取限制；原生签名只用 WebView2 登录并读令牌，Rust 对每个 URL 现算授权头并用 `reqwest` 流式下载，支持 Range、重试、进度和取消。选原生签名；旧传输在 G3 删除，保留在 Git 历史即可，不随安装包发布。
3. **Mac**：Windows 优先。新架构把下载核心从 Windows COM 中拆出来，理论上更利于 Mac/WKWebView 移植；但没有 Mac 设备，不承诺本轮支持。项目开源，社区可自行打包或二次开发，已知限制写入文档。
4. **时间盒**：不设日历期限。用 G0-G4 证据门禁；每完成一个门禁更新文档，避免一次性长对话堆积上下文。令牌/上下文预算不足时按门禁交接，不用周数制造假进度。

## 8. 风险与未验证项

- 平台 localStorage 令牌的自动刷新行为尚未在 Lite 打包版验证；实现按 `expires_at` + 401 处理，不假设固定天数。
- 隐藏 WebView2 窗口可能被后台节流；若轮询不稳定，改为先隐藏、超时后显示登录窗口。
- 原生 `reqwest` 与 Chromium 的 TLS/代理行为可能不同；当前网络无代理，需在目标网络实测。
- CDN 重定向/签名 URL 过期需要手动重签名；本次两本书无重定向。
- 这两本教材不校验 MAC 内容，不能据此认为所有资源都接受占位头；默认实现真实 MAC。
- 非教材资源（专题课、音频等）不在本轮范围；如果后续接入，按实际详情结构增加解析分支。
- macOS 未构建、未运行、未验收。

## 附：实验记录

实验在临时目录完成，未写入仓库，未修改产品代码。验证使用标准版当前有效令牌；Lite 自己的 WebView2 档案中也解析到同格式令牌，但其 `expires_at` 为 2026-11-06，已过期。

关键证据：

- 两本教材完整下载的大小、SHA-256 和 `%PDF-1.7` 头均与详情 JSON 的 `ti_size` 一致。
- Range 1 MiB 分片 + 剩余分片拼接后，SHA-256 与完整文件一致。
- 完全不发送 `X-Nd-Auth` 返回 401 `text/html`；带有效 `id` 的占位头返回 200 PDF；错误 `id` 返回 401。
- `r1`、`r2`、`r3` 三个 CDN 主机均可用。

