# 原生系统音频

v0.4.0 起接入自有加密媒体通路与图形端播放；UU 兼容模式的音频保持独立。

Windows 现代活动物理控制台优先使用独立 WASAPI process-loopback 渲染采集（排除 Eclipse 自身进程树，避免自身播放反馈），不以麦克风作备用来源；无法启用时仍可用普通默认输出端点回环，但不允许同时申请会切断声音的外放静音。Linux 通过 PulseAudio 或 PipeWire Pulse 服务输出 monitor 采集。服务设置可明确选择传输系统声音或强制抑制本机外放；控制端 Profile 的默认静音请求与主机持有的强制策略独立。

串流中的「安全 → 被控端扬声器静音」按会话授权请求，当前客户端配置默认开启。只有明确具备分离捕获能力时才取得静音租约。Windows 使用独立渲染采集后才可操作默认物理输出端点；普通端点回环与物理静音互斥，独立捕获失败必须先归还静音再允许回退。Linux 创建自有静音输出并迁移原默认输出的播放流，采集其 monitor；不使用直接静音 monitor 的方式。最后一个静音持有者退出才归还，否则不影响其他会话。用户另选输出及已有静音状态按平台原有恢复规则处理。分离失败时保留声音，报告未静音，而不是丢失音频轨。

采集统一为48 kHz立体声、10 ms Opus帧、128 kbps。Windows 接受设备提供的整数或浮点格式，处理单声道、立体声与常见多声道布局；非48 kHz使用带限 sinc 重采样，保持跨数据块的相位。捕获队列与 PCM 缓冲保持有界，复用播放侧的短淡入淡出，并在普通设备抖动时等待完整 PCM 帧。

编码器启用 Opus 带内 FEC 选项并设置损失估计，但是否携带冗余取决于实际编码模式。接收器的 `concealment_attempts` 表示 FEC/PLC 尝试，不能解释为已经证明的 FEC 恢复数量，也不代表支持视频 FEC。

## 传输、恢复与播放

音频使用独立的加密 RTP 音轨，不进入可靠有序的键鼠控制队列。双方支持时采用 [RFC 2198 RED](https://www.rfc-editor.org/rfc/rfc2198.html#section-3)，在当前 Opus 包内携带前一个包的完整编码数据；一个孤立丢包可由后续包恢复。包体保持在数据报预算内，冗余无法容纳或间隔过长时发送当前数据。代价是音频有效负载大约增加一倍，连续丢包仍需 FEC/PLC。

接收器先去重和重排；只有从冗余数据成功解码的包计入 `audio_recovered`。Opus 的 FEC/PLC 尝试另计 `audio_concealed`。源码双进程检查中，人工丢弃59包、冗余恢复59包，未触发 PLC，视频解码错误为零。它是音频冗余恢复，视频仍使用 NACK/RTX 和关键帧恢复。

声音设备不可用时保留视频，主机后台尝试重新打开输出采集；停止会话会关闭音频工作线程与设备。客户端复用本地音量、静音和 Ctrl+Alt+M，保留偏好，切换使用短渐变。旧版主机拒绝音频协商时继续视频；旧版控制端未请求音频时，主机不启动声音采集。

`native-probe` 只解码音频并记录指标，不打开输出设备。`--audio-loss-every 5` 只在该探测会话的接收端模拟每5包丢1包，不修改网络；`--report` 提供音频接收、解码、注入损失和实际恢复计数。

## 隔离验证

```bash
cargo build --release -p uu-media --example audio_capture_probe --locked
python3 tools/native/audio_smoke.py \
  --probe ./target/release/examples/audio_capture_probe \
  --output ./artifacts/native-audio-test
```

加上 `--mute-host` 可核验临时输出、多个采集共享生命周期、远端声音仍有信号，以及最后一路退出后的输出恢复。

脚本创建独立的 PulseAudio 服务、私有认证 cookie 和空输出设备；默认输入设置为另一条静音源，再向输出播放生成的测试音。采集必须得到输出信号，并在模拟丢包后继续解码。结束时验证采集流释放，再关闭自己的服务与播放进程。测试不修改工作桌面的默认音频设备。

Windows 或自己的交互桌面可显式运行 `audio_capture_probe --system-output --expect-signal`，在默认输出播放声音；工具只解码并输出统计，不播放捕获内容，也不保存 PCM。`--synthetic` 使用程序生成的测试音；`--drop-every 20` 检查定期缺包的隐藏处理。

实现依据：[CPAL WASAPI loopback](https://github.com/RustAudio/cpal/blob/v0.15.3/src/host/wasapi/mod.rs)、[PulseAudio monitor 说明](https://www.freedesktop.org/wiki/Software/PulseAudio/Documentation/Developer/Clients/WritingVolumeControlUIs/)、[rubato 重采样 API](https://docs.rs/rubato/0.16.2/rubato/)。未引入参考项目的 GPL 实现代码。

Windows API 依据：[Application loopback audio capture](https://learn.microsoft.com/en-us/samples/microsoft/windows-classic-samples/applicationloopbackaudio-sample/)（Windows 10 Build 20348 起）与[音频 loopback tap point 说明](https://learn.microsoft.com/en-us/windows-hardware/drivers/audio/ksproperty-audioloopback)。端点音量或静音可能改变普通回环，因此不能以普通端点回环加 SetMute 当作可靠的外放分离。
