# 星TAP 视频连环画摘要

> **一堆视频，一眼看完。**
> 把每条视频变成一张「连环画」，顺手把人说的话写成大意；看中哪一格，就把对应原片归集出来。
> 全本地运行，不联网、不上传视频，Mac / Windows 都能用。

![真实输出示例](assets/sample-storyboard.jpg)

## 先说痛点

拍了一天回来，文件夹里几十上百个视频。想挑几条发朋友圈、或者找出「刚才那个笑脸」——最累的不是剪，是**先找到到底哪条、哪一秒值得剪**：一条条点开、拖进度条、关掉、再点开……看完也记不住在哪。

## 它怎么帮你

1. **拖进文件夹**：一次可以选 A/B/C/D 多个文件夹，排成队列按顺序自动跑完，不用等半小时回来再填一次（自包含版连 ffmpeg、语音模型都带好了，不用装任何东西）。
2. **一条视频出一张图**：自动均匀抽帧、标上时间码，拼成一张连环画；有人说话就把大意印在下方，还能导出 `.srt` 字幕。
3. **挑中哪格，就拿哪条原片**：看连环画挑出要留的，`collect` 先把名单列给你预演，确认后把对应原视频归集到一起。

![带字幕大意的连环画](assets/sample-captions.jpg)

## 多个文件夹排队（V1.2.2）

| 你想怎么放 | 怎么做 |
|---|---|
| **各归各（默认）** | 不填统一输出：A → `A视频摘要`、B → `B视频摘要`，与输入文件夹同级，原片目录零污染 |
| **某一项单独指定** | 队列面板点「改输出」，★ 表示自定义，可「恢复默认」 |
| **全部统一输出** | 勾选「统一输出到同一个文件夹」，选一个目录，所有队列项都写进去 |

子文件夹自动递归；同一视频重复添加、跨文件夹同内容、以及已经生成过的，都会自动跳过（幂等续跑）。命令行也支持一次传多个文件夹：

```bash
video-storyboard-cli run "<文件夹A>" "<文件夹B>" "<文件夹C>" "<文件夹D>"
```

## 快在哪（说人话）

真正的提速不是换更贵的解码器，而是**少解码**。本机 M1 真机实测，单位秒，越短越好：

| 样片 | 旧版 V1.1.7 | V1.2.1 常规档 | V1.2.1 极速预览 |
|---|---:|---:|---:|
| 4K HEVC 27s / 44MB | 20.0 | **10.23** | **0.67** |
| 720p H.264 49s | 3.33 | **1.45** | **0.52** |
| 720p H.264 450s | 27.54 | **3.70** | **1.00** |
| 1080p H.264 10s | 2.79 | **1.11** | **0.40** |

常规档快 2–7 倍；想飞快把一整个文件夹筛一遍，开「极速预览」只解关键帧，比旧版快 15–55 倍（尾部覆盖可能折损，正式出图记得关掉）。实测 61 条视频批跑：1 分 15 秒、平均 1.6 秒/条、全部成功。

## 字幕为什么不乱编

流水声、风声被听成一句莫名其妙的台词，是最烦人的幻觉。V1.2.1 的解法不是「换个更大的模型」，而是**先判断有没有人说话**：

- 一道 2MB 的 **Silero VAD 硬门控**，一段人声都检不出来就直接返回，根本不进语音识别；
- 只把语音段送给本机 **paraformer-zh int8**（约 217MB，可选 SenseVoiceSmall int8）；
- JS 与 Rust 两侧还有重复字、单字/双字词高频的**双重幻觉过滤**兜底。

所以纯环境音空镜零字幕，中文口播正常出大意与毫秒级时间码，本机零额外下载。

## 命令行 / 给 AI Agent

命令行工具在 App 包内（`Contents/MacOS/video-storyboard-cli`），也可从源码编译：

```bash
video-storyboard-cli describe                          # 看能力、版本、默认配置
video-storyboard-cli run "<视频文件夹>" --gist --srt    # 出连环画 + 大意 + SRT
video-storyboard-cli run "<视频文件夹>" --fast-preview  # 快速筛素材
video-storyboard-cli collect "<输出目录>" --dry-run     # 先预演要归集哪些原片
video-storyboard-cli collect "<输出目录>"               # 确认后归集（只移动不覆盖）
video-storyboard-cli asr-diag                           # 诊断本机字幕运行时
```

MCP 提供四个工具，统一 JSON 信封：`describe` / `dry_run` / `run` / `collect`。
每次运行输出 `manifest.json`（视频 ↔ 连环画 ↔ 大意 ↔ SRT）和 `_源视频映射.json`（给 `collect` 用）。

## 给较真的人

| 环节 | 实现 |
|---|---|
| 元信息 | MP4/MOV 直读 moov 头拿时长、音轨、旋转，零 ffprobe 启动；非 MP4 才回退解析 |
| 抽帧 | 单遍 FFmpeg 解码 + fps 取帧 + `fast_bilinear` 缩放 + stdout JPEG pipe 直喂内存；RGB 一次解码供去重/方向/拼图复用，零中间帧写盘 |
| 解码策略 | Mac Apple Silicon 常规默认软解（实测比 VideoToolbox 硬解快 2.7–9.2×）；极速预览 `-skip_frame nokey`，4K HEVC 保留 VT 分支 |
| 字幕 | Silero VAD 硬门控 + paraformer-zh int8，常驻 worker 一次加载，只送语音段，JS/Rust 双重幻觉过滤 |
| 容错 | 三级：策略档 → 仅 H.264 加 `h264_metadata` 修正 Android 异常色彩标记 → 半分辨率降级 |
| 外置盘 | 批次结束自动精确清理 `._*` AppleDouble 伴生文件（`._` 前缀 + ≤64KB 双闸门），不碰源目录 |
| 界面与契约 | egui GUI + CLI + MCP 共用核心；详见 [AGENTS.md](AGENTS.md) |

## 构建与打包

```bash
cargo fmt
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

- macOS 基础 App：`./build_mac_universal.sh`
- macOS 完全自包含版（内嵌 node + sherpa-onnx + VAD + 中文模型，拷给另一台 Mac 即用）：`./build_mac_selfcontained.sh`

仓库只放源码、文档与示例图，不把 300MB 级别的自包含安装包塞进 Git；成品通过 Releases / 星TAP渠道分发。

---

星TAP实验室 · 合肥 · 免费、本地、不上传视频
