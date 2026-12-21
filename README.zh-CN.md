# RIV — Real-time Interactive Video

[English](README.md) · [快速开始](#快速开始) · [性能对比](#性能对比) · [Rust 接入](hybrid/README.md#rust-integration) · [协议格式](docs/README.md) · [复现实验](bench/README.md)

RIV（实时交互视频）是一套面向远程桌面等交互场景的视频传输协议及其 Rust 参考实现。画面不变时通常不发包，编辑文字和滚动文档时优先发送无损增量，连续运动时可切换到 AV1、HEVC 或 H.264。

**窗口里播放视频，窗口外的文字仍能无损。** [空间分区模式](hybrid/README.md#spatial-encoding)将视频窗口单独裁剪编码，框外桌面继续无损更新。即使切到全屏视频，两端也会保留最后一张无损桌面，切回编辑器时可以接着发增量。

## 性能对比

**1080p60 桌面：RIV Core 在 CPU 上的编码耗时中位数为 0.73 ms/帧，全部 480 帧逐像素无损。** 测试覆盖打字、滚动文档、拖动窗口和图表更新四组合成片段。相比目标码率为 8 Mbps 的三种 NVENC 硬件编码，RIV Core 的数据量减少了 **33.5%–51.5%**。

| 编码格式 | 编码硬件 | 每帧耗时中位数 | 每帧耗时 P95 | 编码数据量 |
| --- | --- | ---: | ---: | ---: |
| **RIV Core** | **CPU** | **0.73 ms** | **1.43 ms** | **3.23 MB** |
| H.264 | NVENC | 3.03 ms | 3.93 ms | 6.35 MB |
| HEVC | NVENC | 3.45 ms | 5.14 ms | 4.85 MB |
| AV1 | NVENC | 2.87 ms | 4.24 ms | 6.66 MB |

RIV Core 在 Intel Core i9-13980HX 上用 4 个工作线程无损编码 RGB24；RTX 4080 Laptop GPU 使用 NVENC P4 预设有损编码 4:2:0 视频。输入已分别预载到内存和显存。表中耗时只覆盖编码，不代表端到端延迟，两种方案也不是等画质比较。

**什么时候 NVENC 更合适？** 将目标码率降至 4 Mbps，同一组桌面画面用 HEVC 编码只需 3.10 MB，略小于 RIV Core。换成一段 120 帧的全屏合成动画，8 Mbps 的 NVENC AV1 既快又省：每帧耗时中位数为 2.80 ms，总计 2.01 MB；无损的 RIV Core 则为 5.70 ms、203.55 MB。这也是 [RIV Hybrid](hybrid/README.md) 在持续运动时切换到视频编码的原因。

[分场景与码率对比](docs/performance.md#riv-core-versus-nvenc) · [复现测试](docs/performance.md#replay-the-cpu-and-nvenc-tests) · [更多性能测试](#更多性能测试)

## 快速开始

安装[稳定版 Rust](https://www.rust-lang.org/tools/install)，在仓库根目录运行。示例自带输入，不需要 GPU、Python 或网络服务。

```sh
cargo run --locked -p riv-hybrid --example roundtrip
cargo test --locked --workspace
```

[示例](hybrid/examples/roundtrip.rs) 连续提交黑屏、相同画面和一个像素的变化，并逐帧检查解码结果。第二帧没有发包，所以第三帧仍引用第一帧：

```text
tick=1 base=0 bytes=32
tick=2 HOLD
tick=3 base=1 bytes=50
```

## 在项目中使用

项目处于实验阶段，提供编解码库、会话协议和本地回放工具，不包含桌面采集、键鼠控制或可直接部署的远程桌面服务。

在 `Cargo.toml` 里添加 `riv-hybrid` 即可使用会话协议和 Core。Windows x64 的 GPU 后端可选：

```toml
[dependencies]
riv-hybrid = { git = "https://github.com/sqlpxc/riv", tag = "v0.1.2" }

[target.'cfg(all(windows, target_arch = "x86_64"))'.dependencies]
riv-gpu = { git = "https://github.com/sqlpxc/riv", tag = "v0.1.2" }
```

收发端请使用同一版本。已有传输通道的应用可参考[消息收发和画布更新](hybrid/README.md#ordered-messages-and-native-canvas-output)。[发布页](https://github.com/sqlpxc/riv/releases)提供 Windows 和 Linux x64 回放工具、浏览器解码器及 SHA-256 校验值。

## 项目结构

| 模块 | Rust 包 | 职责 |
| --- | --- | --- |
| [RIV Core](core/README.md) | `riv-core` | 在 CPU 上无损压缩和还原 RGB24 屏幕画面，可独立使用 |
| [RIV Hybrid](hybrid/README.md) | `riv-hybrid` | 管理会话，组合无损桌面和视频子区域，支持整帧切换、HOLD、分片修复和码率反馈 |
| [RIV Web](web/README.md) | `riv-web` | 可选的浏览器 Wasm 接口，复用 Hybrid 的原生 `CanvasDecoder`，视频可交给 WebCodecs |
| [RIV GPU](gpu/README.md) | `riv-gpu` | 可选的 Windows x64 后端，接入 D3D11 纹理、检测变化并调用 NVENC 编码 |

只用无损模式不需要显卡。当前提供的 AV1、HEVC 和 H.264 编码后端使用 NVIDIA NVENC；应用也可以通过 [Rust 接口](hybrid/README.md#rust-integration)接入其他编解码器。

两个命令行工具都从文件读取数据，不会覆盖已有输出。示例用 `*.core.riv` 表示独立无损文件，用 `*.hybrid.riv` 表示会话录像。两者布局不同，请用对应的工具解码。没有输入文件时，可用[合成场景](bench/README.md)生成一段 RGB24。

```sh
cargo run --locked -p riv-core -- --help
cargo run --locked -p riv-hybrid -- --help
```

开发阶段仅维护当前[协议格式](docs/README.md)，收发端需同步更新。双方只协商视频编码器，列字典首帧和滚动图集由发送端自动选择。

## 更多性能测试

### 1080p 桌面与视频：CPU + NVIDIA NVENC 硬件编码

在[编辑器与全屏视频切换测试](docs/performance.md#hybrid-versus-video-only)中，两种方案都使用 RTX 4080 Laptop GPU 的 NVENC 硬件编码器。全程视频方案把每个变化帧交给 NVENC；RIV Hybrid 用 CPU 无损编码编辑器画面，只把视频片段交给 NVENC。两种方案均用 CPU 软件解码验证。

| 视频格式 | 全程视频（NVENC） | RIV Hybrid（CPU + NVENC） | 媒体记录体积减少 |
| --- | ---: | ---: | ---: |
| AV1 | 1,540,970 B | **476,632 B** | **69.07%** |
| HEVC | 939,478 B | **446,405 B** | **52.48%** |
| H.264 | 1,200,942 B | **467,551 B** | **61.07%** |

两次切回编辑器，分别只需 **274 字节和 358 字节**就能无损还原画面。两种策略的画质不同，表中比较的是数据量，不是 CPU 和显卡的编码速度。

在另一组[窗口播放视频测试](docs/performance.md#spatial-versus-whole-frame-hybrid)中，D3D11 检测画面变化，NVENC 对裁剪后的视频窗口以较低的目标码率做 AV1 硬件编码，CPU 通过 RIV Core 无损编码窗口外的桌面。**全部 720 个播放帧**的窗口外像素都与原图一致，媒体记录体积比整帧切换减少了 **34.83%**。

### 720p 无损桌面：纯 CPU 软编软解

**RIV Core 的无损输出比 x264 RGB 小 79.16%。** 四种方案解码后的 144 帧合成桌面画面都与原图逐像素一致。

| CPU 编码器（无损 RGB24） | CPU 解码器 | 编码总体积 | 每帧编码耗时 | 每帧解码耗时 |
| --- | --- | ---: | ---: | ---: |
| **RIV Core** | RIV Core | **0.89 MB** | **1.17 ms** | **1.20 ms** |
| H.264（x264 RGB） | FFmpeg H.264 | 4.28 MB | 3.43 ms | 4.34 ms |
| HEVC（x265） | FFmpeg HEVC | 4.74 MB | 16.45 ms | 3.71 ms |
| AV1（libaom） | dav1d | 5.85 MB | 33.76 ms | 5.05 ms |

与上方预载画面的 1080p 测试不同，这里的耗时包含进程启动和文件读写。测试使用 Intel Core i9-13980HX，设为 4 线程，取 4 轮测试的中位数。详见[测试方法](docs/performance.md#desktop-cli-timings)和[全部 10 个场景](docs/performance.md#encoded-size-by-scene)，其中分形缩放场景下 x265 的体积更小。

## 安全与贡献

CRC 只能检测意外损坏。联网时由应用提供认证、加密、防重放和拥塞控制。请勿在公开 Issue 中上传真实桌面录制。参见[安全说明](SECURITY.md)和[贡献指南](CONTRIBUTING.md)。

代码和文档采用 [MIT 许可证](LICENSE)。第三方依赖和视频编解码器适用各自的许可。
