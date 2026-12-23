# RushHush Desktop

**简体中文** · [English](./README.en.md)

**RushHush** 原生跨平台桌面客户端（Windows / Linux / macOS），基于 **纯 Rust `iced 0.14` GPU 加速多窗口界面**构建——**零 WebView、零 Electron、零浏览器权限弹窗**。

## 核心特性

- **纯 Rust 原生音频与多档 AI 降噪（`cpal 0.18`）**：
  - 支持 WASAPI / CoreAudio / ALSA 原生采集与回放，48kHz / 480 samples (10ms) 帧处理。
  - 内置 `off` / **`nnnoiseless`（RNNoise，BSD-3）** / **`deep-filter-rt`（DeepFilterNet3，MIT/Apache-2.0）**、`80Hz` 高通滤波与 VAD 噪声门（250ms hangover）。
  - 支持四档 Opus 音质（`32k / 64k / 96k / 128k`）同频道多码率共存、热切换与 `music` 档降噪旁路。
- **双模传输（WebRTC SFU + EasyTier P2P）**：内嵌原生 `webrtc 0.17` SFU 客户端与 `p2p_bridge.rs`（Opus-over-UDP 16B 帧头 + 抖动缓冲 + RTT 探测），支持通话中无缝切换路径与 `privacyRelayOnly` 隐私中继。
- **原生多窗口透明游戏悬浮窗（`overlay.rs`）**：
  - 基于 `iced::daemon` 独立无边框全透明置顶工具窗口，不占任务栏/Alt+Tab，不注入游戏进程。
  - 锁定态支持 OS 级鼠标穿透与 `WS_EX_NOACTIVATE` 防抢焦点；解锁态提供 `30px` 拖拽条与示例成员摆位预览。
  - 支持四角停靠预设、仅说话显示、最大人数、透明度、自动显隐，默认全局热键 **`Alt+F9`**（显隐）与 **`Alt+F10`**（锁定/拖动），并挂载插件 **`OverlayBadge`** 槽位。
- **V1 进程外 Sidecar 插件宿主与独立 EasyTier 插件**：
  - **真热拔插、崩溃隔离**：采用 Windows Named Pipe（`first_pipe_instance` + `reject_remote_clients`）与 Unix Domain Socket（`0600` + 自动清理）、9 字节小端分帧与 256-bit `RUSHHUSH_PLUGIN_TOKEN` 鉴权（`FrameKind` 7/8/9 为 V2 音视频/共享内存预留）。
  - **双向 EOF 清理与日志防死锁**：插件崩溃时宿主立即清理 UI 槽位并经 `session.capabilities_update` 自动回落 SFU；宿主退出/强杀时插件立即回收子进程；`stdout/stderr` 异步排空至 120 行环形缓冲。
  - **独立二进制 `rushhush-plugin-easytier` + Builtin Fallback**：内部维护相互独立的 `voice`（`--no-tun`）与 `game_lan`（`TUN`）双 `SidecarManager` 会话，开启游戏联机不会中断语音 P2P。
  - **声明式 UI 热拔插**：提供 **「设置 → 插件管理」** Tab、`VoiceDockAction` 与 `OverlayBadge` 槽位、12 类基础控件原语（上限 256 节点 / 16 层）与本地乐观草稿态 `PluginUiDrafts`。
- **频道协同 EasyTier 配置页（`easytier_config.rs`）**：
  - 房间名/密钥/基础节点/默认 IP 严格与当前 RushHush 频道 `MeshTicket` 保持一致。
  - 「局域网联机 (TUN)」拆分为 **`联机控制台`** 与 **`EasyTier 配置`** 双子 Tab（亦可从「插件管理」卡片点「配置 EasyTier」直达），覆盖 5 组对齐 `easytier-game` 的配置项（基础/游戏加速与 UDP 广播中继/NAT 穿透与加密/虚拟网卡与子网与端口转发/自定义内核与日志与脱敏预览）。
  - 语音 P2P 会话强制锁定 `enable_tun = false`、`private_mode = true` 与默认加密，仅安全继承网络传输调优项。
- **完整客户端能力**：多服务器实例、附件收发（原生文件选择、窗口拖拽上传、缩略图缓存、大图预览与另存为）、管理员频道配置覆盖页、成员右键菜单、全局按键说话（PTT）。

## 目录结构

```text
.github/workflows/
├── ci.yml                              # Windows / Linux / macOS cargo check + cargo test 门禁
└── release.yml                         # Win(.zip) / Linux(.tar.gz) / macOS(.app + .dmg) 发布 Release
packaging/macos/
└── Info.plist.template                 # macOS .app 元数据与麦克风/本地网络权限声明模板
scripts/
└── package-macos.sh                    # 一键生成 RushHush.app、Ad-hoc 自签名与 .dmg 安装镜像
src-tauri/
├── Cargo.toml                          # 双二进制目标：rushhush-desktop + rushhush-plugin-easytier
├── plugins/rushhush.easytier/
│   └── manifest.json                   # EasyTier 外置插件清单
├── binaries/                           # 可选随包 easytier-core-<target-triple>[.exe]
├── icons/                              # 应用图标资源
├── tests/
│   └── plugin_easytier_ipc.rs          # 真实子进程 E2E IPC / 配置 RPC / 崩溃隔离测试
└── src/
    ├── main.rs                         # iced 0.14 多窗口主程序与全部 UI 视图
    ├── lib.rs                          # rushhush_desktop_core 库导出
    ├── ui_theme.rs                     # 中性石墨灰配色与控件样式
    ├── api_client.rs                   # REST / WS 客户端（动态能力上报 + 附件上传/下载）
    ├── config_store.rs                 # 客户端配置持久化（含 disabled_plugins / overlay_*）
    ├── easytier_config.rs              # EasyTier 5 组用户配置、互斥校验与频道票据合并
    ├── sidecar.rs                      # easytier-core 启停、CLI/TOML 生成与 120 行日志排空
    ├── commands.rs                     # AppRuntime、票据合并与原生音频控制封装
    ├── native_audio.rs                 # cpal 0.18 原生采集/混音/提示音
    ├── audio_dsp.rs                    # DeepFilterNet3 + RNNoise + 80Hz HPF + VAD Gate
    ├── audio_quality.rs                # 四档 Opus 码率与自适应上限
    ├── audio_frame.rs                  # 16B Opus-over-EasyTier 帧头编解码
    ├── jitter_buffer.rs                # 乱序重排与密钥版本校验
    ├── p2p_engine.rs / p2p_bridge.rs   # P2P UDP 桥接与 RTT 探测
    ├── sfu_client.rs                   # webrtc 0.17 SFU 客户端
    ├── overlay.rs                      # 悬浮窗定位、热键轮询与 Win32 工具窗样式
    ├── ptt.rs                          # 全局按键说话
    ├── plugin_manifest.rs              # 插件目录扫描、ID 校验与 SHA-256 校验
    ├── plugin_ipc.rs                   # Named Pipe / UDS + 9B 分帧 + 令牌鉴权
    ├── plugin_ui.rs                    # 声明式 UiNode、槽位校验与 PluginUiDrafts
    ├── plugin_host.rs                  # PluginHost、Builtin Fallback 与类型化 RPC
    └── bin/plugin_easytier.rs          # 独立双会话 rushhush-plugin-easytier 插件进程
```

## 插件与配置目录优先级

- **插件查找顺序**（高优先级同名 `id` 覆盖低优先级）：
  1. 用户插件目录：Windows `%APPDATA%\RushHush\plugins\<id>\manifest.json`；Unix `$XDG_CONFIG_HOME/rushhush/plugins/<id>/manifest.json` 或 `~/.config/rushhush/plugins/<id>/manifest.json`
  2. 随安装包目录：`<exe_dir>/plugins/<id>/manifest.json`、macOS `.app/Contents/Resources/plugins/<id>/manifest.json`（及开发态 `src-tauri/plugins/` / `<exe_dir>` 同级二进制探针）
  3. 内置兜底（`BuiltinFallback`）：未发现外置 `rushhush-plugin-easytier` 时自动启用内置双槽适配层
- **EasyTier 配置路径**：`%APPDATA%\RushHush\plugins\rushhush.easytier\config.json`（或 Unix `$XDG_CONFIG_HOME/rushhush/plugins/rushhush.easytier/config.json`；测试可用 `RUSHHUSH_EASYTIER_CONFIG_PATH` 覆盖）。

## 构建前置依赖

- **Rust**：stable 工具链
- **Linux 额外依赖**：
  ```bash
  sudo apt-get install -y --no-install-recommends \
    pkg-config libasound2-dev libgtk-3-dev \
    libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev
  ```

## 构建与测试

```bash
cd src-tauri

# 静态检查全部目标（含主程序、插件二进制与集成测试）
cargo check --all-targets

# 运行单元测试与真实插件进程 E2E IPC 测试
cargo test

# 构建 Release 双二进制产物（rushhush-desktop 与 rushhush-plugin-easytier）
cargo build --release
```

> Release 构建完成后产物位于 `src-tauri/target/release/`（Windows 为 `rushhush-desktop.exe` 和 `rushhush-plugin-easytier.exe`）。

### macOS 打包为 `.app` 与 `.dmg`

在 macOS 上可直接运行打包脚本，自动编译 Release 二进制、从 `icon.png` 生成 `AppIcon.icns`、组装标准 `RushHush.app`（含 `Info.plist` 麦克风权限声明与 `rushhush-plugin-easytier`）、执行 Ad-hoc 自签名并封装为 `.dmg`：

```bash
bash scripts/package-macos.sh
# 产物位于 dist/RushHush.app 与 dist/rushhush-desktop-macos-arm64.dmg
```

- 如后续具备 Apple Developer 证书，可通过环境变量 `MACOS_SIGN_IDENTITY="Developer ID Application: ..."` 指定正式签名身份。
- **未公证（Ad-hoc 自签名）版本首次打开说明**：将 `RushHush.app` 拖入「应用程序」后，如 macOS 提示“无法验证开发者”或“已损坏”，可右键点击 `RushHush.app` 选择「打开」，或在终端执行一次 `xattr -cr /Applications/RushHush.app` 后正常双击启动（麦克风权限将正确归属到 **RushHush** 而非终端）。

## GitHub Actions 与 Release

- `.github/workflows/ci.yml`：在 `ubuntu-latest`、`windows-latest` 与 `macos-latest` 执行 `cargo check --all-targets` 与 `cargo test`。
- `.github/workflows/release.yml`：推送 `v*` 标签时构建 Windows（`.zip`）/ Linux（`.tar.gz`）/ macOS（`.app` + `.dmg`）发行包，将 `rushhush-plugin-easytier(.exe)` 与 `manifest.json` 一并打包并发布 GitHub Release（附 `SHA256SUMS.txt`）。

## LGPL-3.0 合规说明

`easytier-core` 以独立子进程形式运行，不与主客户端或插件二进制静态链接；用户可在 **「EasyTier 配置 → 内核路径、日志与工具」** 中随时指定/替换自定义 `easytier-core` 可执行文件。详见 [`THIRD_PARTY_NOTICES.md`](https://github.com/RushHush/rushhush-docs/blob/main/THIRD_PARTY_NOTICES.md)。

## 生态仓库

[`rushhush-docs`](https://github.com/RushHush/rushhush-docs) · [`rushhush-server`](https://github.com/RushHush/rushhush-server) · [`rushhush-web`](https://github.com/RushHush/rushhush-web) · [`rushhush-desktop`](https://github.com/RushHush/rushhush-desktop) · [`rushhush-mobile`](https://github.com/RushHush/rushhush-mobile) · [`rushhush-website`](https://github.com/RushHush/rushhush-website)
