# RushHush Desktop `audio-dsp` 扩展层设计与 MIT CLAP 宿主可行性评估报告（V2.5）

> **关联 Issue**：`RushHush/rushhush-desktop#10`  
> **状态**：Phase 2.5 前置基础设施已落地（`rushhush-core::audio_dsp_plugin`），V2.5 发行版 Go/No-Go 结论已明确。  
> **适用范围**：`rushhush-desktop`（Windows / macOS / Linux 纯 Rust `iced 0.14` + `rushhush-core`）。

---

## 1. 结论摘要与 V2.5 合入决策（Go / No-Go）

| 决策项 | 结论 | 依据 |
| :--- | :---: | :--- |
| **在 `rushhush-core` 预留纯 Rust `audio-dsp` 扩展层与 CLAP ABI 边界** | **GO（本期合入）** | 零新第三方依赖、零 WebView、零 C/C++ 工具链引入；默认语音管线（`slot = None`）零额外开销；实测完整插件槽护栏开销仅 **0.44 µs / 10ms 帧**（占实时预算 **< 0.005%**）。 |
| **在 V2.5 发行版中正式接入 MIT CLAP 音频插件宿主** | **条件 GO（仅限进程外 Sidecar 隔离模式）** | CLAP 为纯 C ABI + MIT 协议，无 VST3 授权/GPL 风险且线程模型清晰；但第三方原生 `.clap` 动态库为 C/C++ 非托管代码，进程内发生 `SIGSEGV`/`abort` 或 DLL 卸载残留线程时 `catch_unwind` **无法拦截**，会直接拖垮语音通话。**正式合入 V2.5 必须采用独立 `rushhush-plugin-clap-host` Sidecar 进程 + 共享内存环形缓冲（V2 `ShmFrame`）隔离**。 |
| **在主进程内直接 `dlopen`/`LoadLibrary` 加载任意第三方 `.clap`** | **NO-GO（禁止默认启用）** | 仅允许内部纯 Rust `AudioDspPluginStage`（如内置参数 EQ / 增益 / 限幅器）走 `InProcessGuarded`；任何第三方原生 `.clap` 必须走 `OutOfProcessSidecar`，仅开发调试模式可按需评估进程内直连。 |

> **排期与兼容性说明**：遵循已冻结的 Phase 2A 契约（`plugin-package-and-registry.md` §3.1），V2 阶段 `.rhplugin` 校验器继续拒绝 `kind: "audio-dsp"`，不阻塞 V2 主线交付；待 V2.5 正式发布时再启用 `manifest.json` 的 `kind: "audio-dsp"` 规则与独立 CLAP Sidecar 宿主。

---

## 2. 实时音频管线架构与安全护栏设计

### 2.1 与 `cpal` 实时回调的解耦关系

`rushhush-core::native_audio` 已将 OS 实时采集回调（`cpal::Stream`）与重型 DSP 推理（`DspChain`）解耦到独立采集工作线程。在此基础上，`audio_dsp_plugin` 进一步保证**即便在实时线程调用也不会阻塞或分配堆内存**：

```mermaid
flowchart LR
    MIC["cpal 输入回调线程\n(OS 实时线程 · 永不运行插件)"] -->|"有界队列推入"| WORKER["native_audio 独立 DSP 工作线程\n(48kHz Mono · 480 samples / 10ms)"]

    subgraph CHAIN["DspChain::process_frame"]
        HPF["HighPassFilter\n(80Hz)"]
        H1["Hook: PreSuppressor\n(可选 · 如第三方降噪)"]
        NS["NoiseSuppressor\n(RNNoise / DeepFilterNet3)"]
        H2["Hook: PostSuppressor\n(默认 · 如参数 EQ / 压缩)"]
        GATE["VadGate\n(噪声门 + Hangover)"]
        H3["Hook: PostGate\n(可选 · 如变声器 / 限幅)"]
        HPF --> H1 --> NS --> H2 --> GATE --> H3
    end

    WORKER --> HPF
    H3 --> OPUS["Opus / WebRTC SFU & EasyTier"]

    CTRL["UI / 插件控制线程\n(attach / detach / bypass / reset)"] -.->|"锁外 activate/deactivate\n纳秒级指针交换"| SLOT["Arc&lt;AudioDspPluginSlot&gt;\n(AtomicU8 快路径 + try_lock)"]
    SLOT -.->|"非阻塞调用 + 栈备份回滚\n+ 熔断自动旁路"| CHAIN
```

### 2.2 已落地的核心接口与实时安全不变式

代码位置：[`audio_dsp_plugin.rs`](../src-tauri/crates/rushhush-core/src/audio_dsp_plugin.rs)、[`audio_dsp.rs`](../src-tauri/crates/rushhush-core/src/audio_dsp.rs)。

1. **零开销默认路径**：
   - `DspChain::new(...)` 默认 `plugin_slot = None`，对既有语音管线零行为变化、零锁、零内存开销。
   - `DspChain::with_plugin_slot(...)` / `set_plugin_slot(...)` 按需挂载 `Arc<AudioDspPluginSlot>`，支持 `PreSuppressor` / `PostSuppressor` / `PostGate` 三个插入点，并遵守 `music_bypass`（音乐频道自动跳过内置 DSP 与语音插件）。
2. **永不阻塞音频线程（Non-blocking Hot Path）**：
   - `SlotState`（`Empty` / `Active` / `ManualBypass` / `Tripped`）与 `DspHookPoint` 均以 `AtomicU8` 存储；未挂载、手动旁路或已熔断时仅做一次 `Ordering::Acquire` 原子读即 `O(1)` 透明旁路。
   - 激活态使用 `Mutex::try_lock()`；控制线程热拔插瞬间若发生锁竞争，立即返回 `StageProcessOutcome::ContendedBypass` 透传原音频帧，**绝不自旋或阻塞等待**。
   - 耗时的 `stage.activate()`、`stage.deactivate()` 与 `Drop` 均严格在**锁外**执行，互斥锁仅保护一次指针交换。
3. **崩溃隔离与自动旁路熔断器（Circuit Breaker）**：
   - 每次调用插件前在栈上保存 `[f32; 480]` 原始帧备份（1,920 字节，**零堆分配**）。
   - **Panic 隔离**：通过 `catch_unwind(AssertUnwindSafe(...))` 捕获 Rust 插件 panic，立即回滚原始帧并默认**首帧即熔断**（`trip_on_panic = true`）。
   - **错误与异常值防御**：插件返回 `Err` 或输出任何非有限采样（`NaN` / `±Inf`）时，立即整帧回滚并累加连续错误计数；正常输出统一限幅至 `[-1.0, 1.0]` 保护下游 Opus 与扬声器。连续 3 帧错误即熔断。
   - **延迟预算熔断**：默认单帧预算 `5,000 µs`（10ms 语音帧的 50%），连续 3 帧超时即回滚并熔断至 `SlotState::Tripped`，后续帧走 `O(1)` 原子旁路，确保内置 Rust DSP 管线持续工作、用户仍可正常说话。
   - **受控恢复**：支持手动旁路 `set_manual_bypass(bool)` 与操作员显式重arm `reset_circuit_breaker()`（同样受 `catch_unwind` 保护）。

---

## 3. MIT 开源 CLAP 音频插件标准评估

### 3.1 为什么选择 CLAP 而非 VST3 / AU / LV2

| 维度 | **CLAP（推荐）** | VST3 | AU (AudioUnit) | LV2 |
| :--- | :--- | :--- | :--- | :--- |
| **开源协议** | **MIT**（无限制、无 NDA、无商业分成） | GPLv3 或 Steinberg 专有商业协议（与 MIT/宽松分发冲突） | Apple 平台专有 | ISC（自由） |
| **跨平台覆盖** | Windows / macOS / Linux 一等公民 | Windows / macOS / Linux | 仅 macOS / iOS | Linux 为主，Win/macOS 生态极少 |
| **ABI 与语言绑定** | 纯 C ABI（`clap_plugin_entry_t` / `clap_host_t` / `clap_plugin_t`） | C++ COM 风格虚表 | Obj-C / CoreAudio | C + RDF/Turtle 元数据 |
| **实时线程安全规范** | 规范级显式标注 `[main-thread]` / `[audio-thread]` / `[thread-safe]`，支持 `clap.thread-check` | 线程约束隐式、宿主间差异大 | 依赖 CoreAudio 约定 | 依赖扩展约定 |
| **语音插件生态趋势** | 现代 Rust（`nih-plug`）/ C++（JUCE + clap-juce-extensions）主流支持 | 最广但受协议限制 | 仅苹果生态 | 偏小众 |

### 3.2 Rust CLAP 宿主 Crate 选型评估

| 方案 | 协议 | C/C++ 构建依赖 | 适用阶段与定位 |
| :--- | :--- | :--- | :--- |
| **`rushhush_core::audio_dsp_plugin::clap`**（本期已实现） | MIT/项目内纯 Rust | **无** | 零外部依赖；定义 CLAP 1.2.x 版本兼容规则、跨平台路径发现、48kHz Mono/StereoDualMono 通道协商、50ms 延迟上限校验与 `ClapPluginBackend -> AudioDspPluginStage` 状态机适配器。 |
| **`clack-host` + `clack-extensions`（`0.2.x`）** | `MIT OR Apache-2.0` | **无**（基于纯 Rust FFI `clap-sys`，无需 CMake/LLVM） | **V2.5 推荐方案**：强类型安全封装 CLAP 宿主生命周期、`clap.audio-ports`、`clap.latency`、`clap.params`、`clap.state` 与线程检查；仅引入到独立 `rushhush-plugin-clap-host` Sidecar 二进制，不污染默认 `rushhush-core` 与 `rushhush-desktop` 依赖树。 |
| **`clap-sys`（低层 FFI）** | `MIT OR Apache-2.0` | **无** | 原始 `unsafe` C 结构体绑定；已被 `clack-host` 封装，不建议业务层直接手写 `unsafe` 胶水。 |

### 3.3 语音场景 ABI 协商与发现规则（已原型验证）

1. **跨平台发现路径（遵循 CLAP `entry.h` 规范）**：
   - **环境变量**：`CLAP_PATH`（优先扫描，Windows 以 `;` 分隔、macOS/Linux 以 `:` 分隔）。
   - **Windows**：`%COMMONPROGRAMFILES%\CLAP`、`%LOCALAPPDATA%\Programs\Common\CLAP`（`.clap` 动态库文件）。
   - **macOS**：`/Library/Audio/Plug-Ins/CLAP`、`~/Library/Audio/Plug-Ins/CLAP`（`.clap` CFBundle 目录）。
   - **Linux**：`/usr/lib/clap`、`~/.clap`（`.clap` 共享库文件）。
   - **RushHush 托管包（V2.5）**：`<user_plugins_dir>/<id>/<version>/` 内经 Ed25519 验签的 `kind: "audio-dsp"` 插件（高优先级，且与系统全局 CLAP 目录隔离提示风险）。
2. **48kHz 10ms 单声道语音协商策略**：
   - ABI 版本：`clap_version.major >= 1`（遵循 `clap_version_is_compatible`）。
   - 类型过滤：必须声明 `audio-effect` 特性，拒绝纯乐器（`instrument`）。
   - 通道桥接：原生 1-in/1-out 走 `MonoDirect`；桌面端最常见的 2-in/2-out 立体声插件自动走 `StereoDualMono`（单声道复制到 L/R、输出 `0.5 * (L + R)` 混回单声道），使用适配器内预分配 `[f32; 480]` 缓冲区，热路径**零堆分配**。
   - 前瞻延迟上限：通过 `clap.latency` 查询插件算法延迟，默认拒绝超过 **`2,400 samples`（50ms @ 48kHz）** 的重型母带插件，避免破坏实时语音通话交互性。
   - 卸载状态机：严格保证 `stop_processing()` 先于 `deactivate()` 调用，并在 `Drop` 时自动兜底，避免违反 CLAP 生命周期导致 C/C++ 插件崩溃。

---

## 4. 进程内 vs 进程外崩溃隔离权衡分析

| 对比维度 | **方案 A：`InProcessGuarded`（主进程内）** | **方案 B：`OutOfProcessSidecar`（独立 CLAP 宿主进程，推荐）** |
| :--- | :--- | :--- |
| **Rust Panic / 错误 / NaN / 超时** | ✅ `catch_unwind` + 栈回滚 + 熔断器完全拦截 | ✅ 同等拦截，且超时上限可硬约束在 IPC 等待窗口内（`<= 4ms`） |
| **原生 C/C++ `SIGSEGV` / `SIGABRT` / 栈溢出** | ❌ **致命缺陷**：直接终止整个 `rushhush-desktop` 主进程，通话立即掉线 | ✅ **完全隔离**：仅 CLAP Sidecar 进程退出；主进程在 1 帧（10ms）内自动旁路回退至内置 Rust DSP，说话完全不中断 |
| **热卸载与 DLL 残留风险** | ❌ Windows `FreeLibrary` 卸载仍有后台线程或静态析构缺陷的 C++ 插件极易在稍后崩掉宿主 | ✅ 直接结束子进程，OS 100% 回收内存、句柄、线程与 DLL 映像 |
| **GUI 窗口与事件循环冲突** | ❌ 第三方 `clap.gui`（Win32/Cocoa/X11/OpenGL）易与 `iced 0.14` WGPU 渲染或主线程消息泵冲突 | ✅ Sidecar 拥有独立窗口消息循环，或通过 declarative 参数映射由 `iced` 原生渲染参数滑块 |
| **单帧处理开销（估算 / 实测）** | 极低（实测框架开销 **0.44–0.53 µs**） | 极低且可控：共享内存 SPSC 环形缓冲（V2 `ShmFrame`）+ OS 事件唤醒约 **15–80 µs / 帧**（占 10ms 帧预算 **0.15%–0.80%**） |
| **工程复杂度** | 低 | 中（可直接复用 Phase 2C 的 V2 `ShmFrame` 与 V1/V2 鉴权 IPC 总线） |

### 架构推荐结论（混合分层策略）

1. **第一方 / 内置纯 Rust DSP 阶段**（参数 EQ、限幅器、增益、轻量变声）：采用 `InProcessGuarded`，享受亚微秒级开销与完整内存安全。
2. **第三方原生 `.clap` 音频插件（V2.5）**：**强制采用 `OutOfProcessSidecar`**（独立可执行文件 `rushhush-plugin-clap-host`，内部集成 `clack-host`），通过共享内存传递 480-sample `f32` PCM 帧；DSP 工作线程等待 Sidecar 响应严格设置 `<= 4ms` 有界超时，一旦超时、进程崩溃或 EOF，立即触发 `AudioDspPluginSlot` 熔断器并无缝回退至内置 Rust DSP 管线。

---

## 5. 性能与延迟实测基准报告

### 5.1 测试环境与复现命令

- **硬件**：AMD Ryzen 7 9700X（8C / 16T @ 3800 MHz）
- **系统**：Windows 11 Pro（10.0.26200）
- **工具链**：`rustc 1.100.1 (20ddd0171 2026-11-25)`，编译模式 `--release`
- **音频规格**：48,000 Hz 单声道，10 ms / 帧（`480 samples`），单帧实时硬预算 **10,000 µs**，插件默认熔断预算 **5,000 µs**
- **复现命令**（在 `src-tauri/` 目录执行）：

```powershell
cargo test -p rushhush-core --release --locked -- --ignored --nocapture benchmark_audio_dsp_plugin_overhead
```

### 5.2 实测数据汇总

| # | 测试场景（每帧 480 samples / 10ms） | 样本帧数 `n` | Mean (µs) | p50 (µs) | p95 (µs) | p99 (µs) | Max (µs) | 实时预算占比 (`mean / 10ms`) |
| :-: | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | **Baseline**：`HPF + RNNoise + Gate`（`slot = None`） | 10,000 | 30.72 | 31.20 | 35.90 | 47.80 | 141.80 | 0.31% |
| 2 | `HPF + RNNoise + Gate` + **Empty Slot**（空槽原子快路径） | 10,000 | 28.98 | 26.10 | 35.00 | 45.90 | 205.50 | 0.29% |
| 3 | `HPF + RNNoise + Gate` + **`PassThroughStage`** | 10,000 | 27.78 | 26.10 | 34.60 | 46.60 | 680.10 | 0.28% |
| 4 | `HPF + RNNoise + Gate` + **`ParametricEqStage`**（2.5kHz Peaking EQ） | 10,000 | 28.45 | 26.60 | 36.00 | 48.60 | 268.50 | 0.28% |
| 5 | `HPF + RNNoise + Gate` + **`ClapHostStageAdapter`（MonoDirect）** | 10,000 | 27.51 | 26.00 | 34.30 | 51.20 | 178.60 | 0.28% |
| 6 | `HPF + RNNoise + Gate` + **`ClapHostStageAdapter`（StereoDualMono）** | 10,000 | 27.23 | 26.00 | 33.50 | 44.20 | 212.90 | 0.27% |
| 7 | `HPF + RNNoise + Gate` + **Tripped Bypass**（Panic 熔断后旁路） | 10,000 | 27.39 | 25.80 | 34.00 | 42.30 | 157.90 | 0.27% |
| 8 | **纯槽框架隔离开销**：`PassThroughStage`（不含内置 DSP） | 10,000 | **0.44** | 0.40 | 0.50 | 0.60 | 28.70 | **< 0.01%** |
| 9 | **纯 EQ 阶段隔离开销**：`ParametricEqStage`（不含内置 DSP） | 10,000 | **1.13** | 1.10 | 1.20 | 1.30 | 17.60 | **0.01%** |
| 10 | **纯 CLAP 适配器隔离开销**：`StereoDualMono`（不含内置 DSP） | 10,000 | **0.53** | 0.50 | 0.60 | 0.80 | 10.20 | **0.01%** |
| 11 | **Baseline**：`HPF + DeepFilterNet3 + Gate`（强降噪模式） | 500 | 81.00 | 82.70 | 111.40 | 163.50 | 303.30 | 0.81% |
| 12 | `HPF + DeepFilterNet3 + Gate` + **`ParametricEqStage`** | 500 | 77.97 | 82.20 | 102.20 | 125.90 | 252.80 | 0.78% |

### 5.3 关键数据解读

1. **框架开销可忽略不计**：单帧完整走完「原子态检查 → `try_lock` → 1,920B 栈备份 → `catch_unwind` → `NaN/Inf` 检查与限幅 → `Instant` 延迟记账」的隔离均值仅 **0.44 µs**（p99 **0.60 µs**），不到 10ms 实时帧预算的 **万分之零点五**。
2. **CLAP StereoDualMono 通道桥接几乎零成本**：含每帧输出缓冲清零（防 `CLAP_PROCESS_SLEEP` 复播旧帧）及双声道复制/下混，隔离均值仅 **0.53 µs/帧**（仅比纯透传多 **~0.09 µs**），证明零堆分配预分配缓冲方案在桌面端 2×2 立体声 CLAP 插件桥接上不存在性能瓶颈。
3. **重型降噪叠加仍有充裕余量**：开启内置 `DeepFilterNet3` 神经网络降噪并串联参数 EQ，均值约 **78–81 µs/帧**（p99 **126–164 µs**，占 10ms 实时预算 **< 0.9%**；不同负载下约 **0.8%–1.2%**），为未来 V2.5 进程外 CLAP Sidecar（预估 15–80 µs IPC + 插件自身 0.2–2.0 ms DSP）保留了 **> 9.5 ms**（及插件熔断红线内 **> 4.5 ms**）的安全余量。
4. **单帧偶发抖动与熔断器抗抖动性**：Windows 常规线程调度下 10,000 帧的 `max` 偶发毛刺约 `0.14–0.68 ms`（系统高负载下可达 ~2 ms），均远低于 `5,000 µs` 阈值；结合「连续 3 帧超预算才熔断」的迟滞策略，可避免 OS 调度毛刺导致误旁路，同时在插件真正卡死/死循环时 30ms 内快速切断保护通话。

---

## 6. V2.5 正式落地路线图（前置条件）

基于本评估结论，正式将 CLAP 合入 V2.5 发行版按以下 3 个增量阶段实施（不侵入 V2 主线）：

1. **V2.5-M1（复用 Phase 2C 共享内存通道）**：
   - 将 `NativeAudioEngine` 的 `DspChain` 构造接入可共享的 `Arc<AudioDspPluginSlot>`，并在 `NativeAudioMetrics` 中透出 `AudioDspSlotSnapshot` 状态（激活 / 旁路 / 熔断原因 / 延迟耗时）。
2. **V2.5-M2（独立 CLAP Sidecar 宿主 `rushhush-plugin-clap-host`）**：
   - 新增独立 workspace crate（不加入默认 `rushhush-desktop` 依赖），采用 `clack-host` + `clack-extensions`（MIT/Apache-2.0）加载 `.clap` 动态库；
   - 实现 `ShmClapProxyBackend: ClapPluginBackend`，通过 V2 `ShmFrame` 共享内存环形缓冲 + 有界超时（4ms）接入 `ClapHostStageAdapter`。
   - UI 层默认优先通过 `clap.params` 映射为 `iced` 原生声明式参数面板，避免嵌入式外部原生窗口冲突。
3. **V2.5-M3（清单契约升级与签名信任）**：
   - 升级 `plugin-manifest-v2.schema.json`（或 V2.5 增量版），放开 `kind: "audio-dsp"` 与平台原生 `.clap` 入口校验；
   - 系统全局扫描到的未签名第三方 `.clap` 插件须经用户显式授权（复用 Phase 2A 信任确认框与风险徽标），默认关闭自动加载。
