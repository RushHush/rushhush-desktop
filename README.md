# RushHush Desktop (Tauri v2)

Windows / macOS / Linux 桌面客户端，直接复用 `../rushhush-web` 前端，并在 Rust 层提供：
- **Tauri v2 桌面壳**：独立桌面窗口、自定义服务器地址连接（支持自托管实例与 `tauri.localhost` CORS）、`mesh_*` / `game_lan_*` / `audio_dsp_status` IPC 命令桥接。
- **EasyTier Sidecar 托管**（`externalBin` 内置 `easytier-core`，免单独安装，LGPL-3.0 进程隔离）：语音默认 `--no-tun` + `--private-mode true`，游戏局域网联机可按需开启 TUN 并导出 `easytier.toml`。
- **纯 Rust 多档降噪与 `cpal` 原生音频**（48kHz / 480 samples / 10ms）：默认内置 **`nnnoiseless`**（RNNoise，BSD-3）与强力档 **`deep-filter-rt`**（DeepFilterNet3，MIT/Apache-2.0），通过 `cpal 0.18` 提供原生麦克风采集/回环与 `80Hz HPF -> NS -> VAD Gate (250ms hangover)` 管线。
- **原生 Opus-over-EasyTier 用户态音频帧与抖动缓冲**：16 字节帧头编解码、密钥版本校验、探测 ping/pong RTT 计算。

## 目录结构

```text
src-tauri/
├── tauri.conf.json          # Tauri v2 配置（指向内嵌 dist 与 externalBin easytier-core）
├── build.rs                 # tauri-build 构建脚本
├── icons/                   # icon.png / icon.ico
├── binaries/                # 各平台 easytier-core-<target-triple>[.exe]（已加入 .gitignore）
├── Cargo.toml
└── src/
    ├── main.rs              # Tauri v2 入口与 IPC 命令注册
    ├── lib.rs               # 共享核心模块导出
    ├── commands.rs          # AppRuntime 状态、serde camelCase IPC、sidecar 路径解析
    ├── sidecar.rs           # easytier-core 进程生命周期、CLI 参数与 TOML 导出
    ├── audio_dsp.rs         # 纯 Rust RNNoise (nnnoiseless) + DeepFilterNet3 (deep-filter-rt) + 80Hz 高通 + VAD 噪声门
    ├── native_audio.rs      # cpal 0.18 原生麦克风采集/扬声器回环与实时指标
    ├── audio_frame.rs       # Opus-over-EasyTier 16 字节帧头编解码
    ├── jitter_buffer.rs     # 乱序重排与过期密钥帧过滤
    └── p2p_engine.rs        # 用户态 UDP 音频发送与 RTT 探测
```

## 构建与测试

```powershell
# 1. 构建共享前端
pnpm --dir ..\rushhush-web build

# 2. 运行 Rust 核心单元测试（Release 模式，含真实 DeepFilterNet3 / RNNoise 帧处理测试）
cd src-tauri
cargo test --lib --release

# 3. 构建 Tauri v2 桌面端 Release 可执行文件（默认启用 custom-protocol 与 deepfilternet，无黑框控制台）
cargo build --release
```

> 说明：Windows 正式打包时建议开启代码签名，并仅在用户显式启用“游戏局域网联机（TUN）”时释放 Wintun 驱动。
