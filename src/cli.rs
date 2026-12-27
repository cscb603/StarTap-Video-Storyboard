//! Agent-First CLI / MCP 薄壳：复用 lib.rs 核心引擎，零 UI 依赖。
//! 契约见 AGENTS.md；stdout 只输出 JSON，日志与进度一律走 stderr。

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};
use video_storyboard_rs::select::{self, SourceMap};
use video_storyboard_rs::{
    AppConfig, CaptureMode, DedupIndex, FFmpegTool, VideoProcessor, VIDEO_EXTENSIONS,
};

const SCHEMA_VERSION: &str = "1.0";
const MAX_DEPTH: usize = 6;
const MAX_FILES: usize = 2000;

const HELP: &str = "星TAP 视频连环画摘要 · Agent-First CLI (schema 1.0)

用法:
  video-storyboard-cli describe [--json]
  video-storyboard-cli asr-diag          检查本机 ASR 运行环境
  video-storyboard-cli run <folder> [<folder2> ...] [选项]   # 多文件夹按顺序排队
  video-storyboard-cli collect <缩略图目录> [--dest <精选目录>] [--dry-run]
  video-storyboard-cli mcp

collect 选项（精选归集）:
  <缩略图目录>          连环画输出目录（含 _源视频映射.json 与保留的 *_连环画摘要.jpg）
  --dest <dir>          精选目录（默认 <原视频共同目录>/精选）
  --dry-run             只预览将移动的数量，不移动文件

run 选项:
  --out <dir>            输出目录（默认每个文件夹同级生成「<原文件夹名>视频摘要」；填了则统一输出）
  --config-json '<json>' 完整 AppConfig JSON 负载（零翻译损失，最高优先级）
  --workers <1..4>       并行文件数（默认 2）
  --mode <uniform|interval>      采样模式（uniform=全片均匀[默认]；interval=固定间隔；scene/hybrid 兼容别名）
  --interval <秒>        固定间隔采样秒数（仅 interval 模式，默认 5；受最大 25 帧上限保护）
  --fast-preview         极速预览档：仅解关键帧（相对全解码档 11–60× 提速，尾部覆盖可能折损，正式出图勿开）
  --thumb-width <px>     缩略图宽度（默认 600）
  --captions <on|off>    字幕大意开关（默认 off：秒出纯拼图；on 才启动常驻 ASR worker）
  --no-auto-orient       关闭批次抽样方向判定（默认开启）
  --force-orient <deg>   手动指定无旋转标记视频的角度 0|90|180|270（离线，零 API）
  --gist / --srt         额外输出 *_大意.txt / *.zh.srt（默认均关）
  --recursive            递归扫描子目录（默认开启）
  --force                覆盖已存在的连环画（默认幂等跳过）
  --dry-run              只列待处理清单，不写任何文件
  --json                 stdout 输出统一 JSON 信封（run 默认即输出信封）

退出码: 0 成功 / 2 用法错 / 1 应用错（详见 errors 字段）
";

#[derive(Serialize)]
struct Envelope {
    schema_version: &'static str,
    command: String,
    status: &'static str,
    data: Value,
    errors: Vec<String>,
    warnings: Vec<String>,
}

impl Envelope {
    fn ok(command: &str, data: Value) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            command: command.to_string(),
            status: "ok",
            data,
            errors: Vec::new(),
            warnings: Vec::new(),
        }
    }
    fn partial(command: &str, data: Value, errors: Vec<String>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            command: command.to_string(),
            status: "partial",
            data,
            errors,
            warnings: Vec::new(),
        }
    }
    fn error(command: &str, errors: Vec<String>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            command: command.to_string(),
            status: "error",
            data: Value::Null,
            errors,
            warnings: Vec::new(),
        }
    }
}

#[derive(Serialize)]
struct ManifestItem {
    video: String,
    fingerprint: String,
    duration_sec: Option<f64>,
    output: Option<String>,
    gist: Option<String>,
    srt: Option<String>,
    /// P1 视觉方向校正（顺时针角度）
    orientation_correction: Option<i32>,
    status: String,
    error: Option<String>,
}

#[derive(Serialize)]
struct Manifest {
    schema_version: &'static str,
    generated_at: String,
    source_folder: String,
    output_folder: String,
    config: AppConfig,
    summary: Value,
    items: Vec<ManifestItem>,
}

fn utc_now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Howard Hinnant civil_from_days
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// 轻量内容指纹：复用 lib 公共实现（文件头 1MB FNV-1a + size，零依赖）
fn fingerprint(path: &Path) -> Result<String> {
    video_storyboard_rs::video_fingerprint(path)
        .ok_or_else(|| anyhow::anyhow!("无法读取指纹: {}", path.display()))
}

fn validate_path_arg(s: &str) -> Result<PathBuf> {
    if s.chars().any(|c| c.is_control()) {
        return Err(anyhow!("路径包含非法控制字符"));
    }
    let p = PathBuf::from(s);
    if s.starts_with("\\\\") || s.contains("..") {
        return Err(anyhow!("拒绝 UNC 或路径遍历: {}", s));
    }
    Ok(p)
}

fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let lower = e.to_ascii_lowercase();
            VIDEO_EXTENSIONS
                .iter()
                .any(|ext| lower == ext.trim_start_matches('.'))
        })
        .unwrap_or(false)
}

fn scan_videos(folder: &Path, recursive: bool) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for entry in walkdir::WalkDir::new(folder)
        .max_depth(if recursive { MAX_DEPTH } else { 1 })
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !name.starts_with('.') && name != "_连环画摘要" && name != "node_modules"
        })
    {
        let entry = entry?;
        if !entry.file_type().is_file() || !is_video(entry.path()) {
            continue;
        }
        let canon = entry
            .path()
            .canonicalize()
            .unwrap_or_else(|_| entry.path().to_path_buf());
        if seen.insert(canon.clone()) {
            found.push(canon);
        }
        if found.len() >= MAX_FILES {
            break;
        }
    }
    found.sort();
    Ok(found)
}

fn companion_paths(output_dir: &Path, video: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let stem = video
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    let safe: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' || !c.is_ascii() {
                c
            } else {
                '_'
            }
        })
        .collect();
    (
        output_dir.join(format!("{}_连环画摘要.jpg", safe)),
        output_dir.join(format!("{}_大意.txt", safe)),
        output_dir.join(format!("{}.zh.srt", safe)),
    )
}

/// 解析后的 CLI 选项：多文件夹、配置、统一输出目录、dry_run、force、recursive
type CliOpts = (Vec<PathBuf>, AppConfig, Option<PathBuf>, bool, bool, bool);

fn parse_opts(args: &[String]) -> Result<CliOpts> {
    let mut folders: Vec<PathBuf> = Vec::new();
    let mut out: Option<PathBuf> = None;
    let mut cfg = AppConfig::default();
    let mut dry_run = false;
    let mut force = false;
    let mut recursive = true;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let next = |i: &mut usize| -> Result<String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| anyhow!("选项 {} 缺少参数", a))
        };
        match a {
            "--out" => out = Some(validate_path_arg(&next(&mut i)?)?),
            "--config-json" => {
                let raw = next(&mut i)?;
                cfg = serde_json::from_str(&raw).context("解析 --config-json 失败")?;
            }
            "--workers" => {
                cfg.parallel_workers = next(&mut i)?.parse().context("--workers 需为整数")?;
            }
            "--mode" => {
                cfg.capture_mode = match next(&mut i)?.as_str() {
                    "uniform" | "scene" | "hybrid" => CaptureMode::Scene,
                    "interval" => CaptureMode::Interval,
                    other => return Err(anyhow!("未知 --mode: {}", other)),
                };
            }
            "--interval" => {
                cfg.interval_seconds = next(&mut i)?.parse()?;
                if !(0.1..=600.0).contains(&cfg.interval_seconds) {
                    return Err(anyhow!("--interval 须在 0.1..=600 秒"));
                }
            }
            "--fast-preview" => cfg.fast_preview = true,
            "--thumb-width" => cfg.thumb_width = next(&mut i)?.parse()?,
            "--captions" => {
                cfg.show_captions = match next(&mut i)?.as_str() {
                    "on" => true,
                    "off" => false,
                    other => return Err(anyhow!("--captions 只接受 on/off: {}", other)),
                };
            }
            "--asr-preset" | "--diarize" => {
                return Err(anyhow!(
                    "{} 已移除：常驻 worker 固定使用 SenseVoiceSmall + FSMN VAD，不再切换模型或做角色分离",
                    a
                ));
            }
            "--no-auto-orient" => cfg.auto_orient_vlm = false,
            "--force-orient" => {
                let d: i32 = next(&mut i)?
                    .parse()
                    .context("--force-orient 需为 0|90|180|270")?;
                if ![0, 90, 180, 270].contains(&d) {
                    return Err(anyhow!("--force-orient 只能是 0|90|180|270"));
                }
                cfg.force_orient_deg = Some(d);
            }
            "--auto-orient" => cfg.auto_orient_vlm = true,
            "--gist" => cfg.export_gist_txt = true,
            "--srt" => cfg.export_srt = true,
            "--recursive" => recursive = true,
            "--no-recursive" => recursive = false,
            "--dry-run" => dry_run = true,
            "--force" => force = true,
            "--json" | "--yes" | "--no-interactive" => {}
            "-h" | "--help" => return Err(anyhow!("__HELP__")),
            _ if !a.starts_with('-') => {
                folders.push(validate_path_arg(a)?);
            }
            _ => return Err(anyhow!("未知参数: {}", a)),
        }
        i += 1;
    }
    if folders.is_empty() {
        return Err(anyhow!("缺少 <folder> 参数（可传多个文件夹排队处理）"));
    }
    if !(1..=4).contains(&cfg.parallel_workers) {
        return Err(anyhow!("并行数须在 1..=4（0=自动仅限 GUI）"));
    }
    Ok((folders, cfg, out, dry_run, force, recursive))
}

fn describe_data() -> Value {
    json!({
        "schema_version": SCHEMA_VERSION,
        "product": "星TAP 视频连环画摘要生成器",
        "version": env!("CARGO_PKG_VERSION"),
        "commands": ["describe", "asr-diag", "run", "collect", "mcp"],
        "capabilities": {
            "folder_batch": true,
            "folder_queue": "V1.2.2：GUI 支持任意多个文件夹排队（含子目录递归 + 路径/内容双重去重），每个文件夹默认输出到同级「<原文件夹名>视频摘要」，无需手工重复填写导入/导出位置；CLI run 也支持多个位置参数顺序排队",
            "sampling_modes": ["uniform（全片均匀，默认）", "interval（固定间隔，--interval 秒数）"],
            "caption_gist": "可选（默认关）：Silero VAD 硬门控（百毫秒级，17.9s 音频 ~157ms，无人声直接跳过识别、有语音只送语音段）+ 常驻 ASR worker 双后端择优——默认 SenseVoiceSmall int8（node + sherpa-onnx 原生 + 本地已下载模型，冷启 ~2.6s、带标点、抗噪声幻觉、零 Python/PyTorch），可选切 paraformer-int8 或回退 FunASR SenseVoiceSmall + FSMN VAD；幻觉文本双重过滤；一次加载模型、按 ≤4 条分片交错、段级毫秒时间码，临时 wav 用完即删；worker 不可用时跳过字幕直接出纯拼图，不依赖任何第三方软件运行",
            "single_pass_frames": "高速流水线：启动时零 -version 探测；MP4/MOV 按需直读 moov 头（零 ffprobe 启动）；单遍 FFmpeg 解码按 thumb_width 缩放 + stdout JPEG pipe 直喂内存，抽帧时一次解码 RGB 供去重/方向/拼图全程复用；uniform 按全片均分、interval 按固定秒数，两者均单遍解码且帧数 ≤ max_frames；常规精确档默认多线程软解（M1 实测比 VideoToolbox 硬解快 2.7–9.2×，硬解回读吃掉收益）；可选 fast_preview 极速预览档（仅解关键帧，相对全解码档 11–60× 提速，4K HEVC 该档启用 VT；GOP 较长时尾部覆盖可能折损）；超长片只解码前 max_decode_seconds 秒",
            "orientation_correction": "读 side_data_list.rotation；仅无元数据时按批次抽样 1 次四宫格正立识别，结论整批套用；可用 --force-orient 离线手动指定",
            "boundary_safe": "1s 短视频 ≥3 帧；长视频解码硬封顶 600s；抽帧超时半分辨率降级重试 1 次仍失败才报错；ASR 按分片预算超时，损失仅限当前片并自动降级出纯拼图；1 个与整批同一链路",
            "idempotent": "默认跳过已存在的连环画，--force 覆盖",
            "manifest": "每次 run 在输出目录写 manifest.json 汇总全部结果，并写 _源视频映射.json 供精选归集使用",
            "selection_collect": "精选归集：在输出目录删掉不要的缩略图、只留想要的，再执行 collect（或 GUI「精选归集」按钮）把对应原视频『移动』到 <原视频共同目录>/精选；不复制、不占额外空间、绝不覆盖目标同名文件"
        },
        "output_conventions": {
            "collage": "<stem>_连环画摘要.jpg",
            "gist": "<stem>_大意.txt（--gist 或 config.export_gist_txt）",
            "srt": "<stem>.zh.srt（--srt 或 config.export_srt）",
            "manifest": "manifest.json",
            "source_map": "_源视频映射.json",
            "fingerprint": "FNV-1a 64(file_header_1MB) + file_size，跨平台稳定"
        },
        "envelope": "{schema_version, command, status, data, errors, warnings}",
        "exit_codes": {"0": "成功", "2": "用法错", "1": "应用错"},
        // 只暴露真实可消费的契约字段；旧配置兼容字段不参与 AI 调用契约
        "defaults": {
            "capture_mode": "uniform",
            "interval_seconds": 5.0,
            "density_mode": "Auto",
            "thumb_width": 600,
            "max_frames_per_collage": 25,
            "deduplicate": true,
            "similarity_threshold": 12,
            "show_frame_number": true,
            "show_timestamp": true,
            "show_captions": false,
            "export_gist_txt": false,
            "export_srt": false,
            "parallel_workers": 2,
            "fast_preview": false,
            "auto_orient_vlm": true,
            "force_orient_deg": null,
            "max_decode_seconds": 600
        },
        "deprecated_config_fields": [
            "scene_threshold（旧配置兼容，单遍均匀采样不再使用）",
            "asr_engine（旧配置兼容，固定常驻 worker 双后端择优）",
            "asr_model（旧配置兼容，由隐藏设置/共享配置决定）",
            "speaker_diarization（旧配置兼容，不提供角色分离）"
        ],
        "requirements": "FFmpeg（exe 同目录或 PATH；非 MP4/MOV 由 ffmpeg -i 解析回退，无需 ffprobe）；字幕首选同目录 asr_worker.js + 本机 node / sherpa-onnx / SenseVoiceSmall int8 模型（自动发现，可切 paraformer-zh int8，缺失回退 asr_worker.py + FunASR SenseVoiceSmall，再缺失则跳过字幕直接出纯拼图；Silero VAD 前置门控，无人声不识别；不依赖任何第三方软件运行）"
    })
}

async fn run_one_folder(
    folder: &Path,
    cfg: &AppConfig,
    out_override: Option<&Path>,
    dry_run: bool,
    force: bool,
    videos: Vec<PathBuf>,
) -> Result<(Manifest, Option<PathBuf>, Vec<String>), Vec<String>> {
    let out_dir = out_override
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| video_storyboard_rs::default_output_dir_for(folder));

    if !dry_run {
        fs::create_dir_all(&out_dir).map_err(|e| vec![e.to_string()])?;
    }

    eprintln!(
        "[run] 扫描到 {} 个视频，输出目录 {}，dry_run={}",
        videos.len(),
        out_dir.display(),
        dry_run
    );

    let mut items = Vec::with_capacity(videos.len());
    let mut pending: Vec<(usize, PathBuf)> = Vec::new();
    for (idx, video) in videos.iter().enumerate() {
        let fp = fingerprint(video).unwrap_or_else(|_| "unknown".to_string());
        let (jpg, gist, srt) = companion_paths(&out_dir, video);
        let existing = jpg.is_file() && jpg.metadata().map(|m| m.len() > 0).unwrap_or(false);
        if existing && !force && !dry_run {
            items.push(ManifestItem {
                video: video.to_string_lossy().to_string(),
                fingerprint: fp,
                duration_sec: None,
                output: Some(jpg.to_string_lossy().to_string()),
                gist: if gist.is_file() {
                    Some(gist.to_string_lossy().to_string())
                } else {
                    None
                },
                srt: if srt.is_file() {
                    Some(srt.to_string_lossy().to_string())
                } else {
                    None
                },
                orientation_correction: None,
                status: "skipped_existing".to_string(),
                error: None,
            });
        } else {
            pending.push((idx, video.clone()));
            items.push(ManifestItem {
                video: video.to_string_lossy().to_string(),
                fingerprint: fp,
                duration_sec: None,
                output: Some(jpg.to_string_lossy().to_string()),
                gist: None,
                srt: None,
                orientation_correction: None,
                status: if dry_run {
                    "planned".to_string()
                } else {
                    "pending".to_string()
                },
                error: None,
            });
        }
    }

    if !dry_run && !pending.is_empty() {
        let ffmpeg = match FFmpegTool::new() {
            Ok(f) => f,
            Err(e) => return Err(vec![e.to_string()]),
        };
        let processor = std::sync::Arc::new(VideoProcessor::new(cfg.clone(), ffmpeg));
        let out = out_dir.clone();
        video_storyboard_rs::run_batch(
            &processor,
            &pending,
            &out,
            cfg.parallel_workers,
            |msg| eprintln!("[asr] {}", msg),
            |_idx| {},
            |idx, r| {
                let item = &mut items[idx];
                if r.success {
                    item.status = "ok".to_string();
                    item.output = Some(r.output_path.to_string_lossy().to_string());
                    item.orientation_correction = r.orientation_deg.filter(|d| *d != 0);
                    let (_, gist, srt) = companion_paths(&out_dir, &r.video_path);
                    if cfg.export_gist_txt && gist.is_file() {
                        item.gist = Some(gist.to_string_lossy().to_string());
                    }
                    if cfg.export_srt && srt.is_file() {
                        item.srt = Some(srt.to_string_lossy().to_string());
                    }
                } else {
                    item.status = "failed".to_string();
                    item.error = r.error;
                }
            },
            || false,
        )
        .await;
    }

    let errors: Vec<String> = items
        .iter()
        .filter(|i| i.status == "failed")
        .map(|i| format!("{}: {}", i.video, i.error.clone().unwrap_or_default()))
        .collect();
    let ok = items.iter().filter(|i| i.status == "ok").count();
    let skipped = items
        .iter()
        .filter(|i| i.status == "skipped_existing")
        .count();
    let planned = items.iter().filter(|i| i.status == "planned").count();
    let failed = errors.len();

    let manifest = Manifest {
        schema_version: SCHEMA_VERSION,
        generated_at: utc_now_iso(),
        source_folder: folder.to_string_lossy().to_string(),
        output_folder: out_dir.to_string_lossy().to_string(),
        config: cfg.clone(),
        summary: json!({"total": items.len(), "ok": ok, "skipped_existing": skipped, "planned": planned, "failed": failed}),
        items,
    };

    let manifest_path = out_dir.join("manifest.json");
    if !dry_run {
        let bytes = match serde_json::to_vec_pretty(&manifest) {
            Ok(b) => b,
            Err(e) => return Err(vec![e.to_string()]),
        };
        if let Err(e) = fs::write(&manifest_path, bytes) {
            return Err(vec![e.to_string()]);
        }
        // V1.2.1：写缩略图→原视频映射，供「精选归集」一键移动使用
        let mut map = SourceMap::default();
        for it in &manifest.items {
            if matches!(it.status.as_str(), "ok" | "skipped_existing") {
                if let Some(out) = it.output.as_deref() {
                    map.insert(Path::new(out), Path::new(&it.video));
                }
            }
        }
        if let Err(e) = map.save(&out_dir) {
            eprintln!("[collect] 写入源视频映射失败: {}", e);
        }
        let ads = video_storyboard_rs::clean_appledouble(&out_dir);
        if ads > 0 {
            eprintln!("[collect] 已清理外置盘伴生文件 {} 个", ads);
        }
    }

    let map_path = if dry_run {
        None
    } else {
        Some(out_dir.join(select::MAP_FILE_NAME))
    };
    Ok((manifest, map_path, errors))
}

/// V1.2.2：支持多个文件夹排队；单文件夹时返回结构与旧版一致
async fn run_cmd(args: &[String]) -> (Envelope, ExitCode) {
    let (folders, cfg, out_override, dry_run, force, recursive) = match parse_opts(args) {
        Ok(v) => v,
        Err(e) => {
            if e.to_string() == "__HELP__" {
                print!("{}", HELP);
                return (Envelope::ok("describe", describe_data()), ExitCode::SUCCESS);
            }
            return (
                Envelope::error("run", vec![e.to_string()]),
                ExitCode::from(2),
            );
        }
    };

    let mut all_items = Vec::new();
    let mut all_errors = Vec::new();
    let mut folder_results = Vec::new();
    let mut last_map: Option<PathBuf> = None;
    let mut dedup = DedupIndex::default();
    for (i, folder) in folders.iter().enumerate() {
        let out = out_override
            .clone()
            .unwrap_or_else(|| video_storyboard_rs::default_output_dir_for(folder));
        if !folder.is_dir() {
            all_errors.push(format!("输入目录不存在: {}", folder.display()));
            folder_results.push(json!({
                "folder": folder.to_string_lossy(),
                "output_folder": out.to_string_lossy(),
                "status": "error"
            }));
            continue;
        }
        let scanned = match scan_videos(folder, recursive) {
            Ok(v) => v,
            Err(e) => {
                all_errors.push(e.to_string());
                folder_results.push(json!({
                    "folder": folder.to_string_lossy(),
                    "output_folder": out.to_string_lossy(),
                    "status": "error"
                }));
                continue;
            }
        };
        let before = scanned.len();
        let videos: Vec<PathBuf> = scanned.into_iter().filter(|p| dedup.insert(p)).collect();
        let dup = before - videos.len();
        eprintln!(
            "[run] 队列 {}/{}: {} → {}（{} 条，去重跳过 {} 条）",
            i + 1,
            folders.len(),
            folder.display(),
            out.display(),
            videos.len(),
            dup
        );
        match run_one_folder(
            folder,
            &cfg,
            out_override.as_deref(),
            dry_run,
            force,
            videos,
        )
        .await
        {
            Ok((manifest, map, errs)) => {
                folder_results.push(json!({
                    "folder": folder.to_string_lossy(),
                    "output_folder": out.to_string_lossy(),
                    "total": manifest.summary["total"],
                    "ok": manifest.summary["ok"],
                    "failed": manifest.summary["failed"],
                    "skipped_existing": manifest.summary["skipped_existing"],
                    "duplicate_skipped": dup
                }));
                all_items.extend(manifest.items);
                all_errors.extend(errs);
                if map.is_some() {
                    last_map = map;
                }
            }
            Err(errs) => {
                folder_results.push(json!({
                    "folder": folder.to_string_lossy(),
                    "output_folder": out.to_string_lossy(),
                    "status": "error"
                }));
                all_errors.extend(errs);
            }
        }
    }

    let total = all_items.len();
    let ok = all_items.iter().filter(|i| i.status == "ok").count();
    let skipped = all_items
        .iter()
        .filter(|i| i.status == "skipped_existing")
        .count();
    let planned = all_items.iter().filter(|i| i.status == "planned").count();
    let failed = all_items.iter().filter(|i| i.status == "failed").count();
    let manifest = Manifest {
        schema_version: SCHEMA_VERSION,
        generated_at: utc_now_iso(),
        source_folder: folders[0].to_string_lossy().to_string(),
        output_folder: if folders.len() == 1 {
            out_override
                .clone()
                .unwrap_or_else(|| video_storyboard_rs::default_output_dir_for(&folders[0]))
                .to_string_lossy()
                .to_string()
        } else {
            format!("队列：{} 个文件夹各自输出", folders.len())
        },
        config: cfg.clone(),
        summary: json!({"total": total, "ok": ok, "skipped_existing": skipped, "planned": planned, "failed": failed}),
        items: all_items,
    };
    let data = json!({
        "manifest": manifest,
        "folders": folder_results,
        "source_map": if dry_run || folders.len() > 1 { Value::Null } else {
            last_map.map(|p| Value::String(p.to_string_lossy().to_string())).unwrap_or(Value::Null)
        },
        "dry_run": dry_run
    });
    if all_errors.is_empty() {
        (Envelope::ok("run", data), ExitCode::SUCCESS)
    } else {
        (
            Envelope::partial("run", data, all_errors),
            ExitCode::FAILURE,
        )
    }
}

/// 精选归集：把保留缩略图对应的原视频移动到精选目录
async fn collect_cmd(args: &[String]) -> (Envelope, ExitCode) {
    let mut thumb_dir: Option<PathBuf> = None;
    let mut dest: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--dest" => {
                i += 1;
                match args.get(i) {
                    Some(v) => dest = Some(PathBuf::from(v)),
                    None => {
                        return (
                            Envelope::error("collect", vec!["--dest 缺少目录参数".into()]),
                            ExitCode::from(2),
                        )
                    }
                }
            }
            "--dry-run" => dry_run = true,
            "-h" | "--help" => {
                println!("{}", HELP);
                return (Envelope::ok("collect", json!({})), ExitCode::SUCCESS);
            }
            other if other.starts_with('-') => {
                return (
                    Envelope::error("collect", vec![format!("未知选项: {}", other)]),
                    ExitCode::from(2),
                )
            }
            other => {
                if thumb_dir.is_none() {
                    thumb_dir = Some(PathBuf::from(other));
                } else {
                    return (
                        Envelope::error("collect", vec![format!("多余参数: {}", other)]),
                        ExitCode::from(2),
                    );
                }
            }
        }
        i += 1;
    }
    let Some(thumb_dir) = thumb_dir else {
        return (
            Envelope::error("collect", vec!["缺少缩略图目录参数".into()]),
            ExitCode::from(2),
        );
    };
    match select::collect_selected(&thumb_dir, dest, dry_run) {
        Ok(report) => {
            let summary = report.summary_line();
            let has_err = !report.errors.is_empty();
            let data = serde_json::to_value(report).unwrap_or(Value::Null);
            if has_err {
                (
                    Envelope::partial("collect", data, vec![summary]),
                    ExitCode::FAILURE,
                )
            } else {
                (Envelope::ok("collect", data), ExitCode::SUCCESS)
            }
        }
        Err(e) => (
            Envelope::error("collect", vec![e.to_string()]),
            ExitCode::FAILURE,
        ),
    }
}

/// 极简 stdio JSON-RPC 2.0 MCP 薄壳（零新依赖，WorkBuddy 可直连）
async fn mcp_loop() -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let resp = json!({"jsonrpc":"2.0","id":Value::Null,"error":{"code":-32700,"message":e.to_string()}});
                writeln!(stdout, "{}", resp)?;
                stdout.flush()?;
                continue;
            }
        };
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let is_notification = req.get("id").is_none();

        let result: Option<Value> = match method {
            "initialize" => Some(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "video-storyboard-cli", "version": env!("CARGO_PKG_VERSION")}
            })),
            "notifications/initialized" => None,
            "tools/list" => Some(json!({"tools": [
                {
                    "name": "describe",
                    "description": "返回视频连环画工具能力、默认配置与输出约定",
                    "inputSchema": {"type":"object","properties":{}}
                },
                {
                    "name": "dry_run",
                    "description": "扫描文件夹并列出待处理视频与内容指纹，不写任何文件",
                    "inputSchema": {"type":"object","required":["folder"],"properties":{
                        "folder": {"type":"string","description":"视频所在文件夹绝对路径"},
                        "recursive": {"type":"boolean","default":true}
                    }}
                },
                {
                    "name": "run",
                    "description": "批量生成视频连环画与 manifest.json；幂等跳过已存在结果",
                    "inputSchema": {"type":"object","required":["folder"],"properties":{
                        "folder": {"type":"string","description":"视频所在文件夹绝对路径"},
                        "out": {"type":"string","description":"输出目录（默认与输入文件夹同级生成「<原文件夹名>视频摘要」；填了则统一输出）"},
                        "captions": {"type":"boolean","default":false},
                        "gist": {"type":"boolean","default":false},
                        "srt": {"type":"boolean","default":false},
                        "workers": {"type":"integer","minimum":1,"maximum":4,"default":2},
                        "fast_preview": {"type":"boolean","default":false,"description":"极速预览档：仅解关键帧，相对全解码档 11–60× 提速但尾部覆盖可能折损"},
                        "force": {"type":"boolean","default":false},
                        "dry_run": {"type":"boolean","default":false}
                    }}
                },
                {
                    "name": "collect",
                    "description": "精选归集：把输出目录中仍保留的缩略图对应的原始视频『移动』到精选文件夹（不复制、不覆盖）",
                    "inputSchema": {"type":"object","required":["thumb_dir"],"properties":{
                        "thumb_dir": {"type":"string","description":"连环画输出目录（含 _源视频映射.json）"},
                        "dest": {"type":"string","description":"精选目录（默认 <原视频共同目录>/精选）"},
                        "dry_run": {"type":"boolean","default":false}
                    }}
                }
            ]})),
            "tools/call" => {
                let name = req
                    .get("params")
                    .and_then(|p| p.get("name"))
                    .and_then(|n| n.as_str())
                    .unwrap_or("");
                let params = req
                    .get("params")
                    .and_then(|p| p.get("arguments"))
                    .cloned()
                    .unwrap_or(json!({}));
                let (text, is_err) = match name {
                    "describe" => (
                        serde_json::to_string(&Envelope::ok("describe", describe_data()))?,
                        false,
                    ),
                    "dry_run" | "run" => {
                        let folder = params.get("folder").and_then(|v| v.as_str()).unwrap_or("");
                        let mut args = vec![folder.to_string(), "--dry-run".to_string()];
                        if name == "run" {
                            args.pop(); // 去掉 dry-run
                            if params
                                .get("dry_run")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false)
                            {
                                args.push("--dry-run".to_string());
                            }
                            if params
                                .get("force")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false)
                            {
                                args.push("--force".to_string());
                            }
                        }
                        if let Some(out) = params.get("out").and_then(|v| v.as_str()) {
                            args.push("--out".to_string());
                            args.push(out.to_string());
                        }
                        if let Some(w) = params.get("workers").and_then(|v| v.as_u64()) {
                            args.push("--workers".to_string());
                            args.push(w.to_string());
                        }
                        if params.get("captions").and_then(|v| v.as_bool()) == Some(false) {
                            args.extend(["--captions".to_string(), "off".to_string()]);
                        }
                        if params
                            .get("gist")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                        {
                            args.push("--gist".to_string());
                        }
                        if params.get("srt").and_then(|v| v.as_bool()).unwrap_or(false) {
                            args.push("--srt".to_string());
                        }
                        if params
                            .get("fast_preview")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                        {
                            args.push("--fast-preview".to_string());
                        }
                        let (env, _) = run_cmd(&args).await;
                        let failed = env.status == "error";
                        (serde_json::to_string(&env)?, failed)
                    }
                    "collect" => {
                        let thumb = params
                            .get("thumb_dir")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let mut args = vec![thumb.to_string()];
                        if let Some(dest) = params.get("dest").and_then(|v| v.as_str()) {
                            args.push("--dest".to_string());
                            args.push(dest.to_string());
                        }
                        if params
                            .get("dry_run")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                        {
                            args.push("--dry-run".to_string());
                        }
                        let (env, _) = collect_cmd(&args).await;
                        let failed = env.status == "error" || env.status == "partial";
                        (serde_json::to_string(&env)?, failed)
                    }
                    _ => (
                        serde_json::to_string(&Envelope::error(
                            "tools/call",
                            vec![format!("未知工具: {}", name)],
                        ))?,
                        true,
                    ),
                };
                Some(json!({"content":[{"type":"text","text":text}],"isError":is_err}))
            }
            _ => Some(json!({"error":{"code":-32601,"message":format!("未知方法: {}", method)}})),
        };
        if is_notification || result.is_none() {
            continue;
        }
        let resp = json!({"jsonrpc":"2.0","id":id,"result":result.unwrap()});
        writeln!(stdout, "{}", resp)?;
        stdout.flush()?;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        None | Some("-h") | Some("--help") => {
            print!("{}", HELP);
            ExitCode::SUCCESS
        }
        Some("describe") => {
            let env = Envelope::ok("describe", describe_data());
            println!("{}", serde_json::to_string_pretty(&env).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Some("asr-diag") => {
            video_storyboard_rs::asr_config::load_and_apply();
            println!("{}", video_storyboard_rs::asr_worker::asr_diagnostics());
            ExitCode::SUCCESS
        }
        Some("mcp") => match mcp_loop().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("mcp error: {}", e);
                ExitCode::FAILURE
            }
        },
        Some("run") => {
            let (env, code) = run_cmd(&args[1..]).await;
            println!("{}", serde_json::to_string_pretty(&env).unwrap_or_default());
            code
        }
        Some("collect") => {
            let (env, code) = collect_cmd(&args[1..]).await;
            println!("{}", serde_json::to_string_pretty(&env).unwrap_or_default());
            code
        }
        Some(other) => {
            let env = Envelope::error("main", vec![format!("未知子命令: {}", other)]);
            println!("{}", serde_json::to_string(&env).unwrap_or_default());
            ExitCode::from(2)
        }
    }
}
