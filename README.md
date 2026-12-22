# RushHush Desktop (Tauri v2)

Windows / macOS / Linux 桌面客户端，复用 `../rushhush-web` 前端，并在 Rust 层提供：
- **EasyTier Sidecar 托管**（`externalBin` 内置 `easytier-core`，免单独安装，LGPL-3.0 进程隔离）
- **原生 Opus-over-EasyTier 用户态音频通道**（免提权、不抢系统代理）
- **桌面原生能力**（Phase 2+）：全局按键说话（PTT）、系统托盘、设备热切换、可选 RNNoise、屏幕共享与可选 TUN 联机

## 目录结构

```text
src-tauri/
├── tauri.conf.json          # Tauri v2 配置（指向 ../rushhush-web 与 externalBin easytier-core）
├── binaries/                # 放置各平台 easytier-core-<target-triple>[.exe]（已加入 .gitignore）
├── Cargo.toml
└── src/
    ├── main.rs              # 桌面入口（Phase 2 接入 Tauri runtime）
    ├── sidecar.rs           # easytier-core 进程生命周期与参数构建
    └── audio_frame.rs       # Opus-over-EasyTier 16 字节帧头编解码（对齐 specs/mesh-ticket.md）
```

> 说明：Windows 正式打包时建议开启代码签名，并仅在用户显式启用“虚拟局域网联机（TUN）”时释放 Wintun 驱动。
