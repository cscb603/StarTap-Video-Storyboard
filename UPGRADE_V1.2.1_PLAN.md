# 视频连环画摘要 · Mac v1.2.1 升级契约（AI 可执行）

## 0. 约束前置
- **基底**：本机 `视频连环画摘要` v1.1.7（保留 Mac 专属：内存自适应并行、SmartSub.app 发现、osascript 原生对话框、MPS 回退、打包脚本）。禁止整包套用 Win v1.2.1，只移植通用改进块。
- **原片只读**：`run` / `dry_run` 绝不修改输入；仅 `collect` 显式移动，且绝不覆盖同名目标。
- **不降档**：常规精确档仍走全片均匀采样；极速预览默认关闭、仅快速筛素材。
- **版本对齐**：`Cargo.toml` 升 `1.2.1`，与 Win 侧同号，便于跨端同步。

## 1. 实测依据（M1 8GB，2026-12-26）
| 项 | 结论 |
|---|---|
| 全解码档 VT 硬解 vs 软解 | VT 慢 2.7–9.2×（回读+scale+MJPEG 吃掉收益） |
| `-skip_frame nokey` vs 现行基线 | 11–60×（0.17–1.19s）；4K HEVC 此档 VT 仍快 3× |
| `fast_bilinear` | M1 收益 ≤1.7%（顺手带，非重点） |
| 耗时占比 | 解码 ~97%，Rust 拼图+JPEG 编码 ~3% |
| 幻觉根因 | Mac 旧能量启发式 `has_speech_audio` + JS 能量切分，流水声误入 ASR |

## 2. 改动清单（按 ROI 排序）
| # | 模块 | 指令 |
|---|---|---|
| 1 | `src/lib.rs` 解码调度 | 移除 attempt0 默认 `-hwaccel videotoolbox`；常规档=软解 + `fast_bilinear`；`AppConfig` 新增 `fast_preview: bool`（默认 false）；开启时加 `-skip_frame nokey`，仅当 `codec==hevc && width>=2160` 保留 VT（Mac 专属）；重试简化为「全分辨率 → 半分辨率降级一次」 |
| 2 | `asr_worker.js` | 换成 Win v1.2.1 版：Silero VAD 硬门控（无语音直接返回空）+ 只送语音段 + `isHallucination` / `cleanAsrText`；默认 SenseVoiceSmall int8、可切 paraformer int8；核对 darwin-arm64 与 SmartSub.app 路径 |
| 3 | `src/asr_worker.rs` | 加 `is_hallucination` + `AsrItem::sanitize()` + `asr_backend_summary()`；双后端发现（sensevoice-int8 / paraformer-int8 + silero_vad）；**保留 Mac 专属路径发现**；Rust 侧兜底过滤 |
| 4 | `src/lib.rs` 冗余删除 | 删 `has_speech_audio` / `speech_audio_from_pcm`（能量启发式已证伪） |
| 5 | `src/select.rs`（新增） | 复制 Win 纯集合逻辑：SourceMap + `collect_selected`；`run` 写 `_源视频映射.json`；`collect` 只移动不覆盖 |
| 6 | `src/cli.rs` | `--fast-preview`、`--asr-diag`、`collect`、MCP `fast_preview` / `collect` / 精简 describe defaults |
| 7 | `src/main.rs` | GUI 精选归集入口与面板、`asr_backend_summary` 启动日志、延迟诊断；**保留 darwin-arm64 文案与 osascript 对话框** |
| 8 | `src/lib.rs` 微优化 | 全局缓存正则（PTS/rotation/probe）、`probe_with_ffmpeg`、`SHADOW_LUT` + 行缓冲拷贝、`auto_detect_worker_count_for_files`、tokio features 精简 |
| 9 | 文档 | 同步 `AGENTS.md` / `README.txt` / `使用说明.txt` / `PROJECT_MEMORY.md`，纠正过时「VT 29×」结论 |

## 3. 验收标准（全绿才交付）
1. `cargo fmt --check`、`cargo check --offline`、`cargo clippy --offline --all-targets -- -D warnings`、`cargo test --offline`、`cargo build --release --offline` 全部通过。
2. 4 条代表性样片（4K HEVC / 720p 短 / 720p 长 / 1080p 手机）端到端提速复测：相对 v1.1.7 基线 ≥2×，极速档 ≥10×。
3. `--captions on` + 纯环境音样片：VAD 无语音段跳过识别、零幻觉字幕；有人声样片正常出大意与 SRT。
4. `collect --dry-run` 与 `collect` 在临时目录实测移动正确、不覆盖。
5. `describe` / `mcp` 契约一致；备份现有 `.app` 后同步新二进制并 ad-hoc 重签。

## 4. 停止条件
- 任一验收项失败先修复再继续；若某 Win 改动与 Mac 专属路径冲突，保留 Mac 分支并记录差异，不硬合。
