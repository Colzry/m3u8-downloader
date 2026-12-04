# m3u8下载器

![License](https://img.shields.io/badge/license-GPL3.0-yellow)
![Tauri](https://img.shields.io/badge/Tauri-2-blue?logo=tauri)
![Vue 3](https://img.shields.io/badge/-Vue%203-4FC08D?logo=vue.js&logoColor=white)
![Rust](https://img.shields.io/badge/-Rust-orange?logo=rust&logoColor=white)
![Windows](https://img.shields.io/badge/-Windows-0078D6?logo=windows&logoColor=white)
![macOS](https://img.shields.io/badge/-macOS-000000?logo=apple&logoColor=white)
![Linux](https://img.shields.io/badge/-Linux-FF4A49?logo=linux&logoColor=white)

<br/>

<img src="asset/1.png">
<img src="asset/2.png">
<img src="asset/3.png">

## 下载
[点击去下载使用](https://github.com/Colzry/m3u8-downloader/releases)

m3u8测试下载地址：`https://sf1-cdn-tos.huoshanstatic.com/obj/media-fe/xgplayer_doc_video/hls/xgplayer-demo.m3u8`

## 项目简介
该项目是基于 **Rust + Tokio + Tauri 2 + Vue 3** 构建的高性能跨平台 M3U8 视频下载器桌面应用，支持点播流、直播流及多种复杂变体 HLS 流媒体下载与合并。

### 核心特性

#### 1. 广泛的 M3U8 协议与格式支持
- **多输入源支持**：支持 `http(s)://` 网络链接、`data:` Base64 URI、`#EXTM3U` 离线纯文本，以及导入本地 `.m3u8` / `.m3u` 文件；支持单个与批量导入。
- **多种媒体封装与切片**：
  - 标准 **MPEG-TS** 分片；
  - **fMP4**（`#EXT-X-MAP` 初始化头与多初始化头切换）；
  - **`#EXT-X-BYTERANGE`** 字节范围切片（含初始化头 `BYTERANGE` 与服务端不支持 `Range` 返回 `200 OK` 时的本地流式裁剪）；
  - **`#EXT-X-DISCONTINUITY`** 分段流兼容（直接合并失败时自动分段转码对齐后拼接）。
- **Master Playlist 多轨道与流探测**：
  - 自动递归解析多层 Master Playlist（默认最高画质并自动匹配关联音轨与默认字幕轨）；
  - 支持在新建下载时点击 **「解析流」** 探测分辨率、码率、帧率、编码、**独立音轨**（`#EXT-X-MEDIA:TYPE=AUDIO`）与**外挂字幕轨**（`#EXT-X-MEDIA:TYPE=SUBTITLES`）并自由选择；
  - 自动合并音视频分离双流，WebVTT 字幕自动导出同名 `.vtt` 并尝试内封进视频容器。
- **加密与反爬伪装处理**：
  - 支持标准 **AES-128** 解密及自定义外部密钥（32 位 Hex / Base64 / Data URI）；
  - 自动检测并剥离伪装文件头（如 `.png` / `.pdf` 等非 0x47 起始混淆头），自动过滤 HTML/JSON 错误响应；
  - 自动剥离 UTF-8 BOM、支持 `gzip`/`deflate`/`brotli` 自动解压与会话 Cookie 保持，规范化 `./`、`../` 相对路径。
- **直播流 / 未完结流录制**：自动识别无 `#EXT-X-ENDLIST` 的直播流并按 `#EXT-X-TARGETDURATION` 增量录制，支持手动 **「停止并合并」** 及断流空转超时自动收尾。

#### 2. 下载控制、合并与体验优化
- **高并发与实时监控**：多线程并发下载分片，基于无锁原子计数与滑动窗口 EMA 平滑计算实时速度、已下载大小与预计剩余时间（ETA）；支持未加密分片流式落盘降低内存占用。
- **单任务限速与并发门控**：支持配置单任务带宽上限（提供常用预设与自定义 `KB/s` / `MB/s` 单位切换），支持限制最大同时 FFmpeg 合并数避免打满磁盘 I/O。
- **断点续传与令牌刷新续传**：程序重启或取消后支持断点续传；当遇到带时效性 Token/签名过期导致 403/401 时，可通过 **「刷新续传」** 更新播放列表 URL 并保留已下载分片继续下载。
- **智能重试与强制合并**：区分确定性错误（401/403/404/410、密钥错误）与临时网络/429 限流错误，避免长尾卡死；支持对未完成任务执行 **「强制合并」**。
- **多格式输出与网络配置**：支持输出 **MP4**、**MKV**、**TS** 格式，同名文件自动递增编号防覆盖；支持自定义 Request Headers（含浏览器 Raw Headers 一键导入）及 HTTP/HTTPS/SOCKS5 网络代理。

## 高级设置使用说明

在「新建下载 → 高级设置」中提供以下进阶参数（普通 `http(s)://` 链接下载时**全部留空即可**）：

- **自定义密钥（`customKey`）**：当 M3U8 中的密钥 `URI` 因防盗链/动态签名无法直接请求，或密钥经过前端脚本处理时，可直接填入 16 字节密钥（支持 32 位 Hex、Base64、Data URI 或 16 字节 ASCII），程序将跳过网络请求直接使用该密钥解密分片。
- **基准 URL（`baseUrl`）**：当使用 `data:` URI、`#EXTM3U` 文本或本地 `.m3u8` 文件，且内部切片使用相对路径（如 `001.ts`、`/vod/001.ts`）时，填入原播放列表的完整地址或所在目录 URL 即可正确拼接分片地址。
- **输出格式**：可针对单个任务覆盖全局设置，选择封装为 `MP4`、`MKV`（多字幕兼容性最佳）或 `TS`。

## 深链协议（m3u8dl://）

安装后应用会注册 `m3u8dl://` 自定义协议，凡以该前缀开头的链接都会由本工具接管打开，可用于从脚本/浏览器一键唤起下载，适配脚本[点击下载](https://greasyfork.org/zh-CN/scripts/575847)。

**协议格式**（`url` 与 `name` 均需 URL 编码）：

```text
m3u8dl://add?url=<m3u8下载地址>&name=<视频名称>
```

| 参数 | 必填 | 说明 |
| --- | --- | --- |
| `url` | 是 | m3u8 下载地址，支持 `http://`、`https://` 或 `data:` 开头（别名：`u`、`src`） |
| `name` | 否 | 视频名称；缺省时自动从 url 文件名推导（别名：`n`、`title`） |

**示例**：

```text
m3u8dl://add?url=https%3A%2F%2Fexample.com%2Fvideo%2Findex.m3u8&name=%E6%B5%8B%E8%AF%95%E8%A7%86%E9%A2%91
```

触发后应用会被唤起并置顶，默认会打开「新建下载」界面并预填地址与名称，由用户确认后再下载。若在「软件设置 → 下载设置」中开启「深链自动下载」，则会跳过确认直接加入列表并开始下载。若应用已在运行，则复用当前实例；若处于托盘/最小化状态，会自动恢复并置顶窗口。

> 注意：请务必对 `url` 做 URL 编码，否则地址中自带的 `&`、`?` 等字符会被误解析。

## 技术栈
### 后端
- **Rust**：提供内存安全和高性能的底层支持。
- **Tokio**：高性能 Rust 异步运行时，驱动并发下载与进程调度。
- **Reqwest**：支持 `rustls`、`gzip`/`brotli`/`deflate` 解压、Cookie 保持与 HTTP/SOCKS5 代理的 HTTP 客户端。
- **AES / CBC**：用于高效本地解密 AES-128-CBC 加密媒体流。
- **Serde**：高效的 Rust 数据结构序列化/反序列化框架。
- **FFmpeg**：用于分片封装、音视频混流、Discontinuity 对齐及字幕内封。

### 前端 & 桌面框架
- **Tauri 2**：使用 Web 技术构建轻量、快速、安全的跨平台桌面应用框架。
- **Vue 3**：使用 Composition API 提供灵活、高效的界面交互体验。
- **Vite**：极速前端构建与热更新工具。
- **Naive UI**：风格简洁现代的 Vue 3 组件库。
- **Pinia**：模块化状态管理与持久化支持。

## 开发环境准备
### 安装必要工具链
- Rust 工具链：安装 [Rust](https://www.rust-lang.org/zh-CN/tools/install) (`rustup`)
- Node.js & 包管理器 (`yarn` / `pnpm` / `npm`)
- `@tauri-apps/cli`：`npm install -g @tauri-apps/cli`

## 快速启动 & 运行项目
```bash
# 克隆仓库
git clone https://github.com/Colzry/m3u8-downloader.git
cd m3u8-downloader
# 安装 JS 依赖
yarn install
# 启动开发模式（会自动下载对应平台 ffmpeg 并打开窗口）
yarn tauri dev
```

## 构建与打包（生产）
```bash
# 生产打包
yarn tauri build

# 输出位置：
src-tauri/target/release/bundle/
```

## 贡献指南
欢迎任何形式的贡献！如果你想为这个项目做出贡献，请遵循以下步骤：

1. Fork 本仓库。
2. 创建一个新的功能分支 `git checkout -b fix/an-issue`
3. 提交你的修改 `git commit -m 'fixed an issue'`
4. 将你的分支推送到你的 Fork `git push origin fix/an-issue`
5. 提交一个 Pull Request 描述你的更改内容

## 许可证
本项目基于 GPL-3.0 许可证开源。

Copyright ©️2025-2026 Colzry
