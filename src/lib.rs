// 内部流水线函数参数较多（配置/路径/回调显式传参，避免隐式全局状态），统一允许
#![allow(clippy::too_many_arguments)]

use ab_glyph::{Font as _, FontVec, PxScale, ScaleFont as _};
use anyhow::{Context, Result};
use image::{DynamicImage, Rgb, RgbImage};
pub mod asr_config;
pub mod asr_worker;
mod mp4_meta;
pub mod select;
pub use asr_worker::{AsrItem, AsrWorker};

/// V1.2.2：默认输出目录 = 与输入文件夹同级，命名 `<原文件夹名>视频摘要`（原片目录零污染）
pub fn default_output_dir_for(root: &Path) -> PathBuf {
    let name = root.file_name().and_then(|s| s.to_str()).unwrap_or("视频");
    let parent = root
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!("{}视频摘要", name))
}

/// V1.2.2：轻量内容指纹（文件头 1MB FNV-1a + size，零依赖，跨目录识别同一条视频）
pub fn video_fingerprint(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let mut buf = vec![0u8; size.min(1024 * 1024) as usize];
    file.read_exact(&mut buf).ok()?;
    let mut h: u64 = 0xcbf29ce484222325;
    for b in &buf {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^= size;
    Some(format!("{:016x}-{}", h, size))
}

/// V1.2.2：内容去重索引——先按文件大小分组，只有同 size 才读 1MB 算指纹。
/// 正常批量中视频大小各不相同，几乎零额外 IO；同 size 才懒加载指纹比对。
#[derive(Default)]
pub struct DedupIndex {
    fp_by_size: HashMap<u64, Vec<String>>,
    paths_by_size: HashMap<u64, Vec<PathBuf>>,
}

impl DedupIndex {
    pub fn from_paths<I: IntoIterator<Item = PathBuf>>(paths: I) -> Self {
        let mut idx = Self::default();
        for p in paths {
            if let Ok(m) = fs::metadata(&p) {
                idx.paths_by_size.entry(m.len()).or_default().push(p);
            }
        }
        idx
    }

    /// 返回 true = 新视频（已登记）；false = 路径或内容重复
    pub fn insert(&mut self, path: &Path) -> bool {
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        let size = meta.len();
        if !self.fp_by_size.contains_key(&size) {
            if let Some(waiting) = self.paths_by_size.remove(&size) {
                let fps: Vec<String> = waiting
                    .iter()
                    .filter_map(|p| video_fingerprint(p))
                    .collect();
                self.fp_by_size.insert(size, fps);
            }
        }
        if let Some(fps) = self.fp_by_size.get_mut(&size) {
            let Some(fp) = video_fingerprint(path) else {
                return false;
            };
            if fps.contains(&fp) {
                return false;
            }
            fps.push(fp);
        } else {
            // 全新的 size，不可能内容重复，零 1MB 读取
            self.paths_by_size
                .entry(size)
                .or_default()
                .push(path.to_path_buf());
        }
        true
    }
}

/// V1.2.2：输出目录中该视频对应的连环画 JPG 路径（幂等续跑判定）
pub fn companion_jpg_for(out_dir: &Path, video: &Path) -> PathBuf {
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
    out_dir.join(format!("{}_连环画摘要.jpg", safe))
}
use imageproc::drawing::draw_text_mut;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// 当前并行路数（供 FFmpeg 线程数自适应，避免多路抢核）
static PARALLEL_WORKERS: AtomicUsize = AtomicUsize::new(2);
/// V1.2.1：高频正则全局编译一次，避免逐视频/逐帧重复构造
static PTS_TIME_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"pts_time:([0-9.]+)").unwrap());
static DISPLAYMATRIX_ROT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"rotation of\s+(-?\d+)\s+degrees").unwrap());
static FFMPEG_DURATION_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"Duration:\s*(\d+):(\d+):(\d+(?:\.\d+)?)").unwrap());
static FFMPEG_BITRATE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"bitrate:\s*(\d+)\s*kb/s").unwrap());
static FFMPEG_VIDEO_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r": Video:\s*([^,\n]+).*?(\d{2,5})x(\d{2,5})(?:[^\n]*?,\s*([\d.]+)\s*fps)?").unwrap()
});
/// 阴影 0.9 系数查表：避免拼图阴影逐像素浮点运算，视觉逐字节一致
static SHADOW_LUT: Lazy<[u8; 256]> = Lazy::new(|| {
    let mut lut = [0u8; 256];
    for (v, out) in lut.iter_mut().enumerate() {
        *out = (v as f32 * 0.9) as u8;
    }
    lut
});
use tempfile::tempdir;
use tokio::process::Command;
use walkdir::WalkDir;

// ==== 常量定义 ====
pub const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".mov", ".mkv", ".avi", ".wmv", ".flv", ".webm", ".m4v", ".ts", ".mts", ".3gp",
];

// ==== 子进程统一隐藏控制台窗口（Windows 下绝不让 ffmpeg / cmd / curl 弹黑窗）====
fn hidden_std_cmd<S: AsRef<std::ffi::OsStr>>(program: S) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    cmd
}

fn hidden_tokio_cmd<S: AsRef<std::ffi::OsStr>>(program: S) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    cmd
}

/// 外置盘（exFAT/SMB）写 JPEG 会生成 `._*` AppleDouble 伴生文件。
/// 双闸门精确删除（`._` 前缀 + ≤64KB），不走废纸篓、绝不误伤真图，也不触碰源目录。
pub fn clean_appledouble(dir: &Path) -> usize {
    let mut n = 0;
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name();
            if !name.to_string_lossy().starts_with("._") {
                continue;
            }
            if let Ok(meta) = e.metadata() {
                if meta.is_file() && meta.len() <= 65536 && fs::remove_file(e.path()).is_ok() {
                    n += 1;
                }
            }
        }
    }
    n
}

/// Windows 的 canonicalize 会返回 `\\?\C:\...` 扩展路径，FFmpeg / Python 对其兼容性差，
/// 统一去掉前缀，保留普通绝对路径。
fn clean_win_path(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

/// 缓存键标准化：去掉 Windows `\\?\` 扩展路径前缀、统一分隔符并小写，
/// 确保 ASR worker 缓存键与 process_video 缓存键一致。
pub fn normalize_path_key(p: &Path) -> String {
    let s = p.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    s.replace('/', "\\").to_lowercase()
}

// ==== 字体加载 ====
static FONT: Lazy<Option<FontVec>> = Lazy::new(|| {
    // ab_glyph 只支持单字体 TTF/OTF，不支持 TTC；随 App 打包思源黑体保证任意 Mac 都能画中文
    let mut font_paths: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            font_paths.push(dir.join("../Resources/SourceHanSansSC-Regular.ttf"));
            font_paths.push(dir.join("SourceHanSansSC-Regular.ttf"));
        }
    }
    font_paths
        .push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("res/SourceHanSansSC-Regular.ttf"));
    #[cfg(target_os = "macos")]
    font_paths.push(PathBuf::from(
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
    ));
    #[cfg(windows)]
    {
        font_paths.push(PathBuf::from("C:\\Windows\\Fonts\\msyh.ttf"));
        font_paths.push(PathBuf::from("C:\\Windows\\Fonts\\simhei.ttf"));
    }
    #[cfg(target_os = "linux")]
    font_paths.push(PathBuf::from(
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ));

    for path in &font_paths {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(font) = FontVec::try_from_vec(bytes) {
                return Some(font);
            }
        }
    }
    // 内嵌思源黑体兜底：Win10/11 常见 msyh.ttf 实为 TTC（ab_glyph 不支持），
    // 缺字体时标题/时间戳/字幕只剩底色块，内嵌后彻底摆脱外部文件与系统字体依赖。
    FontVec::try_from_vec(include_bytes!("../res/SourceHanSansSC-Regular.ttf").to_vec()).ok()
});

// ==== 配置模块 ====

/// 应用配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// 旧配置兼容字段：单遍均匀采样下不再使用场景阈值，界面不暴露
    #[serde(default = "default_scene_threshold")]
    pub scene_threshold: f64,
    pub capture_mode: CaptureMode,
    pub interval_seconds: f64,
    pub density_mode: DensityMode,
    pub thumb_width: u32,
    pub max_frames_per_collage: usize,
    pub output_folder: Option<PathBuf>,
    pub deduplicate: bool,
    pub similarity_threshold: u8,
    pub show_frame_number: bool,
    pub show_timestamp: bool,
    /// 默认关闭：批量筛素材先秒出纯拼图；需要文字大意时 GUI 勾选 / CLI --captions on
    #[serde(default)]
    pub show_captions: bool,
    /// 可选：额外输出 <片名>_大意.txt（默认不输出）
    #[serde(default)]
    pub export_gist_txt: bool,
    /// 可选：额外输出 <片名>.zh.srt（默认不输出）
    #[serde(default)]
    pub export_srt: bool,
    /// 并行文件数：0=自动（上限 4），1..=4 手动指定；默认 2（兼顾 8GB 内存与常驻 worker）
    #[serde(default = "default_parallel")]
    pub parallel_workers: usize,
    /// 以下三项为旧配置兼容字段：主流程固定使用常驻 SenseVoiceSmall + FSMN VAD worker，
    /// 不再按引擎/模型切换，也不提供角色分离，故界面与 CLI 均不暴露。
    #[serde(default = "default_asr_engine")]
    pub asr_engine: String,
    #[serde(default = "default_asr_model")]
    pub asr_model: String,
    #[serde(default)]
    pub speaker_diarization: bool,
    /// P1：批次级抽样方向判定（每批最多 1 次视觉判定，仅无旋转元数据时触发）
    #[serde(default = "default_true")]
    pub auto_orient_vlm: bool,
    /// 手动指定整批顺时针旋转角度 0/90/180/270（完全离线，不调 API；优先级最高）
    #[serde(default)]
    pub force_orient_deg: Option<i32>,
    /// 单条视频最大解码媒体时长（秒）：超出只采前 N 秒，防止超长片把批任务卡死
    #[serde(default = "default_max_decode_seconds")]
    pub max_decode_seconds: u64,
    /// 极速预览档（默认关）：仅解关键帧，实测 11–60× 提速，
    /// 代价是 GOP 较长时尾部覆盖可能折损；仅用于快速筛素材，正式出图请关闭
    #[serde(default)]
    pub fast_preview: bool,
}

fn default_scene_threshold() -> f64 {
    0.25
}

fn default_max_decode_seconds() -> u64 {
    600
}

fn default_parallel() -> usize {
    2
}

fn default_asr_engine() -> String {
    "funasr".to_string()
}

fn default_asr_model() -> String {
    "sensevoice-small".to_string()
}

fn default_true() -> bool {
    true
}

/// 采样模式：Scene/Hybrid 均表示「全片均匀覆盖」（Hybrid 仅为旧配置兼容别名），
/// Interval 表示「固定间隔」，两者都走单遍 FFmpeg 解码，绝不二次解码。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum CaptureMode {
    Scene,
    Interval,
    Hybrid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum DensityMode {
    Auto,
    Compact,
    Loose,
}

/// 本机物理内存（GB）；非 macOS 返回 0 表示不参与自适应。
fn physical_memory_gb() -> u64 {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
        {
            if let Ok(bytes) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>() {
                return bytes / (1024 * 1024 * 1024);
            }
        }
    }
    0
}

/// 并行路数按本机内存自适应：8GB 保持 2 路（常驻 ASR + 2 路解码最稳），
/// 12GB→3 路，16GB+→4 路。
fn default_parallel_workers() -> usize {
    let gb = physical_memory_gb();
    if gb >= 16 {
        4
    } else if gb >= 12 {
        3
    } else {
        2
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            scene_threshold: 0.25,
            capture_mode: CaptureMode::Scene,
            interval_seconds: 5.0,
            density_mode: DensityMode::Auto,
            thumb_width: 600,
            max_frames_per_collage: 25,
            output_folder: None,
            deduplicate: true,
            similarity_threshold: 12,
            show_frame_number: true,
            show_timestamp: true,
            show_captions: false,
            export_gist_txt: false,
            export_srt: false,
            parallel_workers: default_parallel_workers(),
            asr_engine: default_asr_engine(),
            asr_model: default_asr_model(),
            speaker_diarization: false,
            auto_orient_vlm: true,
            force_orient_deg: None,
            max_decode_seconds: default_max_decode_seconds(),
            fast_preview: false,
        }
    }
}

/// 获取配置文件路径
pub fn get_config_file_path() -> Result<PathBuf> {
    if let Some(mut path) = dirs::config_dir() {
        path.push("star_tap");
        path.push("video_storyboard");
        fs::create_dir_all(&path).context("创建配置目录失败")?;
        path.push("config.toml");
        return Ok(path);
    }
    Err(anyhow::anyhow!("无法找到配置目录"))
}

/// 加载配置
pub fn load_config() -> Result<AppConfig> {
    let config_path = get_config_file_path()?;
    if config_path.exists() {
        let content = fs::read_to_string(&config_path).context("读取配置文件失败")?;
        match toml::from_str(&content) {
            Ok(config) => Ok(config),
            Err(_) => {
                log::warn!("配置文件解析失败，使用默认配置");
                Ok(AppConfig::default())
            }
        }
    } else {
        Ok(AppConfig::default())
    }
}

/// 保存配置
pub fn save_config(config: &AppConfig) -> Result<()> {
    let config_path = get_config_file_path()?;
    let content = toml::to_string_pretty(config).context("序列化配置失败")?;
    fs::write(&config_path, content).context("写入配置文件失败")?;
    Ok(())
}

// ==== 文件系统工具模块 ====

/// 判断是否为 Mac 系统文件（._ 开头或隐藏文件）
pub fn is_macos_system_file(path: &Path) -> bool {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if name.starts_with("._") {
            return true;
        }
        if name.starts_with('.') && !name.starts_with("..") {
            return true;
        }
    }
    false
}

/// 判断是否应过滤文件（系统文件或小于指定大小）
pub fn should_filter_file(path: &Path, min_size_bytes: u64) -> bool {
    if is_macos_system_file(path) {
        return true;
    }

    if let Ok(metadata) = fs::metadata(path) {
        if metadata.len() < min_size_bytes {
            return true;
        }
    } else {
        return true;
    }

    false
}

/// 判断是否为视频文件
pub fn is_video_file(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let ext_lower = ext.to_lowercase();
        // 注意：VIDEO_EXTENSIONS 里的是带点的，所以我们要把扩展名加上点再比较
        VIDEO_EXTENSIONS
            .iter()
            .any(|&e| e == format!(".{}", ext_lower))
    } else {
        false
    }
}

/// 收集视频文件（递归目录，自动过滤系统文件和小文件）
pub fn collect_video_files(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            for entry in WalkDir::new(path).into_iter().filter_map(|e| e.ok()) {
                let p = entry.path();
                if is_macos_system_file(p) {
                    continue;
                }
                if is_video_file(p) && !should_filter_file(p, 1024 * 1024) {
                    files.push(p.to_path_buf());
                }
            }
        } else if !is_macos_system_file(path)
            && !should_filter_file(path, 1024 * 1024)
            && is_video_file(path)
        {
            files.push(path.to_path_buf());
        }
    }
    files
}

/// 路径自愈
pub fn path_self_healing(input_path: &Path) -> PathBuf {
    let path_str = input_path.to_string_lossy();
    let candidates = vec![
        input_path.to_path_buf(),
        PathBuf::from(path_str.replace("/ ", " ")),
        PathBuf::from(path_str.replace(" ", "\\ ")),
    ];

    for candidate in candidates {
        if candidate.exists() {
            return candidate;
        }
    }

    input_path.to_path_buf()
}

// ==== FFmpeg 工具模块 ====

#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    /// 元数据旋转角（已归一化 0/90/180/270）；0 表示无旋转元数据，需走 P1 视觉判定
    pub rotation: i32,
    pub fps: f64,
    pub bitrate: i64,
    pub codec: String,
    pub has_audio: bool,
}

#[derive(Debug, Clone)]
pub struct FrameData {
    pub path: PathBuf,
    pub timestamp: f64,
    pub dhash: Option<String>,
    /// V1.1.4：FFmpeg stdout pipe 直喂的内存 JPEG 字节，零中间帧文件
    pub bytes: Option<Vec<u8>>,
    /// V1.1.5：待应用的旋转角，合并到拼图缩放同一步，避免逐帧 JPEG 重编码
    pub rotate_deg: i32,
    /// V1.1.6：抽帧时一次解码得到的 RGB，去重/方向/拼图全程复用，杜绝每帧重复解码 JPEG
    pub rgb: Option<Arc<RgbImage>>,
}

impl FrameData {
    pub fn open_dynamic(&self) -> Result<DynamicImage> {
        if let Some(b) = &self.bytes {
            return Ok(image::load_from_memory(b)?);
        }
        Ok(image::open(&self.path)?)
    }

    pub fn open_rgb(&self) -> Result<RgbImage> {
        if let Some(r) = &self.rgb {
            return Ok((**r).clone());
        }
        Ok(self.open_dynamic()?.to_rgb8())
    }

    /// 零拷贝复用已解码的 RGB（优先），否则解码一次并缓存
    pub fn rgb_ref(&self) -> Option<&RgbImage> {
        self.rgb.as_deref()
    }

    /// 按 rotate_deg 旋转后的 RGB，供拼图/方向抽样一步到位
    pub fn open_rgb_rotated(&self) -> Result<RgbImage> {
        let rgb = self.open_rgb()?;
        Ok(match self.rotate_deg.rem_euclid(360) {
            90 => image::imageops::rotate90(&rgb),
            180 => image::imageops::rotate180(&rgb),
            270 => image::imageops::rotate270(&rgb),
            _ => rgb,
        })
    }
}

#[derive(Debug, Clone)]
pub struct FFmpegTool {
    pub ffmpeg_path: PathBuf,
    ffprobe_path: Option<PathBuf>,
}

impl FFmpegTool {
    /// 创建新的 FFmpegTool（V1.1.6：不再于启动时跑 ffmpeg/ffprobe -version，省 ~1354ms）
    pub fn new() -> Result<Self> {
        let (ffmpeg_path, ffprobe_path) = Self::find_ffmpeg()?;
        Ok(Self {
            ffmpeg_path,
            ffprobe_path,
        })
    }

    /// 只查找 ffmpeg；ffprobe 仅在真正回退时才按需查找
    fn find_ffmpeg() -> Result<(PathBuf, Option<PathBuf>)> {
        let ffmpeg = Self::find_ffmpeg_tool("ffmpeg")?;
        let ffprobe = Self::find_ffmpeg_tool("ffprobe").ok();
        Ok((ffmpeg, ffprobe))
    }

    /// 查找 FFmpeg 工具
    fn find_ffmpeg_tool(tool_name: &str) -> Result<PathBuf> {
        let mut candidate_paths = Vec::new();

        // 优先在 app 包内查找
        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(parent) = exe_path.parent() {
                candidate_paths.push(parent.join(tool_name));
                #[cfg(target_os = "windows")]
                candidate_paths.push(parent.join(format!("{}.exe", tool_name)));
            }
        }

        // 常见系统路径
        #[cfg(target_os = "macos")]
        {
            candidate_paths.push(PathBuf::from(format!("/usr/local/bin/{}", tool_name)));
            candidate_paths.push(PathBuf::from(format!("/opt/homebrew/bin/{}", tool_name)));
            candidate_paths.push(PathBuf::from(format!(
                "/opt/homebrew/opt/ffmpeg/bin/{}",
                tool_name
            )));
            candidate_paths.push(PathBuf::from(format!("/usr/bin/{}", tool_name)));
        }

        #[cfg(target_os = "linux")]
        {
            candidate_paths.push(PathBuf::from(format!("/usr/bin/{}", tool_name)));
            candidate_paths.push(PathBuf::from(format!("/usr/local/bin/{}", tool_name)));
        }

        #[cfg(target_os = "windows")]
        {
            candidate_paths.push(PathBuf::from(format!(r"C:\ffmpeg\bin\{}.exe", tool_name)));
            candidate_paths.push(PathBuf::from(format!(
                r"C:\Program Files\ffmpeg\bin\{}.exe",
                tool_name
            )));
        }

        // 先检查所有固定路径（纯文件存在性判断，零进程启动）
        for path in candidate_paths {
            if path.is_file() {
                return Ok(path);
            }
        }

        // PATH 查找
        if let Ok(path) = which::which(tool_name) {
            return Ok(path);
        }

        Err(anyhow::anyhow!(
            "无法找到 {}，请确保 FFmpeg 已安装",
            tool_name
        ))
    }

    /// 获取视频信息（仅非 MP4/MOV 回退路径调用；优先 ffprobe，缺失时由 ffmpeg -i 解析，零外部依赖）
    pub async fn get_video_info(&self, video_path: &Path) -> Result<VideoInfo> {
        let healed_path = path_self_healing(video_path);
        let ffprobe = match &self.ffprobe_path {
            Some(p) => p.clone(),
            None => return self.probe_with_ffmpeg(&healed_path).await,
        };
        let mut cmd = hidden_tokio_cmd(&ffprobe);
        cmd.args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(&healed_path);

        #[cfg(windows)]
        {
            cmd.creation_flags(0x08000000);
        }

        let output = cmd.output().await.context("执行 ffprobe 失败")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let code = output
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into());
            return Err(anyhow::anyhow!(
                "ffprobe 执行失败 (exit={}, ffprobe={}, input={}): {}",
                code,
                ffprobe.display(),
                healed_path.display(),
                if stderr.is_empty() {
                    "<无 stderr>"
                } else {
                    &stderr
                }
            ));
        }

        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).context("解析 ffprobe 输出失败")?;

        let streams = json.get("streams").and_then(|s| s.as_array());
        let mut video_stream = None;
        if let Some(stream_list) = streams {
            for stream in stream_list {
                if stream.get("codec_type") == Some(&serde_json::Value::String("video".into())) {
                    video_stream = Some(stream);
                    break;
                }
            }
        }

        let format = json.get("format").context("无法获取视频格式信息")?;

        let duration = format
            .get("duration")
            .and_then(|d| d.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);

        let bitrate = format
            .get("bit_rate")
            .and_then(|b| b.as_str())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);

        let has_audio = streams
            .map(|list| {
                list.iter().any(|s| {
                    s.get("codec_type").and_then(|v| v.as_str()) == Some("audio")
                        && s.get("codec_name").and_then(|v| v.as_str()) != Some("none")
                })
            })
            .unwrap_or(false);

        let (width, height, rotation, codec, fps) = if let Some(stream) = video_stream {
            let width = stream.get("width").and_then(|w| w.as_u64()).unwrap_or(0) as u32;
            let height = stream.get("height").and_then(|h| h.as_u64()).unwrap_or(0) as u32;

            // P0：手机竖拍常见 rotation 写在 side_data_list[].rotation（如 -90），
            // 原实现只读 tags.rotate/displaymatrix，导致日志里 rotation 恒为 0。
            // 归一化到 0/90/180/270；FFmpeg 抽帧默认 -autorotate=1 已按此转正。
            let mut rotation = 0;
            if let Some(side) = stream.get("side_data_list").and_then(|s| s.as_array()) {
                for item in side {
                    if let Some(r) = item.get("rotation") {
                        let deg = r.as_f64().or_else(|| r.as_i64().map(|v| v as f64));
                        if let Some(deg) = deg {
                            rotation = (deg.round() as i32).rem_euclid(360);
                            if rotation == 360 {
                                rotation = 0;
                            }
                            break;
                        }
                    }
                }
            }
            if rotation == 0 {
                if let Some(r) = stream
                    .get("tags")
                    .and_then(|t| t.get("rotate"))
                    .and_then(|r| r.as_str())
                    .and_then(|s| s.parse::<i32>().ok())
                {
                    rotation = r.rem_euclid(360);
                }
            }
            if rotation == 0 {
                if let Some(dm) = stream
                    .get("tags")
                    .and_then(|t| t.get("displaymatrix"))
                    .and_then(|v| v.as_str())
                {
                    // displaymatrix 形如 "rotation of 90 degrees"
                    if let Some(deg) = DISPLAYMATRIX_ROT_RE
                        .captures(dm)
                        .and_then(|c| c.get(1))
                        .and_then(|m| m.as_str().parse::<i32>().ok())
                    {
                        rotation = deg.rem_euclid(360);
                    }
                }
            }

            let codec = stream
                .get("codec_name")
                .and_then(|c| c.as_str())
                .unwrap_or("unknown")
                .to_string();

            let r_frame_rate = stream
                .get("r_frame_rate")
                .and_then(|r| r.as_str())
                .unwrap_or("0/1");

            let fps = Self::parse_fps(r_frame_rate);

            let (width, height) = if rotation == 90 || rotation == 270 {
                (height, width)
            } else {
                (width, height)
            };

            (width, height, rotation, codec, fps)
        } else {
            (0, 0, 0, "unknown".to_string(), 0.0)
        };

        Ok(VideoInfo {
            duration,
            width,
            height,
            rotation,
            fps,
            bitrate,
            codec,
            has_audio,
        })
    }

    /// V1.2.1：无 ffprobe 时的轻量回退——只跑一次 `ffmpeg -i`（不解码帧），
    /// 解析 stderr 的 Duration / Stream 信息；绝大多数 MP4/MOV 已走 moov 直读。
    async fn probe_with_ffmpeg(&self, video_path: &Path) -> Result<VideoInfo> {
        let mut cmd = hidden_tokio_cmd(&self.ffmpeg_path);
        cmd.args(["-hide_banner", "-i"]).arg(video_path);
        let output = cmd.output().await.context("执行 ffmpeg -i 探测失败")?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        Self::parse_ffmpeg_probe(&stderr)
            .with_context(|| format!("ffmpeg -i 无法解析视频信息: {}", video_path.display()))
    }

    fn parse_ffmpeg_probe(stderr: &str) -> Result<VideoInfo> {
        let duration = FFMPEG_DURATION_RE
            .captures(stderr)
            .and_then(|c| {
                let h = c.get(1)?.as_str().parse::<f64>().ok()?;
                let m = c.get(2)?.as_str().parse::<f64>().ok()?;
                let s = c.get(3)?.as_str().parse::<f64>().ok()?;
                Some(h * 3600.0 + m * 60.0 + s)
            })
            .unwrap_or(0.0);
        let bitrate = FFMPEG_BITRATE_RE
            .captures(stderr)
            .and_then(|c| c.get(1)?.as_str().parse::<i64>().ok())
            .map(|kb| kb * 1000)
            .unwrap_or(0);
        let has_audio = stderr.lines().any(|l| l.contains(": Audio:"));

        let (width, height, rotation, codec, fps) =
            if let Some(c) = FFMPEG_VIDEO_RE.captures(stderr) {
                let codec = c
                    .get(1)
                    .map(|m| m.as_str().split_whitespace().next().unwrap_or("unknown"))
                    .unwrap_or("unknown")
                    .to_string();
                let width = c
                    .get(2)
                    .and_then(|m| m.as_str().parse::<u32>().ok())
                    .unwrap_or(0);
                let height = c
                    .get(3)
                    .and_then(|m| m.as_str().parse::<u32>().ok())
                    .unwrap_or(0);
                let fps = c
                    .get(4)
                    .and_then(|m| m.as_str().parse::<f64>().ok())
                    .unwrap_or(0.0);
                let rotation = DISPLAYMATRIX_ROT_RE
                    .captures(stderr)
                    .and_then(|c| c.get(1))
                    .and_then(|m| m.as_str().parse::<i32>().ok())
                    .map(|d| d.rem_euclid(360))
                    .unwrap_or(0);
                let (width, height) = if rotation == 90 || rotation == 270 {
                    (height, width)
                } else {
                    (width, height)
                };
                (width, height, rotation, codec, fps)
            } else {
                (0, 0, 0, "unknown".to_string(), 0.0)
            };

        if width == 0 || height == 0 {
            return Err(anyhow::anyhow!("未找到视频流尺寸"));
        }
        Ok(VideoInfo {
            duration,
            width,
            height,
            rotation,
            fps,
            bitrate,
            codec,
            has_audio,
        })
    }

    fn parse_fps(fps_str: &str) -> f64 {
        if let Some((num, den)) = fps_str.split_once('/') {
            let num = num.parse::<f64>().unwrap_or(0.0);
            let den = den.parse::<f64>().unwrap_or(1.0);
            num / den
        } else {
            fps_str.parse::<f64>().unwrap_or(0.0)
        }
    }

    /// 提取帧（使用硬件加速和 threads）
    pub async fn extract_frame(
        &self,
        video_path: &Path,
        timestamp: f64,
        output_path: &Path,
    ) -> Result<bool> {
        let healed_path = path_self_healing(video_path);
        let mut cmd = hidden_tokio_cmd(&self.ffmpeg_path);

        // 启用硬件加速解码（macOS VideoToolbox）
        #[cfg(target_os = "macos")]
        {
            cmd.args(["-hwaccel", "videotoolbox"]);
        }

        // 显式指定线程数
        let threads = get_ffmpeg_threads(0).to_string();
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-threads",
            &threads,
            "-ss",
            &timestamp.to_string(),
            "-i",
        ])
        .arg(&healed_path)
        .args(["-frames:v", "1", "-q:v", "2", "-y"])
        .arg(output_path);

        #[cfg(windows)]
        {
            cmd.creation_flags(0x08000000);
        }

        let output = cmd.output().await.context("执行 ffmpeg 提取帧失败")?;

        Ok(output.status.success() && output_path.exists())
    }

    /// P0 核心优化：一次 FFmpeg 进程完成「均匀/固定间隔采样 + 多点抽帧 + 真实时间戳」。
    /// 取代原来每条视频「场景检测 1 次 + 每帧 -ss 1 次」的 25+ 次进程启动。
    /// 对超长视频只解码前 max_decode_seconds 秒，确保批量不卡死。
    pub async fn extract_frames_single_pass(
        &self,
        video_path: &Path,
        capture_mode: &CaptureMode,
        duration: f64,
        max_frames: usize,
        interval_seconds: f64,
        max_decode_seconds: u64,
        thumb_width: u32,
        out_dir: &Path,
        fast_preview: bool,
    ) -> Result<Vec<FrameData>> {
        let healed = path_self_healing(video_path);
        if fast_preview {
            log::info!("极速预览：仅解关键帧（尾部覆盖可能折损，正式出图请关闭）");
        }
        let max_frames = max_frames.clamp(4, 36);
        let decode_limit = if duration <= 0.0 {
            0.0
        } else {
            duration.min(max_decode_seconds.max(30) as f64)
        };
        if decode_limit <= 0.0 {
            let single = out_dir.join("frame_0000.jpg");
            return if self.extract_frame(video_path, 0.0, &single).await? {
                Ok(vec![FrameData {
                    path: single,
                    timestamp: 0.0,
                    dhash: None,
                    bytes: None,
                    rotate_deg: 0,
                    rgb: None,
                }])
            } else {
                Ok(Vec::new())
            };
        }

        // V1.1.7：两种真实采样模式，均走单遍 FFmpeg fps 解码，输出帧数恒 ≤ max_frames：
        // - 全片均匀（Scene/Hybrid 兼容）：按全片时长均分，保证长片全片覆盖；
        // - 固定间隔（Interval）：按 interval_seconds 抽帧，同时受 max_frames 上限保护；
        // 短视频 ≤10s 补点 ≥3 帧，避免只有 1 张黑图。
        let interval = if decode_limit <= 10.0 {
            (decode_limit / 3.0).max(0.05)
        } else if *capture_mode == CaptureMode::Interval {
            interval_seconds
                .max(0.1)
                .max(decode_limit / max_frames as f64)
        } else {
            decode_limit / max_frames as f64
        };
        // V1.2.1：缩放统一 fast_bilinear（M1 实测 ≤1.7% 提速、600px 缩略图零可见画质差异）
        let vf_tpl = format!(
            "fps={:.5},scale={{}}:-2:flags=fast_bilinear,showinfo",
            1.0 / interval.max(0.01)
        );
        let frame_cap = max_frames;

        // V1.2.1 Mac 实测（M1 8GB）：全片单遍解码 + scale + MJPEG pipe 链路上，
        // VideoToolbox 硬解因显存→内存回读与格式转换，比多线程软解慢 2.7–9.2×，
        // 故常规档一律软解。仅极速预览档（只解少量关键帧）遇到 4K HEVC 时保留 VT（快 ~3×）。
        let use_videotoolbox = if fast_preview {
            #[cfg(target_os = "macos")]
            {
                match self.get_video_info(&healed).await {
                    Ok(info) => info.codec.eq_ignore_ascii_case("hevc") && info.width >= 2160,
                    Err(_) => false,
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                false
            }
        } else {
            false
        };

        // V1.1.6 T8：线程数按 CPU 核心数 / 并行路数自适应，不再写死 2
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let threads = (cpus / PARALLEL_WORKERS.load(Ordering::Relaxed).max(1)).clamp(2, 8);
        let build_cmd = |vf: &str, cap: usize, vt: bool, color_fix: bool| {
            let mut cmd = hidden_tokio_cmd(&self.ffmpeg_path);
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "info",
                "-threads",
                &threads.to_string(),
            ]);
            #[cfg(target_os = "macos")]
            if vt {
                cmd.args(["-hwaccel", "videotoolbox"]);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = vt;
            if color_fix {
                // V1.2.1 实测补丁：Android 16 等机型写 reserved 色彩标记，FFmpeg 7.1 filtergraph
                // 初始化即报 Invalid color space；解码前用 h264_metadata bsf 规范 VUI 为 BT.709
                cmd.args([
                    "-bsf:v",
                    "h264_metadata=colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1",
                ]);
            }
            if duration > max_decode_seconds as f64 {
                cmd.args(["-t", &decode_limit.to_string()]);
            }
            // V1.2.1 极速预览档：跳过非关键帧解码，只解 GOP 关键帧（实测 11–60× 提速）
            if fast_preview {
                cmd.args(["-skip_frame", "nokey"]);
            }
            cmd.arg("-i")
                .arg(&healed)
                .args(["-vf", vf, "-frames:v", &cap.to_string()]);
            // stdout JPEG pipe 直喂内存，零中间帧文件写盘/read_dir/重复读回
            let _ = out_dir;
            cmd.args(["-q:v", "2", "-f", "image2pipe", "-vcodec", "mjpeg", "-"]);
            cmd.kill_on_drop(true);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.as_std_mut().creation_flags(0x08000000);
            }
            cmd
        };

        // 三级容错：0=策略档全分辨率 → 1=H.264 色彩标记修复全分辨率 → 2=软解半分辨率降级
        let mut attempt = 0u8;
        let mut color_fix = false;
        let out = loop {
            let (vf, cap, secs, vt) = match attempt {
                0 => (
                    vf_tpl.replace("{}", &thumb_width.to_string()),
                    frame_cap,
                    180,
                    use_videotoolbox,
                ),
                1 => (
                    vf_tpl.replace("{}", &thumb_width.to_string()),
                    frame_cap,
                    180,
                    false,
                ),
                _ => (
                    vf_tpl.replace("{}", &(thumb_width / 2).max(160).to_string()),
                    frame_cap.clamp(4, 16),
                    120,
                    false,
                ),
            };
            // 色彩修复档仅对 H.264 有意义；其他编码直接进半分辨率降级
            if attempt == 1 {
                let is_h264 = self
                    .get_video_info(&healed)
                    .await
                    .map(|info| info.codec.eq_ignore_ascii_case("h264"))
                    .unwrap_or(false);
                if !is_h264 {
                    color_fix = false;
                    attempt = 2;
                    continue;
                }
            }
            let mut cmd = build_cmd(&vf, cap, vt, color_fix);
            match tokio::time::timeout(std::time::Duration::from_secs(secs), cmd.output()).await {
                Ok(Ok(o)) if o.status.success() => break o,
                Ok(Ok(o)) if attempt == 2 => {
                    return Err(anyhow::anyhow!(
                        "单遍抽帧失败: {}",
                        String::from_utf8_lossy(&o.stderr)
                            .lines()
                            .last()
                            .unwrap_or("")
                    ))
                }
                Ok(Err(e)) if attempt == 2 => return Err(e).context("执行单遍抽帧失败"),
                Err(_) if attempt == 2 => {
                    return Err(anyhow::anyhow!("单遍抽帧超时（降级后仍 >120s）"))
                }
                _ => {
                    if attempt == 0 {
                        color_fix = true;
                        log::warn!("单遍抽帧失败，规范 H.264 色彩标记后重试");
                    } else {
                        color_fix = false;
                        log::warn!("单遍抽帧失败，降级半分辨率重试一次");
                    }
                    attempt += 1;
                }
            }
        };
        let stderr = String::from_utf8_lossy(&out.stderr);

        // showinfo 滤镜在最终输出帧上逐帧打印 pts_time，与输出 JPEG 顺序一一对应
        let mut pts = Vec::new();
        for cap in PTS_TIME_RE.captures_iter(&stderr) {
            if let Some(t) = cap.get(1).and_then(|m| m.as_str().parse::<f64>().ok()) {
                pts.push(t);
            }
        }
        let jpegs = split_jpeg_frames(&out.stdout);
        let mut frames: Vec<FrameData> = jpegs
            .into_iter()
            .enumerate()
            .map(|(i, bytes)| {
                // V1.1.6 T7：抽帧时解码一次 RGB 并全程复用，释放原 JPEG 字节
                let rgb = image::load_from_memory(&bytes)
                    .ok()
                    .map(|d| Arc::new(d.to_rgb8()));
                FrameData {
                    path: PathBuf::new(),
                    timestamp: pts.get(i).copied().unwrap_or(0.0),
                    dhash: None,
                    bytes: if rgb.is_some() { None } else { Some(bytes) },
                    rotate_deg: 0,
                    rgb,
                }
            })
            .collect();
        frames.sort_by(|a, b| {
            a.timestamp
                .partial_cmp(&b.timestamp)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        if frames.is_empty() {
            let single = out_dir.join("frame_fallback.jpg");
            if self.extract_frame(video_path, 0.0, &single).await? {
                frames.push(FrameData {
                    path: single,
                    timestamp: 0.0,
                    dhash: None,
                    bytes: None,
                    rotate_deg: 0,
                    rgb: None,
                });
            }
        }
        Ok(frames)
    }
}

// ==== 字幕大意模块（常驻 worker SRT → 时间码匹配） ====

#[derive(Debug, Clone)]
pub struct Caption {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

fn parse_srt_time(s: &str) -> Option<f64> {
    let s = s.trim().replace(',', ".");
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h: f64 = parts[0].parse().ok()?;
    let m: f64 = parts[1].parse().ok()?;
    let sec: f64 = parts[2].parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

/// 解析 SRT 为时间段 + 文本
pub fn parse_srt(srt: &str) -> Vec<Caption> {
    let mut out = Vec::new();
    let mut block = Vec::new();
    let flush = |block: &mut Vec<String>, out: &mut Vec<Caption>| {
        if block.is_empty() {
            return;
        }
        if let Some(pos) = block.iter().position(|l| l.contains("-->")) {
            let parts: Vec<&str> = block[pos].split("-->").collect();
            if parts.len() == 2 {
                if let (Some(start), Some(end)) =
                    (parse_srt_time(parts[0]), parse_srt_time(parts[1]))
                {
                    let text = block[pos + 1..].join("").trim().to_string();
                    if !text.is_empty() {
                        out.push(Caption { start, end, text });
                    }
                }
            }
        }
        block.clear();
    };
    for line in srt.lines() {
        if line.trim().is_empty() {
            flush(&mut block, &mut out);
        } else {
            block.push(line.trim().to_string());
        }
    }
    flush(&mut block, &mut out);
    out
}

/// 清理为画面大意：去标点、限长、去掉无意义残句
static SPEAKER_TAG: Lazy<Regex> = Lazy::new(|| Regex::new(r"\[Speaker\s*(\d+)\]").unwrap());

pub fn clean_caption(text: &str, max_chars: usize) -> Option<String> {
    // 兼容旧 SRT 里的角色分离标签，避免被标点清洗粘成 "Speaker1大家好"
    let text = SPEAKER_TAG.replace_all(text, "说话人$1｜");
    let mut cleaned = String::new();
    for ch in text.chars() {
        if ch.is_whitespace() || "，。！？、；：,.!?;:'\"“”‘’（）()[]【】—-…·".contains(ch)
        {
            continue;
        }
        cleaned.push(ch);
    }
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() < 2 {
        return None;
    }
    if chars.len() <= max_chars {
        Some(cleaned)
    } else {
        Some(format!(
            "{}…",
            chars[..max_chars].iter().collect::<String>()
        ))
    }
}

/// 把 FunASR 等输出的超长字幕段按标点/时间均分为短大意，避免多格画面重复同一句话
pub fn split_long_captions(captions: &[Caption], max_duration: f64) -> Vec<Caption> {
    let mut out = Vec::new();
    for c in captions {
        let dur = c.end - c.start;
        if dur <= max_duration {
            out.push(c.clone());
            continue;
        }
        let chars: Vec<char> = c.text.chars().collect();
        let mut start = c.start;
        let mut cursor = 0usize;
        while cursor < chars.len() && start < c.end {
            let remain = c.end - start;
            let target = ((max_duration / dur) * chars.len() as f64).max(1.0) as usize;
            let mut end_idx = (cursor + target).min(chars.len());
            if end_idx < chars.len() {
                for k in (cursor + 2..=end_idx).rev() {
                    if "，。！？、；：,.!?;:".contains(chars[k - 1]) {
                        end_idx = k;
                        break;
                    }
                }
            }
            let frac = end_idx as f64 / chars.len() as f64;
            let end = if end_idx >= chars.len() {
                c.end
            } else {
                (c.start + dur * frac).min(c.end)
            };
            let piece: String = chars[cursor..end_idx].iter().collect();
            if !piece.trim().is_empty() {
                out.push(Caption {
                    start,
                    end,
                    text: piece,
                });
            }
            start = if end > start {
                end
            } else {
                start + remain.min(0.5)
            };
            cursor = end_idx;
        }
    }
    out
}

/// 快速筛选用的大字字幕：随缩略图宽度自适应，最小 44pt（600 宽约 63pt，醒目易读）
pub fn caption_font_size(thumb_width: u32) -> f32 {
    (thumb_width as f32 * 0.105).max(44.0)
}

/// 单行可容纳的汉字数（留出左右边距与省略号空间）
pub fn caption_line_chars(thumb_width: u32) -> usize {
    let font = caption_font_size(thumb_width);
    ((thumb_width as f32 - 36.0) / font).floor().max(4.0) as usize
}

/// 两行大意最多字数
pub fn caption_max_chars(thumb_width: u32) -> usize {
    caption_line_chars(thumb_width) * 2
}

/// 按宽度把大意自动折成最多两行，末行放不下自动省略号
pub fn wrap_caption(text: &str, max_width: f32, font_px: f32, max_lines: usize) -> Vec<String> {
    let char_w = |c: char| {
        if c.is_ascii() {
            font_px * 0.55
        } else {
            font_px
        }
    };
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut w = 0f32;
    for c in text.chars() {
        let cw = char_w(c);
        if w + cw > max_width && !cur.is_empty() {
            if lines.len() + 1 >= max_lines {
                let mut last = cur;
                while !last.is_empty() && w + char_w('…') > max_width {
                    if let Some(ch) = last.pop() {
                        w -= char_w(ch);
                    }
                }
                last.push('…');
                lines.push(last);
                return lines;
            }
            lines.push(std::mem::take(&mut cur));
            w = 0f32;
        }
        cur.push(c);
        w += cw;
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// 按帧时间码取该格字幕大意；容错 ±2s 处理采样点与字幕段的间隙
pub fn caption_for_time(captions: &[Caption], t: f64, max_chars: usize) -> Option<String> {
    if let Some(c) = captions.iter().find(|c| t >= c.start && t <= c.end) {
        return clean_caption(&c.text, max_chars);
    }
    captions
        .iter()
        .filter(|c| (c.start - t).abs() <= 2.0 || (c.end - t).abs() <= 2.0)
        .min_by(|a, b| {
            let da = (a.start - t).abs().min((a.end - t).abs());
            let db = (b.start - t).abs().min((b.end - t).abs());
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .and_then(|c| clean_caption(&c.text, max_chars))
}

/// 生成可选的大意文本：按帧时间码列出每格大意（去重复内容）
pub fn gist_text_for_frames(
    frames: &[FrameData],
    captions: &[Caption],
    max_chars: usize,
) -> String {
    let mut lines = Vec::new();
    let mut last: Option<String> = None;
    for frame in frames {
        if let Some(text) = caption_for_time(captions, frame.timestamp, max_chars) {
            if last.as_deref() == Some(&text) {
                continue;
            }
            let mins = (frame.timestamp / 60.0) as i32;
            let secs = (frame.timestamp % 60.0) as i32;
            lines.push(format!("[{:02}:{:02}] {}", mins, secs, text));
            last = Some(text);
        }
    }
    lines.join("\n")
}

// ==== P1：无元数据视频的视觉方向决策（四宫格正立识别 + qwen3-vl-plus） ====

/// 只对已经抽出的帧做一次视觉判定，不额外启动 FFmpeg。
/// 把中间帧的 0°/90°/180°/270° 四个候选拼成 2×2 网格，让视觉模型挑出「人物头朝上」的一格。
/// 实测比直接问「顺时针转多少度」稳定得多（后者常把 90/270 判反），3/3 全对。
/// 返回把画面转为正立所需的顺时针角度 0/90/180/270；失败返回 None（不影响出图）。
fn detect_orientation_vlm(frames: &[FrameData]) -> Option<i32> {
    let key = std::env::var("DASHSCOPE_API_KEY").ok()?;
    if key.trim().is_empty() || frames.is_empty() {
        return None;
    }
    let curl = which::which("curl").ok()?;
    let dir = tempdir().ok()?;
    let sample = &frames[frames.len() / 2];
    let base = DynamicImage::ImageRgb8(sample.open_rgb().ok()?).thumbnail(600, 600);

    let (cell_w, cell_h) = (300u32, 300u32);
    let mut sheet = RgbImage::from_pixel(cell_w * 2, cell_h * 2, Rgb([255, 255, 255]));
    let candidates: [(char, i32); 4] = [('A', 0), ('B', 90), ('C', 180), ('D', 270)];
    for (i, (label, deg)) in candidates.iter().enumerate() {
        let candidate = match deg {
            90 => base.rotate90(),
            180 => base.rotate180(),
            270 => base.rotate270(),
            _ => base.clone(),
        };
        let candidate = candidate.thumbnail(cell_w - 16, cell_h - 40);
        let ox = (i % 2) as u32 * cell_w + (cell_w - candidate.width()) / 2;
        let oy = (i / 2) as u32 * cell_h + 32;
        image::imageops::overlay(&mut sheet, &candidate.to_rgb8(), ox as i64, oy as i64);
        if let Some(font) = FONT.as_ref() {
            draw_text_mut(
                &mut sheet,
                Rgb([210, 40, 40]),
                (i % 2) as i32 * cell_w as i32 + 12,
                (i / 2) as i32 * cell_h as i32 + 4,
                PxScale::from(28.0),
                font,
                &label.to_string(),
            );
        }
    }
    let grid_path = dir.path().join("orient_grid.png");
    image::DynamicImage::ImageRgb8(sheet)
        .save(&grid_path)
        .ok()?;
    let b64 = base64_encode(&fs::read(&grid_path).ok()?);

    let prompt = "这是一张 2×2 拼图，四格分别标注 A（左上）、B（右上）、C（左下）、D（右下），是同一张照片分别旋转 0°、顺时针90°、180°、顺时针270° 后的样子。请找出其中人物头朝上、脚朝下、画面正立的那一格（没有人物则看建筑或树木是否竖直向上）。只回答一个字母：A、B、C 或 D。";
    let body = serde_json::json!({
        "model": "qwen3-vl-plus",
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": prompt},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", b64)}}
            ]
        }],
        "max_tokens": 8
    });
    let body_path = dir.path().join("body.json");
    let header_path = dir.path().join("header.txt");
    fs::write(&body_path, body.to_string()).ok()?;
    fs::write(
        &header_path,
        format!(
            "Authorization: Bearer {}\r\nContent-Type: application/json\r\n",
            key
        ),
    )
    .ok()?;

    let out = hidden_std_cmd(curl)
        .args(["-s", "--max-time", "15", "-H"])
        .arg(format!("@{}", header_path.display()))
        .arg("--data-binary")
        .arg(format!("@{}", body_path.display()))
        .arg("https://dashscope.aliyuncs.com/compatible-mode/v1/chat/completions")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let resp: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let text = resp
        .get("choices")?
        .as_array()?
        .first()?
        .get("message")?
        .get("content")?
        .as_str()?;
    let first = text.trim().chars().next()?.to_ascii_uppercase();
    match first {
        'A' => Some(0),
        'B' => Some(90),
        'C' => Some(180),
        'D' => Some(270),
        _ => None,
    }
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// V1.1.5：只标记旋转角，旋转与缩放合并到拼图同一步完成，零逐帧 JPEG 重编码
fn rotate_frames(frames: &mut [FrameData], deg: i32) {
    let deg = deg.rem_euclid(360);
    if deg == 0 {
        return;
    }
    for frame in frames.iter_mut() {
        frame.rotate_deg = (frame.rotate_deg + deg).rem_euclid(360);
    }
}

// ==== 图像处理模块 ====

#[derive(Debug, Clone, Copy)]
pub struct Layout {
    pub cols: usize,
    pub rows: usize,
}

pub struct ImageProcessor;

impl ImageProcessor {
    /// 计算感知哈希 (dHash) - 用于去重
    pub fn calculate_dhash(img: &RgbImage) -> Option<String> {
        let resized = image::imageops::resize(img, 9, 8, image::imageops::FilterType::Triangle);

        let mut pixels = Vec::with_capacity(9 * 8);
        for y in 0..8 {
            for x in 0..9 {
                let pixel = resized.get_pixel(x, y);
                let gray = (pixel[0] as u32 + pixel[1] as u32 + pixel[2] as u32) / 3;
                pixels.push(gray as u8);
            }
        }

        let mut hash_str = String::with_capacity(64);
        for y in 0..8 {
            for x in 0..8 {
                let left = pixels[y * 9 + x];
                let right = pixels[y * 9 + x + 1];
                hash_str.push(if left > right { '1' } else { '0' });
            }
        }

        Some(hash_str)
    }

    /// 计算汉明距离
    pub fn hamming_distance(h1: &str, h2: &str) -> usize {
        if h1.len() != h2.len() {
            return h1.len().max(h2.len());
        }
        h1.chars().zip(h2.chars()).filter(|(a, b)| a != b).count()
    }

    /// 计算拼图布局
    pub fn calculate_layout(frame_count: usize, density: &DensityMode) -> Layout {
        match density {
            DensityMode::Compact => Layout { cols: 5, rows: 5 },
            DensityMode::Loose => Layout { cols: 3, rows: 3 },
            DensityMode::Auto => {
                if frame_count <= 1 {
                    Layout { cols: 1, rows: 1 }
                } else if frame_count <= 2 {
                    Layout { cols: 2, rows: 1 }
                } else if frame_count <= 4 {
                    Layout { cols: 2, rows: 2 }
                } else if frame_count <= 6 {
                    Layout { cols: 3, rows: 2 }
                } else if frame_count <= 9 {
                    Layout { cols: 3, rows: 3 }
                } else if frame_count <= 12 {
                    Layout { cols: 4, rows: 3 }
                } else if frame_count <= 16 {
                    Layout { cols: 4, rows: 4 }
                } else if frame_count <= 20 {
                    Layout { cols: 5, rows: 4 }
                } else {
                    Layout { cols: 5, rows: 5 }
                }
            }
        }
    }

    /// 创建拼图
    pub fn create_collage(
        frames: &[FrameData],
        output_path: &Path,
        video_name: &str,
        config: &AppConfig,
        layout: Layout,
        captions: &[Caption],
    ) -> Result<bool> {
        if frames.is_empty() {
            return Ok(false);
        }

        let first_frame = match frames[0].open_rgb_rotated() {
            Ok(img) => img,
            Err(_) => return Ok(false),
        };

        let base_aspect = first_frame.height() as f32 / first_frame.width() as f32;
        let thumb_width = config.thumb_width;
        // 抽帧已在 FFmpeg 侧缩放到 thumb_width，旋转 90/270 后宽高互换，需按旋转后尺寸重算
        let thumb_height = (thumb_width as f32 * base_aspect).round() as u32;

        let margin = 16;
        let gap = 8;
        let header_height = if !video_name.is_empty() { 132 } else { 0 };

        // 字幕放在图片下方独立圆角卡片，不遮挡画面；两行固定高度保证网格整齐
        let font_px = caption_font_size(thumb_width);
        let line_h = (font_px * 1.28) as u32;
        let has_caption_zone = config.show_captions && !captions.is_empty();
        let caption_zone_h = if has_caption_zone { line_h * 2 + 24 } else { 0 };
        let cell_h = thumb_height
            + if has_caption_zone {
                6 + caption_zone_h
            } else {
                0
            };

        let canvas_width = (thumb_width as usize * layout.cols
            + gap as usize * (layout.cols - 1)
            + margin as usize * 2) as u32;
        let canvas_height = (header_height as usize
            + cell_h as usize * layout.rows
            + gap as usize * (layout.rows - 1)
            + margin as usize * 2) as u32;

        let mut canvas = RgbImage::from_pixel(canvas_width, canvas_height, Rgb([248, 248, 250]));

        // 绘制标题
        if !video_name.is_empty() {
            let bg_color1 = Rgb([45, 50, 55]);
            let bg_color2 = Rgb([248, 248, 250]);

            for y in 0..header_height as usize {
                let ratio = y as f32 / header_height as f32;
                let r = (bg_color1[0] as f32 * (1.0 - ratio) + bg_color2[0] as f32 * ratio) as u8;
                let g = (bg_color1[1] as f32 * (1.0 - ratio) + bg_color2[1] as f32 * ratio) as u8;
                let b = (bg_color1[2] as f32 * (1.0 - ratio) + bg_color2[2] as f32 * ratio) as u8;
                for x in 0..canvas_width as usize {
                    canvas.put_pixel(x as u32, y as u32, Rgb([r, g, b]));
                }
            }

            // 标题字号随画布宽度自适应（1240px 约 64px，3000px 约 88px），真实字形居中
            if let Some(font) = FONT.as_ref() {
                let title_px = (canvas_width as f32 * 0.052).clamp(56.0, 88.0);
                let scale = PxScale::from(title_px);
                // 轻阴影 + 白色加粗，横竖都按真实字形外框居中
                Self::draw_text_centered(
                    &mut canvas,
                    font,
                    scale,
                    video_name,
                    2,
                    2,
                    canvas_width as i32,
                    header_height,
                    Rgb([20, 24, 30]),
                    true,
                );
                Self::draw_text_centered(
                    &mut canvas,
                    font,
                    scale,
                    video_name,
                    0,
                    0,
                    canvas_width as i32,
                    header_height,
                    Rgb([255, 255, 255]),
                    true,
                );
            }
        }

        for (idx, frame) in frames.iter().take(layout.cols * layout.rows).enumerate() {
            let col = idx % layout.cols;
            let row = idx / layout.cols;

            let x = margin as u32 + (thumb_width + gap as u32) * col as u32;
            let y = margin as u32 + header_height as u32 + (cell_h + gap as u32) * row as u32;

            if let Ok(img) = frame.open_rgb_rotated() {
                // V1.1.5：FFmpeg 已缩放到 thumb_width，尺寸匹配则零重复缩放；旋转合并于此
                let resized = if img.width() == thumb_width && img.height() == thumb_height {
                    img
                } else {
                    image::imageops::resize(
                        &img,
                        thumb_width,
                        thumb_height,
                        image::imageops::FilterType::Triangle,
                    )
                };

                let corner_radius = 6;
                let mut rounded =
                    RgbImage::from_pixel(thumb_width, thumb_height, Rgb([240, 240, 242]));
                Self::draw_rounded_image(&mut rounded, &resized, corner_radius);

                // V1.2.1：阴影查表 + 行缓冲拷贝（逐字节等价，省去逐像素浮点与 get/put_pixel 开销）
                let tw = thumb_width as usize;
                let th = thumb_height as usize;
                let cw = canvas_width as usize;
                let ch = canvas_height as usize;
                let ox = x as usize;
                let oy = y as usize;
                let lut = &*SHADOW_LUT;
                {
                    let buf = canvas.as_mut();
                    for dy in 0..2_usize {
                        for dx in 0..2_usize {
                            for sy in 0..th {
                                let py = oy + dy + sy;
                                if py >= ch {
                                    break;
                                }
                                let row = py * cw;
                                for sx in 0..tw {
                                    let px = ox + dx + sx;
                                    if px >= cw {
                                        break;
                                    }
                                    let idx = (row + px) * 3;
                                    buf[idx] = lut[buf[idx] as usize];
                                    buf[idx + 1] = lut[buf[idx + 1] as usize];
                                    buf[idx + 2] = lut[buf[idx + 2] as usize];
                                }
                            }
                        }
                    }
                }

                if ox + tw <= cw && oy + th <= ch {
                    let src = rounded.as_raw();
                    let dst = canvas.as_mut();
                    for sy in 0..th {
                        let so = sy * tw * 3;
                        let doff = ((oy + sy) * cw + ox) * 3;
                        dst[doff..doff + tw * 3].copy_from_slice(&src[so..so + tw * 3]);
                    }
                } else {
                    for sy in 0..thumb_height {
                        for sx in 0..thumb_width {
                            let px = x + sx;
                            let py = y + sy;
                            if px < canvas_width && py < canvas_height {
                                let pixel = rounded.get_pixel(sx, sy);
                                canvas.put_pixel(px, py, *pixel);
                            }
                        }
                    }
                }

                // 字幕大意卡片：放在图片下方，圆角浅底 + 深色大字，超长自动折两行，不遮挡画面
                if has_caption_zone {
                    let cap_y = y + thumb_height + 6;
                    Self::draw_rounded_rect(
                        &mut canvas,
                        x,
                        cap_y,
                        thumb_width,
                        caption_zone_h,
                        12,
                        Rgb([240, 243, 247]),
                    );
                    if let Some(caption) =
                        caption_for_time(captions, frame.timestamp, caption_max_chars(thumb_width))
                    {
                        if let Some(font) = FONT.as_ref() {
                            let lines =
                                wrap_caption(&caption, thumb_width as f32 - 36.0, font_px, 2);
                            let total_h = lines.len() as u32 * line_h;
                            let start_y = cap_y + (caption_zone_h - total_h) / 2;
                            for (li, line) in lines.iter().enumerate() {
                                let text_w: f32 = line
                                    .chars()
                                    .map(|c| {
                                        if c.is_ascii() {
                                            font_px * 0.55
                                        } else {
                                            font_px
                                        }
                                    })
                                    .sum();
                                let text_x = x as i32
                                    + ((thumb_width as f32 - text_w) / 2.0).max(8.0) as i32;
                                let text_y = start_y as i32
                                    + li as i32 * line_h as i32
                                    + (line_h as i32 - font_px as i32) / 2
                                    - 2;
                                let cap_scale = PxScale::from(font_px);
                                draw_text_mut(
                                    &mut canvas,
                                    Rgb([20, 26, 36]),
                                    text_x,
                                    text_y,
                                    cap_scale,
                                    font,
                                    line,
                                );
                                draw_text_mut(
                                    &mut canvas,
                                    Rgb([20, 26, 36]),
                                    text_x + 1,
                                    text_y,
                                    cap_scale,
                                    font,
                                    line,
                                );
                            }
                        }
                    }
                }

                if config.show_frame_number || config.show_timestamp {
                    let mut labels = Vec::new();
                    if config.show_frame_number {
                        labels.push(format!("{}", idx + 1));
                    }
                    if config.show_timestamp {
                        let mins = (frame.timestamp / 60.0) as i32;
                        let secs = (frame.timestamp % 60.0) as i32;
                        labels.push(format!("{:02}:{:02}", mins, secs));
                    }
                    let label_text = labels.join("   "); // 用多个空格，加大间距

                    let label_y = y + thumb_height.saturating_sub(86);
                    Self::draw_label(&mut canvas, x + 12, label_y, &label_text);
                }
            }
        }

        canvas.save_with_format(output_path, image::ImageFormat::Jpeg)?;

        Ok(true)
    }

    fn draw_rounded_rect(
        canvas: &mut RgbImage,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        radius: u32,
        color: Rgb<u8>,
    ) {
        let r = radius.min(w / 2).min(h / 2) as i32;
        if r <= 0 {
            return;
        }
        let r_sq = r * r;
        for dy in 0..h {
            for dx in 0..w {
                let in_corner =
                    (dx < r as u32 || dx >= w - r as u32) && (dy < r as u32 || dy >= h - r as u32);
                let draw = if in_corner {
                    let cx = if dx < r as u32 { r } else { w as i32 - r - 1 };
                    let cy = if dy < r as u32 { r } else { h as i32 - r - 1 };
                    let ddx = dx as i32 - cx;
                    let ddy = dy as i32 - cy;
                    ddx * ddx + ddy * ddy <= r_sq
                } else {
                    true
                };
                if draw {
                    let px = x + dx;
                    let py = y + dy;
                    if px < canvas.width() && py < canvas.height() {
                        canvas.put_pixel(px, py, color);
                    }
                }
            }
        }
    }

    fn draw_rounded_image(dst: &mut RgbImage, src: &RgbImage, radius: u32) {
        let w = src.width();
        let h = src.height();
        let r = radius as i32;
        let r_sq = r * r;

        for y in 0..h {
            let y_i = y as i32;
            let h_i = h as i32;
            for x in 0..w {
                let x_i = x as i32;
                let w_i = w as i32;

                // 中心区域（不在任何一个圆角内），直接拷贝
                let in_central_h = x_i >= r && x_i < w_i - r;
                let in_central_v = y_i >= r && y_i < h_i - r;
                if in_central_h || in_central_v {
                    dst.put_pixel(x, y, *src.get_pixel(x, y));
                    continue;
                }

                // 计算到圆角的圆心距离
                let dx_lt = x_i - r;
                let dy_lt = y_i - r;
                let dx_rt = x_i - (w_i - r);
                let dy_rt = y_i - r;
                let dx_lb = x_i - r;
                let dy_lb = y_i - (h_i - r);
                let dx_rb = x_i - (w_i - r);
                let dy_rb = y_i - (h_i - r);

                let mut draw = true;

                if x_i < r && y_i < r {
                    if dx_lt * dx_lt + dy_lt * dy_lt > r_sq {
                        draw = false;
                    }
                } else if x_i >= w_i - r && y_i < r {
                    if dx_rt * dx_rt + dy_rt * dy_rt > r_sq {
                        draw = false;
                    }
                } else if x_i < r && y_i >= h_i - r {
                    if dx_lb * dx_lb + dy_lb * dy_lb > r_sq {
                        draw = false;
                    }
                } else if x_i >= w_i - r && y_i >= h_i - r && dx_rb * dx_rb + dy_rb * dy_rb > r_sq {
                    draw = false;
                }

                if draw {
                    dst.put_pixel(x, y, *src.get_pixel(x, y));
                }
            }
        }
    }

    /// 计算 draw_text_mut 绘制出的真实字形外框（相对传入的 x,y 原点），
    /// 用于替代按字符数估算宽度，保证文字在胶囊里上下左右严格居中
    fn measure_text(font: &FontVec, scale: PxScale, text: &str) -> (f32, f32, f32, f32) {
        let scaled = font.as_scaled(scale);
        let mut pen = 0.0f32;
        let mut last: Option<ab_glyph::GlyphId> = None;
        let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
        let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
        for c in text.chars() {
            let gid = scaled.glyph_id(c);
            if let Some(prev) = last {
                pen += scaled.kern(gid, prev);
            }
            let glyph = gid.with_scale_and_position(scale, ab_glyph::point(pen, scaled.ascent()));
            pen += scaled.h_advance(gid);
            last = Some(gid);
            if let Some(g) = scaled.outline_glyph(glyph) {
                let bb = g.px_bounds();
                min_x = min_x.min(bb.min.x);
                min_y = min_y.min(bb.min.y);
                max_x = max_x.max(bb.max.x);
                max_y = max_y.max(bb.max.y);
            }
        }
        if min_x == f32::INFINITY {
            (0.0, 0.0, pen, scale.y)
        } else {
            (min_x, min_y, max_x, max_y)
        }
    }

    /// 在给定矩形内按真实字形外框水平 + 垂直居中绘制文字
    fn draw_text_centered(
        canvas: &mut RgbImage,
        font: &FontVec,
        scale: PxScale,
        text: &str,
        box_x: i32,
        box_y: i32,
        box_w: i32,
        box_h: i32,
        color: Rgb<u8>,
        bold: bool,
    ) {
        let (min_x, min_y, max_x, max_y) = Self::measure_text(font, scale, text);
        let tw = (max_x - min_x).max(1.0);
        let th = (max_y - min_y).max(1.0);
        let x = box_x + ((box_w as f32 - tw) / 2.0 - min_x).round() as i32;
        let y = box_y + ((box_h as f32 - th) / 2.0 - min_y).round() as i32;
        draw_text_mut(canvas, color, x, y, scale, font, text);
        if bold {
            draw_text_mut(canvas, color, x + 1, y, scale, font, text);
        }
    }

    /// 半透明圆角矩形：与底图混合，做磨砂白胶囊而不生硬遮黑
    fn draw_rounded_rect_alpha(
        canvas: &mut RgbImage,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        radius: u32,
        color: Rgb<u8>,
        alpha: f32,
    ) {
        let r = radius.min(w / 2).min(h / 2) as i32;
        let r_sq = r * r;
        for dy in 0..h {
            let dy_i = dy as i32;
            let h_i = h as i32;
            for dx in 0..w {
                let dx_i = dx as i32;
                let w_i = w as i32;
                let inside = (dx_i >= r && dx_i < w_i - r)
                    || (dy_i >= r && dy_i < h_i - r)
                    || (dx_i < r
                        && dy_i < r
                        && (dx_i - r) * (dx_i - r) + (dy_i - r) * (dy_i - r) <= r_sq)
                    || (dx_i >= w_i - r
                        && dy_i < r
                        && (dx_i - (w_i - r)) * (dx_i - (w_i - r)) + (dy_i - r) * (dy_i - r)
                            <= r_sq)
                    || (dx_i < r
                        && dy_i >= h_i - r
                        && (dx_i - r) * (dx_i - r) + (dy_i - (h_i - r)) * (dy_i - (h_i - r))
                            <= r_sq)
                    || (dx_i >= w_i - r
                        && dy_i >= h_i - r
                        && (dx_i - (w_i - r)) * (dx_i - (w_i - r))
                            + (dy_i - (h_i - r)) * (dy_i - (h_i - r))
                            <= r_sq);
                if !inside {
                    continue;
                }
                let px = x + dx;
                let py = y + dy;
                if px < canvas.width() && py < canvas.height() {
                    let orig = canvas.get_pixel(px, py);
                    canvas.put_pixel(
                        px,
                        py,
                        Rgb([
                            (orig[0] as f32 * (1.0 - alpha) + color[0] as f32 * alpha).round()
                                as u8,
                            (orig[1] as f32 * (1.0 - alpha) + color[1] as f32 * alpha).round()
                                as u8,
                            (orig[2] as f32 * (1.0 - alpha) + color[2] as f32 * alpha).round()
                                as u8,
                        ]),
                    );
                }
            }
        }
    }

    /// 时间戳胶囊：磨砂白底 + 极浅灰描边 + 40px 深墨色加粗字，与浅灰画布/白色字幕卡片同一套配色
    fn draw_label(canvas: &mut RgbImage, x: u32, y: u32, text: &str) {
        let label_px = 40.0f32;
        let label_height = 72u32;
        let scale = PxScale::from(label_px);

        let text_width = FONT
            .as_ref()
            .map(|f| {
                let (min_x, _, max_x, _) = Self::measure_text(f, scale, text);
                (max_x - min_x).max(1.0)
            })
            .unwrap_or(label_px * text.chars().count() as f32);
        let label_width = (text_width + 52.0).ceil() as u32;

        // 1px 浅灰描边 + 90% 不透明白色磨砂底，轻投影让亮画面上也清楚
        Self::draw_rounded_rect_alpha(
            canvas,
            x,
            y + 3,
            label_width,
            label_height,
            36,
            Rgb([40, 45, 55]),
            0.16,
        );
        Self::draw_rounded_rect(
            canvas,
            x,
            y,
            label_width,
            label_height,
            36,
            Rgb([212, 216, 222]),
        );
        Self::draw_rounded_rect_alpha(
            canvas,
            x + 1,
            y + 1,
            label_width.saturating_sub(2),
            label_height.saturating_sub(2),
            35,
            Rgb([255, 255, 255]),
            0.92,
        );

        if let Some(font) = FONT.as_ref() {
            Self::draw_text_centered(
                canvas,
                font,
                scale,
                text,
                x as i32,
                y as i32,
                label_width as i32,
                label_height as i32,
                Rgb([32, 38, 48]),
                true,
            );
        }
    }
}

// ==== 视频处理器模块 ====

#[derive(Debug, Clone)]
pub struct ProcessResult {
    pub video_path: PathBuf,
    pub output_path: PathBuf,
    pub success: bool,
    pub error: Option<String>,
    /// P1 视觉方向校正角度（顺时针，0 表示无需校正，None 表示未启用/判定失败）
    pub orientation_deg: Option<i32>,
}

pub struct VideoProcessor {
    config: AppConfig,
    ffmpeg: FFmpegTool,
    /// 全批共享元信息，消除 prefetch / process_video 的重复 ffprobe
    meta_cache: Arc<Mutex<HashMap<String, VideoInfo>>>,
    /// 批次级方向结论：None=未判定；Some(Some(deg))=判定结果；Some(None)=判定失败/无 API
    batch_orient: Arc<Mutex<Option<Option<i32>>>>,
    /// 常驻 Python ASR worker（FunASR + FSMN VAD），一次加载批量直跑
    asr_worker: Arc<tokio::sync::Mutex<Option<AsrWorker>>>,
    worker_cache: Arc<Mutex<HashMap<String, AsrItem>>>,
}

impl VideoProcessor {
    /// 创建新的 VideoProcessor
    pub fn new(config: AppConfig, ffmpeg: FFmpegTool) -> Self {
        // 自动档(0)按实际生效路数设置，避免 FFmpeg 线程按 1 路分配导致多路抢核
        let effective_parallel = if config.parallel_workers == 0 {
            auto_detect_worker_count_for_files(0).clamp(1, 4)
        } else {
            config.parallel_workers.clamp(1, 4)
        };
        PARALLEL_WORKERS.store(effective_parallel, Ordering::Relaxed);
        Self {
            config,
            ffmpeg,
            meta_cache: Arc::new(Mutex::new(HashMap::new())),
            batch_orient: Arc::new(Mutex::new(None)),
            asr_worker: Arc::new(tokio::sync::Mutex::new(None)),
            worker_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 每批最多一次方向判定：同批来自同一设备/拍摄姿态，抽一条无元数据视频代表整批。
    /// 手机/相机带 rotation 元数据的绝大多数视频根本不会走到这里。
    async fn batch_orientation_deg(&self, sample: &[FrameData]) -> Option<i32> {
        if let Some(deg) = self.config.force_orient_deg {
            return Some(deg);
        }
        if !self.config.auto_orient_vlm {
            return None;
        }
        if let Some(cached) = *self.batch_orient.lock().unwrap_or_else(|e| e.into_inner()) {
            return cached;
        }
        let sample = sample.to_vec();
        let slot = self.batch_orient.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = *guard {
                return cached;
            }
            let deg = detect_orientation_vlm(&sample);
            log::info!(
                "批次方向抽样判定：{}",
                deg.map(|d| format!("{}°", d))
                    .unwrap_or_else(|| "未启用/失败，保持原向".to_string())
            );
            *guard = Some(deg);
            deg
        })
        .await
        .unwrap_or(None)
    }

    async fn video_info_cached(&self, path: &Path) -> Result<VideoInfo> {
        let key = normalize_path_key(path);
        if let Some(info) = self
            .meta_cache
            .lock()
            .ok()
            .and_then(|c| c.get(&key).cloned())
        {
            return Ok(info);
        }
        // V1.1.4：MP4/MOV 直读容器头，零 ffprobe 子进程；其他格式回退 ffprobe
        let info = match mp4_meta::read_video_info_fast(path) {
            Some(i) => i,
            None => self.ffmpeg.get_video_info(path).await?,
        };
        if let Ok(mut c) = self.meta_cache.lock() {
            c.insert(key, info.clone());
        }
        Ok(info)
    }

    /// 是否需要常驻 ASR worker（字幕大字 / 大意文本 / SRT 任一开启）
    pub fn need_asr(&self) -> bool {
        self.config.show_captions || self.config.export_gist_txt || self.config.export_srt
    }

    /// 分片预转写（每片 ≤4 条），由统一调度器逐片调用；
    /// 只走常驻 ASR worker，首张拼图只等本片 ASR，临时 wav 随本片 TempDir 立即清理。
    pub async fn prefetch_asr_chunk(&self, videos: &[PathBuf], on_progress: impl Fn(String)) {
        if !self.need_asr() || videos.is_empty() {
            return;
        }
        // 常驻 worker 只启动一次；启动失败直接跳过字幕，绝不回退 SmartSub
        {
            let mut slot = self.asr_worker.lock().await;
            if slot.is_none() {
                on_progress("启动常驻 ASR worker（仅加载一次）…".into());
                *slot = AsrWorker::start(&on_progress).await;
                if slot.is_none() {
                    on_progress("常驻 ASR worker 启动失败，本批跳过字幕（仅出拼图）".into());
                    return;
                }
            }
        }
        on_progress(format!(
            "预检本片 {} 个视频（元信息全批复用）…",
            videos.len()
        ));
        let mut originals: Vec<PathBuf> = Vec::new();
        let mut inputs: Vec<PathBuf> = Vec::new();
        let mut _temps: Vec<tempfile::TempDir> = Vec::new();
        for v in videos {
            let canon = clean_win_path(std::fs::canonicalize(v).unwrap_or_else(|_| v.clone()));
            let Ok(info) = self.video_info_cached(&canon).await else {
                continue;
            };
            // 无音轨直接跳过，连音频解码都省掉
            if !info.has_audio {
                continue;
            }
            if info.duration > 300.0 {
                if let Ok(dir) = tempdir() {
                    let clip = dir.path().join("clip_16k_mono.wav");
                    let out = hidden_std_cmd(&self.ffmpeg.ffmpeg_path)
                        .args(["-hide_banner", "-loglevel", "error", "-i"])
                        .arg(&canon)
                        .args(["-t", "300", "-vn", "-ac", "1", "-ar", "16000", "-y"])
                        .arg(&clip)
                        .output();
                    if let Ok(o) = out {
                        if o.status.success() && clip.is_file() {
                            originals.push(v.clone());
                            inputs.push(clip);
                            _temps.push(dir);
                            continue;
                        }
                    }
                }
            }
            originals.push(v.clone());
            inputs.push(canon);
        }
        if inputs.is_empty() {
            return;
        }
        // 常驻 Python ASR worker（FunASR + FSMN VAD），一次加载、批量直跑、
        // VAD 裁静音 + 段级时间码，全程内存缓存；失败仅重启 worker 并跳过本片字幕。
        {
            let mut slot = self.asr_worker.lock().await;
            if let Some(worker) = slot.as_mut() {
                if let Ok(dir) = tempdir() {
                    let mut wavs = Vec::new();
                    let mut ok = true;
                    // 音频只抽取一次交给 worker，不再重复跑人声预筛
                    for (i, inp) in inputs.iter().enumerate() {
                        let w = dir.path().join(format!("asr_{:04}.wav", i));
                        let out = hidden_std_cmd(&self.ffmpeg.ffmpeg_path)
                            .args(["-hide_banner", "-loglevel", "error", "-i"])
                            .arg(inp)
                            .args(["-vn", "-ac", "1", "-ar", "16000", "-y"])
                            .arg(&w)
                            .output();
                        if !out.map(|o| o.status.success()).unwrap_or(false) || !w.is_file() {
                            ok = false;
                            break;
                        }
                        wavs.push(w);
                    }
                    if ok {
                        on_progress(format!(
                            "常驻 worker 识别本片 {} 条（VAD 裁静音 + 段级时间码）…",
                            wavs.len()
                        ));
                        let res = worker.transcribe_batch(&wavs).await;
                        match res {
                            Ok(items) if items.len() == originals.len() => {
                                if let Ok(mut cache) = self.worker_cache.lock() {
                                    for (orig, item) in originals.iter().zip(items) {
                                        cache.insert(normalize_path_key(orig), item);
                                    }
                                }
                                on_progress("常驻 ASR worker 本片完成，字幕已在内存缓存".into());
                                // dir 在此 drop，临时 wav 立即清理
                                return;
                            }
                            Ok(_) => {
                                let msg = "ASR worker 返回条数不匹配".to_string();
                                log::warn!("{}，重启 worker 后跳过本片字幕", msg);
                                on_progress(format!("{}，重启 worker 后跳过本片字幕", msg));
                                worker.kill();
                                *slot = None;
                            }
                            Err(e) => {
                                let tail = worker.stderr_tail().await;
                                let msg = format!(
                                    "ASR worker 本片失败: {}{}",
                                    e,
                                    if tail.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" ({})", tail)
                                    }
                                );
                                log::warn!("{}，重启 worker 后跳过本片字幕", msg);
                                on_progress(format!("{}，重启 worker 后跳过本片字幕", msg));
                                // 超时/管道错位后必须终止并重建 worker，否则后续请求会永久错位
                                worker.kill();
                                *slot = None;
                            }
                        }
                    } else {
                        on_progress("抽取 ASR 音频失败，本片跳过字幕（仅出拼图）".into());
                    }
                }
            }
        }
        // 主流程 100% 走常驻 ASR worker，绝不回退 SmartSub：
        // worker 不可用时明确放弃本片字幕、立刻出纯拼图，不让外部软件拖死整批。
        on_progress("常驻 ASR worker 不可用，本片跳过字幕（仅出拼图）".into());
    }

    /// 处理单个视频
    #[allow(unused_assignments)]
    pub async fn process_video(
        &self,
        video_path: &Path,
        output_dir: &Path,
    ) -> Result<ProcessResult> {
        let canonical = match std::fs::canonicalize(video_path).map(clean_win_path) {
            Ok(p) => p,
            Err(_) => {
                return Ok(ProcessResult {
                    video_path: video_path.to_path_buf(),
                    output_path: PathBuf::new(),
                    success: false,
                    error: Some(format!("文件不存在: {}", video_path.display())),
                    orientation_deg: None,
                });
            }
        };
        if !canonical.exists() {
            return Ok(ProcessResult {
                video_path: video_path.to_path_buf(),
                output_path: PathBuf::new(),
                success: false,
                error: Some(format!("文件不存在: {}", video_path.display())),
                orientation_deg: None,
            });
        }
        fs::create_dir_all(output_dir)
            .with_context(|| format!("无法创建输出目录: {}", output_dir.display()))?;

        let perf = std::env::var("STORYBOARD_PERF").is_ok();
        let file_name = video_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut tp = Instant::now();
        macro_rules! perf_mark {
            ($label:expr) => {
                if perf {
                    eprintln!(
                        "[perf] {} {} {:.3}s",
                        file_name,
                        $label,
                        tp.elapsed().as_secs_f64()
                    );
                    tp = Instant::now();
                }
            };
        }

        let video_info = self.video_info_cached(&canonical).await?;
        perf_mark!("meta");
        log::info!(
            "视频信息: {} ({}s, {}x{}, rotation={}, audio={})",
            canonical.to_string_lossy(),
            video_info.duration,
            video_info.width,
            video_info.height,
            video_info.rotation,
            video_info.has_audio
        );

        let temp_dir = tempdir()?;
        // P0：取消 960p 代理转码（实测代理全片解码+编码比直接单遍抽帧更慢），
        // 改为对原片一次解码直接抽完所有帧，1 次进程替代原先 25+ 次启动。
        let frames = self
            .ffmpeg
            .extract_frames_single_pass(
                &canonical,
                &self.config.capture_mode,
                video_info.duration,
                self.config.max_frames_per_collage,
                self.config.interval_seconds,
                self.config.max_decode_seconds,
                self.config.thumb_width,
                temp_dir.path(),
                self.config.fast_preview,
            )
            .await?;
        log::info!("单遍解码提取 {} 帧", frames.len());
        perf_mark!("decode");

        // P1：仅对「无旋转元数据」的视频做批次级抽样判定（每批 ≤1 次视觉调用，零额外 FFmpeg 启动）
        let mut frames = frames;
        let orientation_deg = if video_info.rotation == 0
            && (self.config.auto_orient_vlm || self.config.force_orient_deg.is_some())
        {
            self.batch_orientation_deg(&frames).await
        } else {
            None
        };
        if let Some(deg) = orientation_deg {
            if deg != 0 {
                rotate_frames(&mut frames, deg);
                log::info!("视觉方向判定：顺时针旋转 {}° 后排版", deg);
            }
        }

        perf_mark!("orient");
        if frames.is_empty() {
            return Ok(ProcessResult {
                video_path: video_path.to_path_buf(),
                output_path: PathBuf::new(),
                success: false,
                error: Some("未能提取任何帧".to_string()),
                orientation_deg: None,
            });
        }

        let mut unique_frames = Vec::new();
        if self.config.deduplicate {
            let mut last_hash: Option<String> = None;
            for frame in frames.into_iter() {
                // V1.1.6 T7：优先复用已解码 RGB，零重复 JPEG 解码；直接 move 帧，零字节复制
                let hash = frame
                    .rgb_ref()
                    .and_then(ImageProcessor::calculate_dhash)
                    .or_else(|| {
                        frame
                            .open_rgb()
                            .ok()
                            .and_then(|img| ImageProcessor::calculate_dhash(&img))
                    });
                if let Some(hash) = hash {
                    let dist = last_hash
                        .as_ref()
                        .map(|h| ImageProcessor::hamming_distance(h, &hash))
                        .unwrap_or(usize::MAX);
                    if last_hash.is_none() || dist >= self.config.similarity_threshold as usize {
                        unique_frames.push(FrameData {
                            dhash: Some(hash.clone()),
                            ..frame
                        });
                        last_hash = Some(hash);
                    }
                }
            }
        } else {
            unique_frames = frames;
        }

        if unique_frames.is_empty() {
            return Ok(ProcessResult {
                video_path: video_path.to_path_buf(),
                output_path: PathBuf::new(),
                success: false,
                error: Some("去重后无剩余帧".to_string()),
                orientation_deg: None,
            });
        }

        log::info!("去重后剩余 {} 帧", unique_frames.len());
        perf_mark!("dedup");

        let layout =
            ImageProcessor::calculate_layout(unique_frames.len(), &self.config.density_mode);

        // 字幕大意：优先命中批量预转写缓存，否则单文件按所选引擎转写
        // 仅当画面印字或勾选了可选输出时才跑 ASR
        let need_asr =
            self.config.show_captions || self.config.export_gist_txt || self.config.export_srt;
        let mut srt_raw: Option<String> = None;
        // V1.1.5：优先命中常驻 ASR worker 内存缓存（段级时间码，零 SRT 中间文件）
        let worker_captions: Option<(Vec<Caption>, String)> = if need_asr {
            self.worker_cache
                .lock()
                .ok()
                .and_then(|c| c.get(&normalize_path_key(&canonical)).cloned())
                .map(|item| {
                    let raw = item.to_srt();
                    let cs: Vec<Caption> = item
                        .segments
                        .iter()
                        .map(|s| Caption {
                            start: s.start_ms as f64 / 1000.0,
                            end: s.end_ms as f64 / 1000.0,
                            text: s.text.clone(),
                        })
                        .collect();
                    (split_long_captions(&cs, 5.0), raw)
                })
        } else {
            None
        };
        let captions: Vec<Caption> = if let Some((c, raw)) = worker_captions {
            srt_raw = Some(raw);
            c
        } else {
            // 主流程只认常驻 worker 缓存；未命中直接跳过字幕，绝不调用 SmartSub
            if need_asr {
                log::info!(
                    "本片无 ASR 缓存，跳过字幕（抽帧照常）: {}",
                    canonical.display()
                );
            }
            Vec::new()
        };

        let video_stem = video_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        let safe_stem = Self::safe_filename(video_stem);
        let output_filename = format!("{}_连环画摘要.jpg", safe_stem);
        let output_path = output_dir.join(output_filename);

        let success = ImageProcessor::create_collage(
            &unique_frames,
            &output_path,
            video_stem,
            &self.config,
            layout,
            &captions,
        )?;
        perf_mark!("collage");

        if success {
            log::info!("已保存: {}", output_path.to_string_lossy());
            // 可选输出：默认均不写，勾选才生成
            if self.config.export_srt {
                if let Some(raw) = srt_raw.as_ref() {
                    let srt_path = output_dir.join(format!("{}.zh.srt", safe_stem));
                    if let Err(e) = fs::write(&srt_path, raw) {
                        log::warn!("SRT 输出失败: {}", e);
                    } else {
                        log::info!("已保存: {}", srt_path.to_string_lossy());
                    }
                }
            }
            if self.config.export_gist_txt && !captions.is_empty() {
                let gist = gist_text_for_frames(
                    &unique_frames,
                    &captions,
                    caption_max_chars(self.config.thumb_width),
                );
                if !gist.is_empty() {
                    let gist_path = output_dir.join(format!("{}_大意.txt", safe_stem));
                    if let Err(e) = fs::write(&gist_path, gist) {
                        log::warn!("大意文本输出失败: {}", e);
                    } else {
                        log::info!("已保存: {}", gist_path.to_string_lossy());
                    }
                }
            }
        }

        perf_mark!("done");
        Ok(ProcessResult {
            video_path: video_path.to_path_buf(),
            output_path: if success { output_path } else { PathBuf::new() },
            success,
            error: if success {
                None
            } else {
                Some("创建拼图失败".to_string())
            },
            orientation_deg,
        })
    }

    fn safe_filename(name: &str) -> String {
        let unsafe_chars = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
        let mut safe = String::new();
        for c in name.chars() {
            if unsafe_chars.contains(&c) {
                safe.push('_');
            } else {
                safe.push(c);
            }
        }

        if safe.len() > 100 {
            safe = safe.chars().take(100).collect();
        }

        safe.trim().to_string()
    }
}

// ==== 硬件加速 & 线程检测 ====

/// 检测系统逻辑 CPU 核心数
pub fn detect_cpu_cores() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

/// 自动计算安全的并行 worker 数（用于批量处理视频）
/// 8GB 统一内存：常驻 ASR + 多路解码容易触 Swap，上限 2 路；12GB→3 路；16GB+→4 路。
pub fn auto_detect_worker_count() -> usize {
    auto_detect_worker_count_for_files(0)
}

/// V1.2.1：自动并行档按批次规模收敛。
/// 实测 8 核 4 路仅比 2 路快 5%，但单条解码慢 2.8×；
/// 因此 ≤20 条固定 2 路（响应更快、内存更稳），>20 条才按内存上限放开。
pub fn auto_detect_worker_count_for_files(file_count: usize) -> usize {
    let cores = detect_cpu_cores();
    if cores <= 2 {
        return 1;
    }
    let max = match physical_memory_gb() {
        0 => 8,
        gb if gb >= 16 => 4,
        gb if gb >= 12 => 3,
        _ => 2,
    };
    let workers = if file_count > 20 {
        (cores - 1).clamp(2, 4)
    } else {
        2
    };
    workers.clamp(1, max)
}

/// 获取 FFmpeg 推荐的线程数（用于 ffmpeg -threads 参数）
/// 规则：每个 FFmpeg 进程分配的线程数 = 总核心数 / 并行 worker 数
pub fn get_ffmpeg_threads(worker_count: usize) -> usize {
    let cores = detect_cpu_cores();
    if worker_count == 0 {
        return cores.max(1);
    }
    (cores / worker_count).max(1)
}

/// 硬件加速编码器
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HardwareAccel {
    Auto,         // 自动选择
    None,         // 软件编码
    VideoToolbox, // macOS
    Nvenc,        // NVIDIA
    Qsv,          // Intel Quick Sync
    Amf,          // AMD
}

impl HardwareAccel {
    /// 获取当前平台的默认硬件加速
    pub fn platform_default() -> Self {
        #[cfg(target_os = "macos")]
        {
            HardwareAccel::VideoToolbox
        }
        #[cfg(target_os = "windows")]
        {
            HardwareAccel::Nvenc
        }
        #[cfg(target_os = "linux")]
        {
            HardwareAccel::Nvenc
        }
    }

    /// 获取 ffmpeg -encoders 名称
    pub fn ffmpeg_encoder(&self, codec: &str) -> String {
        match self {
            HardwareAccel::None => codec.to_string(),
            #[cfg(target_os = "macos")]
            HardwareAccel::VideoToolbox => match codec {
                "h264" => "h264_videotoolbox".to_string(),
                "hevc" | "h265" => "hevc_videotoolbox".to_string(),
                _ => codec.to_string(),
            },
            #[cfg(not(target_os = "macos"))]
            HardwareAccel::VideoToolbox => codec.to_string(),
            HardwareAccel::Nvenc => match codec {
                "h264" => "h264_nvenc".to_string(),
                "hevc" | "h265" => "hevc_nvenc".to_string(),
                _ => codec.to_string(),
            },
            HardwareAccel::Qsv => match codec {
                "h264" => "h264_qsv".to_string(),
                "hevc" | "h265" => "hevc_qsv".to_string(),
                _ => codec.to_string(),
            },
            HardwareAccel::Amf => match codec {
                "h264" => "h264_amf".to_string(),
                "hevc" | "h265" => "hevc_amf".to_string(),
                _ => codec.to_string(),
            },
            HardwareAccel::Auto => codec.to_string(),
        }
    }
}

#[cfg(test)]
mod caption_tests {
    use super::*;

    #[test]
    fn wrap_caption_two_lines_and_ellipsis() {
        let lines = wrap_caption(
            "昨天富士最新发布的XT六幺样已经到店了欢迎来看",
            500.0,
            54.0,
            2,
        );
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| !l.is_empty()));
        assert!(lines[1].ends_with('…'));
    }

    #[test]
    fn optional_exports_default_off() {
        let cfg = AppConfig::default();
        assert!(!cfg.show_captions, "默认纯拼图快通道，字幕按需开启");
        assert!(!cfg.export_gist_txt);
        assert!(!cfg.export_srt);
    }

    #[test]
    fn split_jpeg_frames_finds_both_frames() {
        let mut data = vec![0xFF, 0xD8, 1, 2, 3, 0xFF, 0xD9];
        data.extend_from_slice(&[0xFF, 0xD8, 4, 5, 0xFF, 0xD9]);
        let frames = split_jpeg_frames(&data);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], vec![0xFF, 0xD8, 1, 2, 3, 0xFF, 0xD9]);
        assert_eq!(frames[1], vec![0xFF, 0xD8, 4, 5, 0xFF, 0xD9]);
    }

    #[test]
    fn asr_item_to_srt_uses_ms_timestamps() {
        let item = AsrItem {
            text: "你好".into(),
            segments: vec![asr_worker::AsrSegment {
                start_ms: 1250,
                end_ms: 2500,
                text: "你好".into(),
            }],
        };
        let srt = item.to_srt();
        assert!(srt.contains("00:00:01,250 --> 00:00:02,500"), "{}", srt);
        assert!(srt.contains("你好"));
    }

    #[test]
    fn jpeg_split_handles_empty_input() {
        assert!(split_jpeg_frames(&[]).is_empty());
        assert!(split_jpeg_frames(&[0xFF, 0xD8, 0x00]).is_empty());
    }
}

#[cfg(test)]
mod mp4_meta_tests {
    use super::*;

    #[test]
    fn parse_minimal_mp4_header_without_ffprobe() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("minimal.mp4");
        let mut data = Vec::new();
        // ftyp
        data.extend_from_slice(&16u32.to_be_bytes());
        data.extend_from_slice(b"ftypisom");
        data.extend_from_slice(&0u32.to_be_bytes());
        // mvhd (version 0, timescale=1000, duration=5000 -> 5s)
        let mut mvhd = Vec::new();
        mvhd.push(0u8);
        mvhd.extend_from_slice(&[0, 0, 0]);
        mvhd.extend_from_slice(&0u32.to_be_bytes());
        mvhd.extend_from_slice(&0u32.to_be_bytes());
        mvhd.extend_from_slice(&1000u32.to_be_bytes());
        mvhd.extend_from_slice(&5000u32.to_be_bytes());
        let mut moov = Vec::new();
        moov.extend_from_slice(&((8 + mvhd.len()) as u32).to_be_bytes());
        moov.extend_from_slice(b"mvhd");
        moov.extend_from_slice(&mvhd);
        let mut file = Vec::new();
        file.extend_from_slice(&((8 + moov.len()) as u32).to_be_bytes());
        file.extend_from_slice(b"moov");
        file.extend_from_slice(&moov);
        // free box 补足 >128 字节，模拟真实文件头
        file.extend_from_slice(&100u32.to_be_bytes());
        file.extend_from_slice(b"free");
        file.extend(vec![0u8; 92]);
        fs::write(&path, &file).unwrap();
        let info = mp4_meta::read_video_info_fast(&path).expect("应解析出元信息");
        assert!(
            (info.duration - 5.0).abs() < 0.01,
            "duration={}",
            info.duration
        );
        assert!(!info.has_audio);
    }
}

/// V1.1.6 T3/T9：GUI 与 CLI 共用的统一批量调度器。
/// 先按 ≤16 条分片做 ASR 预转写，再立即抽帧拼图（片内 wav 随片清理），
/// 使首张拼图不必等待整批转写，且超时只损失当前分片。
pub async fn run_batch<FProgress, FStart, FDone, FCancel>(
    processor: &Arc<VideoProcessor>,
    items: &[(usize, PathBuf)],
    out_dir: &Path,
    workers: usize,
    on_progress: FProgress,
    on_item_start: FStart,
    mut on_item_done: FDone,
    cancel: FCancel,
) where
    FProgress: Fn(String),
    FStart: Fn(usize),
    FDone: FnMut(usize, ProcessResult),
    FCancel: Fn() -> bool,
{
    let workers = workers.max(1);
    let need_asr = processor.need_asr();
    // ASR 分片从 ≤16 降到 ≤4，让首批 4 条识别完就立刻出图，进度不再长时间停在 0
    let chunk_size = if need_asr {
        (workers * 2).clamp(2, 4)
    } else {
        usize::MAX
    };
    for (chunk_idx, chunk) in items.chunks(chunk_size).enumerate() {
        if cancel() {
            break;
        }
        if need_asr {
            on_progress(format!(
                "ASR 分片 {}/{}（{} 条）",
                chunk_idx + 1,
                items.len().div_ceil(chunk_size),
                chunk.len()
            ));
            let paths: Vec<PathBuf> = chunk.iter().map(|(_, p)| p.clone()).collect();
            processor.prefetch_asr_chunk(&paths, &on_progress).await;
        }
        if cancel() {
            break;
        }
        let batch_size = workers * 2;
        for (batch_idx, batch) in chunk.chunks(batch_size).enumerate() {
            if cancel() {
                break;
            }
            on_progress(format!(
                "批次 {}/{}（{} 个视频，并行 {} 路）",
                batch_idx + 1,
                chunk.len().div_ceil(batch_size),
                batch.len(),
                workers
            ));
            let mut join_set = tokio::task::JoinSet::new();
            let mut cursor = 0;
            loop {
                while cursor < batch.len() && join_set.len() < workers && !cancel() {
                    let (idx, video) = batch[cursor].clone();
                    let proc = processor.clone();
                    let out = out_dir.to_path_buf();
                    on_item_start(idx);
                    join_set.spawn(async move {
                        let result = proc.process_video(&video, &out).await.unwrap_or_else(|e| {
                            ProcessResult {
                                video_path: video.clone(),
                                output_path: PathBuf::new(),
                                success: false,
                                error: Some(e.to_string()),
                                orientation_deg: None,
                            }
                        });
                        (idx, result)
                    });
                    cursor += 1;
                }
                let Some(joined) = join_set.join_next().await else {
                    break;
                };
                if let Ok((idx, result)) = joined {
                    on_item_done(idx, result);
                }
            }
            tokio::task::yield_now().await;
        }
    }
}

/// 从 FFmpeg image2pipe stdout 按 JPEG SOI/EOI 边界切出独立帧（零磁盘落盘）。
fn split_jpeg_frames(data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut i = 0;
    while i + 1 < data.len() {
        if data[i] == 0xFF && data[i + 1] == 0xD8 {
            if start.is_none() {
                start = Some(i);
            }
            i += 2;
        } else if data[i] == 0xFF && data[i + 1] == 0xD9 {
            if let Some(s) = start.take() {
                out.push(data[s..i + 2].to_vec());
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    out
}
