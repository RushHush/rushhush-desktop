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
  - **独立插件仓库 [`rushhush-plugins`](https://github.com/RushHush/rushhush-plugins) + Builtin Fallback**：官方外置插件（`rushhush.easytier`、`rushhush.screenshare`）已迁移至官方插件仓库统一维护与分发（默认插件库 `https://rushhush.github.io/rushhush-plugins/index.json`）；未安装外置 `rushhush-plugin-easytier` 时主程序自动启用 `BuiltinFallback`（单 `easytier-core` 进程 Game LAN 优先，语音 P2P 附加其上）。
  - **声明式 UI 热拔插**：提供 **「设置 → 插件管理」** Tab、`VoiceDockAction` 与 `OverlayBadge` 槽位、12 类基础控件原语（上限 256 节点 / 16 层）与本地乐观草稿态 `PluginUiDrafts`。
- **频道协同 EasyTier 配置页（`easytier_config.rs`）**：
  - 房间名/密钥/基础节点/默认 IP 严格与当前 RushHush 频道 `MeshTicket` 保持一致。
  - 「局域网联机 (TUN)」拆分为 **`联机控制台`** 与 **`EasyTier 配置`** 双子 Tab（亦可从「插件管理」卡片点「配置 EasyTier」直达），覆盖 5 组对齐 `easytier-game` 的配置项（基础/游戏加速与 UDP 广播中继/NAT 穿透与加密/虚拟网卡与子网与端口转发/自定义内核与日志与脱敏预览）。
  - 语音 P2P 会话强制锁定 `enable_tun = false`、`private_mode = true` 与默认加密，仅安全继承网络传输调优项。
- **完整客户端能力**：多服务器实例、附件收发（原生文件选择、窗口拖拽上传、缩略图缓存、大图预览与另存为）、管理员频道配置覆盖页、成员右键菜单、全局按键说话（PTT）。

## 目录结构

```text
.github/workflows/
├── ci.yml                              # Windows & Linux cargo check/test --workspace 门禁
└── release.yml                         # Win/Linux/macOS 构建并打包主程序与插件发布 Release
src-tauri/                              # Cargo Workspace 根（共享 Cargo.lock 与 target/）
├── Cargo.toml                          # [workspace] + rushhush-desktop 主程序包
├── build.rs                            # Windows 图标资源嵌入（icons/app.rc）
├── binaries/                           # 可选随包 easytier-core-<target-triple>[.exe]
├── icons/                              # 应用图标资源
├── src/                                # rushhush-desktop：纯 Rust iced 0.14 UI 外壳（零 WebView）
│   ├── main.rs                         # iced 0.14 多窗口主程序与全部 UI 视图
│   └── ui_theme.rs                     # 中性石墨灰配色与控件样式
└── crates/
    └── rushhush-core/                  # 核心库 rushhush_core（音频 / SFU / 信令 / 插件宿主，无 UI 依赖）
        └── src/
            ├── lib.rs                  # 模块导出 + dev_asset_root()（开发态 binaries/ icons/ 定位）
            ├── api_client.rs           # REST / WS 客户端（动态能力上报 + 附件上传/下载）
            ├── config_store.rs         # 客户端配置持久化（含 disabled_plugins / overlay_*）
            ├── easytier_config.rs      # EasyTier 5 组用户配置、互斥校验与频道票据合并
            ├── sidecar.rs              # easytier-core 启停、CLI/TOML 生成与 120 行日志排空
            ├── commands.rs             # AppRuntime、票据合并与原生音频控制封装
            ├── native_audio.rs         # cpal 0.18 原生采集/混音/提示音
            ├── audio_dsp.rs            # DeepFilterNet3 + RNNoise + 80Hz HPF + VAD Gate
            ├── audio_quality.rs        # 四档 Opus 码率与自适应上限
            ├── audio_frame.rs          # 16B Opus-over-EasyTier 帧头编解码
            ├── jitter_buffer.rs        # 乱序重排与密钥版本校验
            ├── p2p_engine.rs / p2p_bridge.rs # P2P UDP 桥接与 RTT 探测
            ├── sfu_client.rs           # webrtc 0.17 SFU 客户端
            ├── overlay.rs              # 悬浮窗定位、热键轮询与 Win32 工具窗样式
            ├── ptt.rs                  # 全局按键说话
            ├── plugin_manifest.rs      # 插件目录扫描、ID 校验与 SHA-256 校验
            ├── plugin_ipc.rs           # Named Pipe / UDS + 9B 分帧 + 令牌鉴权
            ├── plugin_ui.rs            # 声明式 UiNode、槽位校验与 PluginUiDrafts
            └── plugin_host.rs          # PluginHost、Builtin Fallback 与类型化 RPC
```

## 插件与配置目录优先级

- **插件查找顺序**（高优先级同名 `id` 覆盖低优先级）：
  1. 用户插件目录：Windows `%APPDATA%\RushHush\plugins\<id>\manifest.json`；Unix `$XDG_CONFIG_HOME/rushhush/plugins/<id>/manifest.json` 或 `~/.config/rushhush/plugins/<id>/manifest.json`
  2. 随安装包目录：`<exe_dir>/plugins/<id>/manifest.json`（及开发态 `src-tauri/plugins/` / 同级二进制探针）
  3. 内置兜底（`BuiltinFallback`）：未发现外置 `rushhush-plugin-easytier` 时自动启用内置 EasyTier 适配层
- **官方插件仓库**：所有官方收录插件（源码与已签名 `.rhplugin` 发布包）均位于 [`RushHush/rushhush-plugins`](https://github.com/RushHush/rushhush-plugins)，默认插件库索引地址为 `https://rushhush.github.io/rushhush-plugins/index.json`。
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

# 静态检查整个 workspace 全部目标（rushhush-core、主程序、插件二进制与集成测试）
cargo check --workspace --all-targets

# 运行全部单元测试与真实插件进程 E2E IPC 测试
cargo test --workspace

# 构建 Release 客户端产物（rushhush-desktop）
cargo build --workspace --release
```

> Release 构建完成后产物位于 `src-tauri/target/release/`（Windows 为 `rushhush-desktop.exe`）；官方插件由 [`RushHush/rushhush-plugins`](https://github.com/RushHush/rushhush-plugins) 独立构建和分发。

## GitHub Actions 与 Release

- `.github/workflows/ci.yml`：在 `ubuntu-latest` 与 `windows-latest` 执行 `cargo check --workspace --all-targets`、`cargo test --workspace` 与 `--no-default-features` 检查。
- `.github/workflows/release.yml`：推送 `v*` 标签时构建 Windows / Linux / macOS 发行包并发布 GitHub Release（附 `SHA256SUMS.txt`）；官方插件通过 `RushHush/rushhush-plugins` 插件库单独分发。

## LGPL-3.0 合规说明

`easytier-core` 以独立子进程形式运行，不与主客户端或插件二进制静态链接；用户可在 **「EasyTier 配置 → 内核路径、日志与工具」** 中随时指定/替换自定义 `easytier-core` 可执行文件。详见 [`THIRD_PARTY_NOTICES.md`](https://github.com/RushHush/rushhush-docs/blob/main/THIRD_PARTY_NOTICES.md)。

## 生态仓库

[`rushhush-docs`](https://github.com/RushHush/rushhush-docs) · [`rushhush-server`](https://github.com/RushHush/rushhush-server) · [`rushhush-web`](https://github.com/RushHush/rushhush-web) · [`rushhush-desktop`](https://github.com/RushHush/rushhush-desktop) · [`rushhush-plugins`](https://github.com/RushHush/rushhush-plugins) · [`rushhush-mobile`](https://github.com/RushHush/rushhush-mobile) · [`rushhush-website`](https://github.com/RushHush/rushhush-website)
