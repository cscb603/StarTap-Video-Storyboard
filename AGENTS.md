# AGENTS.md — 星TAP 视频连环画摘要生成器 · AI 契约

> 给 AI Agent / 自动化调用者的可执行契约。schema_version = 1.0。
> 核心引擎在 `src/lib.rs`，GUI (`video-storyboard-gui`) 与 CLI/MCP (`video-storyboard-cli`) 都是薄壳，能力一致。

## 1. 约束前置（做什么 / 不做什么）

**做**：批量把文件夹里的视频转成「一张连环画 JPG（关键帧 + 大字中文大意 + 时间戳）」；可选输出大意文本与 SRT；每次运行写 `manifest.json` 与 `_源视频映射.json` 汇总；独立 `collect` 命令按保留的缩略图把对应原视频**移动**到精选文件夹（显式调用才执行）。

**不做**：
- `run` / `dry_run` 不修改、不移动、不删除任何输入视频（只读）；只有显式调用 `collect` 才移动原视频，且绝不覆盖目标同名文件
- 不上传素材；字幕默认关闭，可选本机常驻 ASR worker（Silero VAD 硬门控：无语音不识别、有语音只送语音段；`asr_worker.js` sherpa-onnx SenseVoiceSmall int8 默认，可切 paraformer-int8，回退 `asr_worker.py` FunASR SenseVoiceSmall + FSMN VAD；幻觉文本双重过滤；零联网、不依赖第三方软件运行；worker 不可用时跳过字幕直接出纯拼图）；仅无旋转元数据时按批至多 1 次调用方向识别 API（可关闭）
- 不做视频剪辑/转码交付（V1.1.5 已取消 960p 代理转码，单遍解码 + 内存直通，零中间帧文件）
- 不依赖 GUI 可见、不读 stdin、不弹窗；GUI 的 `config.toml` 不影响 CLI 行为

## 2. 调用入口

### 2.1 CLI（推荐，直接 shell 调用）
```bash
video-storyboard-cli describe
video-storyboard-cli asr-diag
video-storyboard-cli run <folder> --dry-run
video-storyboard-cli run <folder> --out <dir> --gist --srt --workers 2
video-storyboard-cli run <folder> --config-json '{"show_captions":true,"export_gist_txt":true,"parallel_workers":2}'
# 精选归集：先在输出目录删掉不要的缩略图，只留想要的，再把对应原视频移动到精选
video-storyboard-cli collect <缩略图目录> --dry-run
video-storyboard-cli collect <缩略图目录> [--dest <精选目录>]
```
- 可执行文件位置：Mac `.app/Contents/MacOS/video-storyboard-cli`；Windows 包内 `video-storyboard-cli.exe`（与 `ffmpeg.exe` 同目录）。
- `--json` 原始负载优先于所有友好 flag；flag 覆盖 `--config-json`。
- 友好 flag：`--out` `--workers 1..4` `--mode uniform|interval`（`scene`/`hybrid` 为 uniform 兼容别名）`--interval` `--thumb-width` `--captions on|off` `--gist` `--srt` `--no-auto-orient` `--force-orient <0|90|180|270>` `--recursive|--no-recursive` `--force` `--dry-run`。`--asr-preset` / `--diarize` 已移除，传入会报用法错。

### 2.2 MCP（stdio JSON-RPC 2.0，AI 直连）
```bash
video-storyboard-cli mcp
```
工具：`describe` / `dry_run` / `run` / `collect`。入参为对象（`folder` 或 `thumb_dir` 必填，其余见 `tools/list` 的 `inputSchema`）；返回 `content[0].text` 为统一 JSON 信封，`isError` 表示失败。

## 3. 输出契约

**统一信封**：`{schema_version, command, status, data, errors, warnings}`
- `status`: `ok` / `partial` / `error`
- **stdout 只放 JSON**；ffmpeg、进度、告警一律 stderr
- 退出码：`0` 成功 / `2` 用法错 / `1` 应用错（`partial` 亦为 1，逐条错误见 `errors`）

**目录约定**（输出目录默认 `<folder>/_连环画摘要`）：
| 文件 | 条件 | 用途 |
|---|---|---|
| `<stem>_连环画摘要.jpg` | 每条成功视频 | 关键帧 + 大字中文大意 + 时间戳，供多模态 AI 一眼读大意 |
| `<stem>_大意.txt` | `--gist` 或 `export_gist_txt=true` | 按时间码列每格大意，纯文本便于聚类/检索 |
| `<stem>.zh.srt` | `--srt` 或 `export_srt=true` | 可导入剪辑软件 |
| `manifest.json` | 每次 `run`（`--dry-run` 不写） | **AI 首选入口**：一次读完整个文件夹结果 |
| `_源视频映射.json` | 每次 `run`（`--dry-run` 不写） | 缩略图文件名 → 源视频绝对路径，供 `collect` 精准归集 |

`manifest.json` 字段：`schema_version` / `generated_at`(UTC ISO8601) / `source_folder` / `output_folder` / `config` / `summary{total,ok,skipped_existing,planned,failed}` / `items[]`。
每个 item：`video` / `fingerprint` / `duration_sec` / `output` / `gist` / `srt` / `status` / `error`。
`status` ∈ `ok` / `skipped_existing` / `planned` / `pending` / `failed`。
`fingerprint` = `FNV-1a 64(file_header_1MB) + file_size`，跨平台稳定；仅用于幂等与去重，非安全哈希。

## 4. AI 标准工作流（按顺序执行）

1. `describe` → 确认能力、默认配置与输出约定。
2. `run <folder> --dry-run` → 先拿清单与指纹，核对视频数量、范围与输出目录；**写操作前必须先 dry-run**。
3. `run <folder> [--gist]` → 批量生成。默认幂等：已存在非空连环画标记 `skipped_existing`，不重跑；确需重算才加 `--force`。
4. 读 `manifest.json`：`summary.failed > 0` 时逐条看 `items[].error`；`status == "partial"` 不代表全失败。
5. 需要内容判断时，再 Read `items[].output` 的 JPG（多模态）或 `items[].gist` 文本；**不要凭文件名猜内容**。
6. 用户从缩略图中挑出想要的（删掉其余缩略图）后，先 `collect <缩略图目录> --dry-run` 预览移动清单，再 `collect <缩略图目录>` 执行移动；默认目标 `<原视频共同目录>/精选`，`--dest` 可改。这是唯一会移动输入视频的命令，必须先 dry-run 并向用户确认。

## 5. 护栏与环境

- 递归深度 ≤ 6、单目录最多 2000 个视频、自动过滤隐藏目录与 `_连环画摘要`；拒绝 UNC 与 `..` 路径遍历、控制字符。
- **多文件夹队列与输出规则（V1.2.2）**：GUI 每添加一个文件夹入队一条任务，按顺序串行执行，共用一个 VideoProcessor / 常驻 ASR worker（跨文件夹不重载模型）；默认输出 = `default_output_dir_for(root)` = `<root.parent()>/<root名>视频摘要`（与输入同级，不污染原片目录）；GUI 队列项可单独 `out_override`（「改输出」，★ 标注），勾选「统一输出到同一个文件夹」则全局 `output_folder` 覆盖所有项；CLI `run` 支持多个位置参数排队，不传 `--out` 时同样按各自默认输出，传 `--out` 则统一输出。去重：`DedupIndex` 先按文件大小分组、只在同一 size 时懒加载 1MB FNV-1a 指纹（正常批量几乎零额外 IO），GUI 与 CLI 跨文件夹共用；已存在同名非空连环画自动跳过（幂等续跑）；每个队列任务独立写 `_源视频映射.json` 与 `clean_appledouble`。
- 性能防护（V1.2.1 已内置，无需配置）：启动时零 `-version` 探测；MP4/MOV 按需直读 moov 头拿时长/音轨/旋转（零 ffprobe 启动，非 MP4 由 `ffmpeg -i` 解析回退）；单遍 FFmpeg 解码同时选帧 + 缩放到 thumb_width（`flags=fast_bilinear`）并 stdout JPEG pipe 直喂 Rust 内存，抽帧时一次解码 RGB 供去重/方向/拼图全程复用（零中间帧写盘/重复解码）；两种采样模式均单遍解码：`uniform`（全片均匀，默认）保证长片覆盖到结尾，`interval`（固定间隔）按 `--interval` 秒数抽帧；可选 `fast_preview`（CLI `--fast-preview` / MCP `fast_preview` / GUI 勾选，仅解关键帧，相对全解码档 11–60× 提速，尾部覆盖可能折损）；FFmpeg 线程按 CPU/并行路数自适应，自动并行档 ≤20 条 2 路、>20 条按内存上限放开（8GB→2 路、12GB→3 路、16GB+→4 路）；采样点硬封顶 ≤ `max_frames_per_collage`（默认 25）；≤10s 短视频补点 ≥3 帧；长视频解码硬封顶 600s，超时半分辨率降级重试 1 次仍失败才报错；超过 300s 音频只送前 300s。
- **Mac 专属解码决策（M1 8GB 实测校正）**：全片单遍解码 + scale + MJPEG 链路上 VideoToolbox 硬解因显存回读与格式转换，比多线程软解慢 2.7–9.2×，故常规精确档**默认软解**；仅 `fast_preview` 极速档遇到 4K HEVC（`codec=hevc && width>=2160`）时启用 VideoToolbox（该档仍快 ~3×）。解码占端到端 ~97%，Rust 拼图+JPEG 编码 ~3%。
- 依赖：`ffmpeg` 在 exe 同目录或 PATH（MP4/MOV 直读 moov，非 MP4 由 `ffmpeg -i` 解析回退，无 ffprobe 硬依赖）；字幕来源为同目录 `asr_worker.js` + 本机 node/sherpa-onnx/SenseVoiceSmall int8 模型（默认，无该模型时自动用 paraformer-zh int8），不可用时回退 `asr_worker.py` + 本机 Python(funasr/soundfile/numpy) SenseVoiceSmall + FSMN VAD（macOS 启用 MPS）；资源自动发现（含 `/Applications/SmartSub.app` 与 `~/Library/Application Support/SmartSub`），**Silero VAD 硬门控（无语音段直接跳过识别，只送语音段）** + 幻觉文本双重过滤 + 一次加载按 ≤4 条分片交错 + 段级毫秒时间码、临时 wav 用完即删；可用 `asr-diag` 或 GUI 连点「星TAP实验室」3 次打开隐藏设置手工指定路径；worker 缺失或失败时**跳过本片字幕、照常出纯拼图，不报错、不回退任何第三方软件**。
- 方向：优先容器头 rotation（FFmpeg 默认自动转正）；无元数据才按批抽样 1 次四宫格正立识别整批套用，或 `--force-orient <0|90|180|270>` 离线指定。
- 实战补丁（V1.2.1 61 条真机批跑）：① Android 16 等机型写 `reserved` 色彩标记导致 FFmpeg 7.1 报 `Invalid color space`，三级容错第 1 级自动对 H.264 加 `-bsf:v h264_metadata=colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1` 全分辨率重试；② 外置盘（exFAT/SMB）写 JPEG 生成的 `._*` AppleDouble 伴生文件，GUI/CLI 批次结束自动按「`._` 前缀 + ≤64KB」双闸门精确删除，绝不触碰源目录。
- `parallel_workers` 默认 2；批量筛素材保持 `--captions off` 秒出拼图，需要语音大意时再 `--captions on`。
