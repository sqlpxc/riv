# RIV — Real-time Interactive Video

[English](README.md) · [协议格式](docs/README.md) · [Rust 接入](hybrid/README.md#rust-integration) · [性能对比](docs/performance.md) · [复现实验](bench/README.md)

RIV（实时交互视频）是一套面向远程桌面等交互场景的视频传输协议及其 Rust 参考实现。画面不变时通常不发包，编辑文字和滚动文档时优先发送无损增量，连续运动时可切换到 AV1、HEVC 或 H.264。

**播放窗口视频时，桌面文字仍能无损。** [空间分区模式](hybrid/README.md#spatial-encoding)可以自动识别一个不透明视频矩形，也可由应用指定位置。视频单独裁剪编码，框外桌面继续无损更新，接收端将两层一起显示。自动检测是启发式的，框内字幕等内容仍可能有损；底图超预算时可以回退到全屏视频。

**切到视频后，两端仍保留最后一张无损桌面。** 例如，从编辑器切到视频再切回来，只要原来的参考图仍然有效，发送端就可以接着发送增量，不必重传整个桌面。解码后的视频画面不参与无损预测。

项目处于实验阶段，提供编解码库、会话协议和本地回放工具，不包含桌面采集、键鼠控制或可直接部署的远程桌面服务。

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

在 `Cargo.toml` 里添加 `riv-hybrid` 即可使用会话协议和 Core。Windows x64 的 GPU 后端可选：

```toml
[dependencies]
riv-hybrid = { git = "https://github.com/sqlpxc/riv", tag = "v0.1.0" }

[target.'cfg(all(windows, target_arch = "x86_64"))'.dependencies]
riv-gpu = { git = "https://github.com/sqlpxc/riv", tag = "v0.1.0" }
```

收发端请使用同一版本。已有传输通道的应用可参考[消息收发和画布更新](hybrid/README.md#ordered-messages-and-native-canvas-output)。[发布页](https://github.com/sqlpxc/riv/releases)提供 Windows 和 Linux x64 回放工具、浏览器解码器及 SHA-256 校验值。

## 性能对比

在[六组 1080p 合成窗口回放](docs/performance.md#spatial-versus-whole-frame-hybrid)中，D3D11/NVENC AV1 自动分区相比整帧切换少用 34.83% 的媒体记录字节，720 个播放帧的窗口外区域全部逐像素一致。发送端处理时间中位数从 3.32 ms 降至 2.67 ms，但大窗口略慢，首次创建裁剪编码器也可能产生延迟尖峰。两种策略的视频码率分配不同，以上不是等码率或端到端延迟比较。

在 4 组 1280×720 合成桌面片段（编辑、滚动、拖动窗口、绘图）中，RIV Core 的无损输出合计为 892,229 字节，比此次测试中最小的外部对照 x264 RGB 少 79.16%。但在 `mandelbrot` 分形缩放场景中，RIV Core 比 x265 多用 76.86% 的字节。所有参与比较的无损输出都通过了 RGB 长度和 SHA-256 校验。

另一项 1080p 测试在编辑器和视频之间切换。相比全程使用 NVENC 视频编码，Hybrid 的记录字节数减少了 52.48%–69.07%，并且无损还原了编辑器画面。这两种策略的画质不同，不能视为等画质比较。

这些是特定预设下的本机结果，不是端到端延迟或实际网络带宽。详见[逐场景数据与 Hybrid 视频切换对比](docs/performance.md)。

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

## 安全与贡献

CRC 只能检测意外损坏。联网时由应用提供认证、加密、防重放和拥塞控制。请勿在公开 Issue 中上传真实桌面录制。参见[安全说明](SECURITY.md)和[贡献指南](CONTRIBUTING.md)。

代码和文档采用 [MIT 许可证](LICENSE)。第三方依赖和视频编解码器适用各自的许可。
