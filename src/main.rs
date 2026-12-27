#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Result;
use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui;
use std::collections::{BTreeSet, HashMap, VecDeque};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use video_storyboard_rs::asr_worker::{asr_backend_summary, asr_diagnostics};
use video_storyboard_rs::*;
use walkdir::WalkDir;

#[derive(Debug, Clone)]
enum AppEvent {
    ProcessingStarted(usize, usize),
    ProcessingItemStarted(usize),
    ProcessingProgress(usize, bool, Option<String>, Option<PathBuf>),
    JobFinished(usize, PathBuf, usize, usize),
    ProcessingFinished(usize, usize, Option<PathBuf>),
    ClearFiles,
    TranscribeStarted,
    TranscribeProgress(String),
    TranscribeFinished,
}

/// V1.2.2：每个添加的视频文件夹是一条队列任务，排队顺序执行
#[derive(Debug, Clone)]
struct QueueJob {
    root: PathBuf,
    indices: Vec<usize>,
    out_override: Option<PathBuf>,
    state: String,
    ok: usize,
    fail: usize,
}

/// 队列任务的输出目录：统一输出 > 单项自定义 > 默认同级 `<原文件夹名>视频摘要`
type QueueBatch = (usize, PathBuf, Vec<(usize, PathBuf)>, PathBuf);

#[derive(Debug, Clone)]
struct FileItem {
    path: PathBuf,
    processed: bool,
    success: bool,
    error: Option<String>,
    output_path: Option<PathBuf>,
    elapsed_sec: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Default)]
enum TranscribeMode {
    #[default]
    Article,
    Subtitle,
    Both,
}

impl TranscribeMode {
    fn label(&self) -> &str {
        match self {
            Self::Article => "带标点文章 (默认)",
            Self::Subtitle => "SRT 字幕文件",
            Self::Both => "文章 + 字幕",
        }
    }
}

struct AppStats {
    total: usize,
    success: usize,
    failed: usize,
}

struct VideoStoryboardApp {
    config: AppConfig,
    files: VecDeque<FileItem>,
    queue: Vec<QueueJob>,
    unified_output: bool,
    processing: bool,
    processed_count: usize,
    success_count: usize,
    failed_count: usize,
    active_items: BTreeSet<usize>,
    settings_open: bool,
    files_open: bool,
    log_open: bool,
    log_follow: bool,
    processing_started_at: Option<Instant>,
    item_started_at: HashMap<usize, Instant>,
    stats: Arc<Mutex<AppStats>>,
    is_running: Arc<Mutex<bool>>,
    cancel_flag: Arc<AtomicBool>,
    runtime: tokio::runtime::Runtime,
    tx: Sender<AppEvent>,
    rx: Receiver<AppEvent>,
    log_messages: VecDeque<String>,
    ffmpeg_tool: Option<FFmpegTool>,
    last_output_dir: Option<PathBuf>,
    transcribing: bool,
    transcribe_mode: TranscribeMode,
    startup_checked: bool,
    // 隐藏高级设置（连点右上角「星TAP实验室」3 次打开）
    asr_advanced: video_storyboard_rs::asr_config::AsrConfig,
    asr_advanced_open: bool,
    brand_clicks: u8,
    brand_last_click: Option<Instant>,
    asr_diag_text: String,
    asr_save_msg: String,
    // V1.2.1 精选归集：缩略图→原视频映射 + 面板状态
    source_map: select::SourceMap,
    select_open: bool,
    select_dest: Option<PathBuf>,
    select_confirm: bool,
    select_result: String,
}

/// macOS 原生文件选择对话框（osascript，避免 rfd 在部分 Mac 环境下静默不弹窗）
#[cfg(target_os = "macos")]
fn pick_paths_dialog(kind: &str) -> Option<Vec<PathBuf>> {
    let script = match kind {
        "folder" => "set chosen to choose folder with prompt \"选择视频文件夹\"\nreturn POSIX path of chosen",
        "output" => "set chosen to choose folder with prompt \"选择输出目录\"\nreturn POSIX path of chosen",
        "dir" => "set chosen to choose folder with prompt \"选择目录\"\nreturn POSIX path of chosen",
        "anyfile" | "node" | "vad" => "set chosen to choose file with prompt \"选择文件\"\nreturn POSIX path of chosen",
        _ => "set chosen to choose file with prompt \"选择视频文件\" multiple selections allowed true\nset out to \"\"\nrepeat with f in chosen\n    set out to out & (POSIX path of f) & linefeed\nend repeat\nreturn out",
    };
    let out = std::process::Command::new("osascript")
        .args(["-e", script])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let paths: Vec<PathBuf> = text
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect();
    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}

#[cfg(not(target_os = "macos"))]
fn pick_paths_dialog(kind: &str) -> Option<Vec<PathBuf>> {
    match kind {
        "folder" | "output" | "dir" => rfd::FileDialog::new().pick_folder().map(|p| vec![p]),
        "anyfile" | "node" | "vad" => rfd::FileDialog::new().pick_file().map(|p| vec![p]),
        _ => rfd::FileDialog::new()
            .add_filter(
                "视频",
                &["mp4", "mkv", "mov", "avi", "wmv", "flv", "webm", "ts"],
            )
            .pick_files(),
    }
}

fn open_in_system(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        let _ = std::fs::create_dir_all(path);
    }
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("open").arg(path).status()?;
        if status.success() {
            return Ok(());
        }
        Err(std::io::Error::other("open 命令返回失败"))
    }
    #[cfg(target_os = "windows")]
    {
        // 用 SYSTEMROOT 下的绝对路径，不依赖 GUI 进程的 PATH；
        // 文件用 /select, 定位到所在文件夹并选中，目录已打开时 Explorer 自动复用窗口不重复弹。
        let mut exe = std::env::var_os("SYSTEMROOT")
            .map(|r| PathBuf::from(r).join("explorer.exe"))
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\explorer.exe"));
        if !exe.is_file() {
            exe = PathBuf::from("explorer.exe");
        }
        let mut cmd = std::process::Command::new(exe);
        if path.is_dir() {
            cmd.arg(path);
        } else {
            cmd.arg("/select,").arg(path);
        }
        cmd.spawn().map(|_| ()).map_err(std::io::Error::other)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        opener::open(path).map_err(std::io::Error::other)
    }
}

fn fmt_duration(sec: f64) -> String {
    let s = sec.max(0.0).round() as u64;
    let m = s / 60;
    let r = s % 60;
    if m > 0 {
        format!("{}分{:02}秒", m, r)
    } else {
        format!("{}秒", r)
    }
}

impl VideoStoryboardApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (tx, rx) = unbounded();

        let mut visuals = egui::Visuals::light();
        let accent = egui::Color32::from_rgb(72, 126, 164);
        let page_bg = egui::Color32::from_rgb(237, 240, 243);
        let scroll_bg = egui::Color32::from_rgb(210, 215, 220);
        let scroll_handle = egui::Color32::from_rgb(175, 182, 190);

        visuals.panel_fill = page_bg;
        visuals.window_rounding = 6.0.into();
        visuals.widgets.noninteractive.bg_fill = egui::Color32::WHITE;
        visuals.widgets.noninteractive.rounding = 6.0.into();
        visuals.widgets.inactive.bg_fill = accent.linear_multiply(0.15);
        visuals.widgets.inactive.rounding = 6.0.into();
        visuals.widgets.hovered.bg_fill = accent.linear_multiply(0.3);
        visuals.widgets.active.bg_fill = accent;
        visuals.selection.bg_fill = accent.linear_multiply(0.3);
        visuals.extreme_bg_color = scroll_bg;
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, scroll_handle);

        cc.egui_ctx.set_visuals(visuals);

        // 优先加载随 App 内置的思源黑体 TTF（不依赖系统 PingFang.ttc 路径）
        let mut font_paths = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                font_paths.push(dir.join("../Resources/SourceHanSansSC-Regular.ttf"));
                font_paths.push(dir.join("SourceHanSansSC-Regular.ttf"));
            }
        }
        font_paths.push(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("res/SourceHanSansSC-Regular.ttf"),
        );
        // 不用系统 msyh.ttc / PingFangUI.ttc：ab_glyph 对 TTC 支持不稳定，
        // 统一以内嵌思源黑体 TTF 兜底，保证 Windows/Mac 中文与时间戳文字必现。
        font_paths.push("C:\\Windows\\Fonts\\simhei.ttf".into());

        let font_bytes = font_paths
            .iter()
            .find_map(|p| std::fs::read(p).ok())
            .unwrap_or_else(|| include_bytes!("../res/SourceHanSansSC-Regular.ttf").to_vec());

        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "chinese_font".to_owned(),
            egui::FontData::from_owned(font_bytes),
        );
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.insert(0, "chinese_font".to_owned());
        }
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
            family.push("chinese_font".to_owned());
        }
        cc.egui_ctx.set_fonts(fonts);

        let config = load_config().unwrap_or_default();
        let ffmpeg_tool = FFmpegTool::new().ok();
        let asr_advanced = video_storyboard_rs::asr_config::load_and_apply();

        Self {
            config,
            files: VecDeque::new(),
            processing: false,
            processed_count: 0,
            success_count: 0,
            failed_count: 0,
            active_items: BTreeSet::new(),
            settings_open: true,
            files_open: true,
            log_open: false,
            log_follow: true,
            processing_started_at: None,
            item_started_at: HashMap::new(),
            stats: Arc::new(Mutex::new(AppStats {
                total: 0,
                success: 0,
                failed: 0,
            })),
            is_running: Arc::new(Mutex::new(false)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(auto_detect_worker_count().max(2))
                .enable_all()
                .build()
                .unwrap(),
            tx,
            rx,
            log_messages: VecDeque::with_capacity(100),
            queue: Vec::new(),
            unified_output: false,
            ffmpeg_tool,
            last_output_dir: None,
            transcribing: false,
            transcribe_mode: TranscribeMode::default(),
            startup_checked: false,
            asr_advanced,
            asr_advanced_open: false,
            brand_clicks: 0,
            brand_last_click: None,
            asr_diag_text: String::new(), // 延迟到打开隐藏设置时才计算，避免启动阶段探测 Python
            asr_save_msg: String::new(),
            source_map: select::SourceMap::default(),
            select_open: false,
            select_dest: None,
            select_confirm: false,
            select_result: String::new(),
        }
    }

    /// 隐藏高级设置：手动指定 ASR 运行时路径（保存后 GUI/CLI/MCP 共用）
    fn render_asr_advanced(&mut self, ctx: &egui::Context) {
        if !self.asr_advanced_open {
            return;
        }
        let mut open = self.asr_advanced_open;
        egui::Window::new("ASR 运行时 · 高级设置（手动指定）")
            .open(&mut open)
            .default_width(620.0)
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label(
                    "自动发现失败时才需填写；留空=自动。保存后对 GUI / 命令行 / MCP 同时生效。",
                );
                ui.add_space(4.0);

                let row = |ui: &mut egui::Ui,
                           field: &mut Option<String>,
                           label: &str,
                           kind: &str| {
                    ui.horizontal(|ui| {
                        ui.label(format!("{:14}", label));
                        let mut val = field.clone().unwrap_or_default();
                        if ui
                            .add(egui::TextEdit::singleline(&mut val).desired_width(360.0))
                            .changed()
                        {
                            *field = if val.trim().is_empty() {
                                None
                            } else {
                                Some(val)
                            };
                        }
                        if ui.small_button("浏览").clicked() {
                            if let Some(p) =
                                pick_paths_dialog(kind).and_then(|v| v.into_iter().next())
                            {
                                *field = Some(p.display().to_string());
                            }
                        }
                    });
                };
                row(ui, &mut self.asr_advanced.node, "node 运行时", "node");
                row(
                    ui,
                    &mut self.asr_advanced.sherpa_lib_dir,
                    "sherpa native",
                    "dir",
                );
                row(
                    ui,
                    &mut self.asr_advanced.asr_model,
                    "中文模型目录",
                    "dir",
                );
                row(ui, &mut self.asr_advanced.vad_model, "VAD 模型文件", "vad");
                row(
                    ui,
                    &mut self.asr_advanced.python,
                    "Python (可选)",
                    "anyfile",
                );
                ui.horizontal(|ui| {
                    ui.label(format!("{:14}", "ASR 后端"));
                    let mut backend = self.asr_advanced.backend.clone().unwrap_or_else(|| "auto".into());
                    egui::ComboBox::from_id_source("asr_backend")
                        .selected_text(backend.as_str())
                        .show_ui(ui, |ui| {
                            for opt in ["auto", "sensevoice-int8", "paraformer", "sensevoice"] {
                                ui.selectable_value(&mut backend, opt.to_string(), opt);
                            }
                        });
                    self.asr_advanced.backend = Some(backend);
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("保存并应用").clicked() {
                        self.asr_advanced.apply();
                        match self.asr_advanced.save() {
                            Ok(p) => {
                                self.asr_save_msg = format!("已保存: {}", p.display());
                                self.log(&format!("ASR 手工配置已保存: {}", p.display()));
                            }
                            Err(e) => self.asr_save_msg = format!("保存失败: {}", e),
                        }
                        self.asr_diag_text = asr_diagnostics();
                    }
                    if ui.button("清空恢复自动").clicked() {
                        self.asr_advanced = video_storyboard_rs::asr_config::AsrConfig::default();
                        video_storyboard_rs::asr_config::AsrConfig::clear_env();
                        let _ = self.asr_advanced.save();
                        self.asr_save_msg = "已清空，恢复自动发现".to_string();
                        self.asr_diag_text = asr_diagnostics();
                    }
                    if ui.button("关闭").clicked() {
                        self.asr_advanced_open = false;
                    }
                });
                if !self.asr_save_msg.is_empty() {
                    ui.label(
                        egui::RichText::new(self.asr_save_msg.clone())
                            .size(10.5)
                            .color(egui::Color32::from_rgb(45, 110, 70)),
                    );
                }
                ui.add_space(6.0);
                ui.label(egui::RichText::new("当前检测结果").strong().size(11.0));
                let mut diag = self.asr_diag_text.clone();
                ui.add(
                    egui::TextEdit::multiline(&mut diag)
                        .desired_rows(4)
                        .desired_width(f32::INFINITY)
                        .interactive(false),
                );
                ui.label(
                    egui::RichText::new("提示：Silero VAD 硬门控已启用（无语音不识别）；sherpa native 选 darwin-arm64 文件夹；中文模型目录含 model.int8.onnx 与 tokens.txt。")
                        .size(10.0),
                );
            });
        self.asr_advanced_open = open;
    }

    fn log(&mut self, msg: &str) {
        println!("LOG: {}", msg);
        self.log_messages.push_back(msg.to_string());
        if self.log_messages.len() > 100 {
            self.log_messages.pop_front();
        }
    }

    /// V1.2.2：输出目录优先级 = 勾选「统一输出」 > 单项自定义 > 默认同级 `<原文件夹名>视频摘要`
    fn job_out_dir(&self, job: &QueueJob) -> PathBuf {
        if self.unified_output {
            if let Some(ref d) = self.config.output_folder {
                return d.clone();
            }
        }
        job.out_override
            .clone()
            .unwrap_or_else(|| default_output_dir_for(&job.root))
    }

    /// V1.2.2：添加文件夹 = 入队一条任务；递归子目录 + 路径/内容双重去重
    fn add_paths(&mut self, paths: Vec<PathBuf>) {
        self.log(&format!("收到 {} 个路径", paths.len()));
        let mut seen_path: BTreeSet<PathBuf> = self.files.iter().map(|f| f.path.clone()).collect();
        let mut dedup = DedupIndex::from_paths(self.files.iter().map(|f| f.path.clone()));
        let mut added = 0usize;
        let mut dup = 0usize;
        let mut small = 0usize;
        let mut new_jobs = 0usize;

        for path in paths {
            let (root, candidates): (PathBuf, Vec<PathBuf>) = if path.is_dir() {
                let root = path.canonicalize().unwrap_or_else(|_| path.clone());
                let list: Vec<PathBuf> = WalkDir::new(&root)
                    .follow_links(false)
                    .into_iter()
                    .filter_entry(|e| {
                        let name = e.file_name().to_string_lossy();
                        !name.starts_with('.') && name != "node_modules" && name != "_源视频映射"
                    })
                    .filter_map(|e| e.ok())
                    .filter(|e| e.file_type().is_file())
                    .map(|e| e.path().to_path_buf())
                    .collect();
                (root, list)
            } else if path.is_file() {
                let parent = path.parent().unwrap_or(Path::new(".")).to_path_buf();
                let p = path.canonicalize().unwrap_or_else(|_| path.clone());
                (parent, vec![p])
            } else {
                continue;
            };

            let mut indices = Vec::new();
            for c in candidates {
                if !is_video_file(&c) {
                    continue;
                }
                let Ok(meta) = std::fs::metadata(&c) else {
                    continue;
                };
                if meta.len() < 100 * 1024 {
                    small += 1;
                    continue;
                }
                let canon = c.canonicalize().unwrap_or_else(|_| c.clone());
                if !seen_path.insert(canon.clone()) || !dedup.insert(&canon) {
                    dup += 1;
                    continue;
                }
                let idx = self.files.len();
                self.files.push_back(FileItem {
                    path: canon,
                    processed: false,
                    success: false,
                    error: None,
                    output_path: None,
                    elapsed_sec: None,
                });
                indices.push(idx);
                added += 1;
            }
            if !indices.is_empty() {
                let job = QueueJob {
                    root,
                    indices,
                    out_override: None,
                    state: "等待".into(),
                    ok: 0,
                    fail: 0,
                };
                let out = self.job_out_dir(&job);
                self.log(&format!(
                    "入队：{} → {}（{} 条）",
                    job.root.display(),
                    out.display(),
                    job.indices.len()
                ));
                self.queue.push(job);
                new_jobs += 1;
            }
        }
        self.log(&format!(
            "已加入 {} 个视频（新增 {} 个队列任务），跳过重复 {} 个、过小 {} 个；队列共 {} 项",
            added,
            new_jobs,
            dup,
            small,
            self.queue.len()
        ));
    }

    fn clear_files(&mut self) {
        self.files.clear();
        self.queue.clear();
        self.active_items.clear();
        self.processed_count = 0;
        self.success_count = 0;
        self.failed_count = 0;
        self.log("已清空所有文件与队列");
    }

    /// V1.2.1：把保留缩略图对应的原视频移动到精选目录（不复制、不覆盖）
    fn apply_select(&mut self, thumb_dir: &Path) {
        let dest = self.select_dest.clone();
        match select::collect_selected(thumb_dir, dest, false) {
            Ok(r) => {
                let line = r.summary_line();
                self.log(&format!("精选归集 → {}: {}", r.dest_dir.display(), line));
                self.select_result = format!("{} → {}", line, r.dest_dir.display());
            }
            Err(e) => {
                self.log(&format!("精选归集失败: {}", e));
                self.select_result = format!("失败: {}", e);
            }
        }
        self.select_confirm = false;
    }

    fn run_processing(&mut self) {
        if self.files.is_empty() {
            self.log("没有待处理的文件");
            return;
        }

        let ffmpeg_tool = match self.ffmpeg_tool.clone() {
            Some(t) => t,
            None => {
                self.log("FFmpeg 未找到");
                return;
            }
        };

        let tx = self.tx.clone();
        let config = self.config.clone();
        let files: Vec<PathBuf> = self.files.iter().map(|f| f.path.clone()).collect();
        let is_running = self.is_running.clone();
        let cancel_flag = self.cancel_flag.clone();
        let stats = self.stats.clone();
        let unified = self
            .unified_output
            .then(|| self.config.output_folder.clone())
            .flatten();

        // 构造队列：每项 = (任务序号, 输入根目录, [(全局索引, 视频路径)], 输出目录)
        let mut jobs: Vec<QueueBatch> = Vec::new();
        if self.queue.is_empty() {
            let mut by_root: Vec<(PathBuf, Vec<(usize, PathBuf)>)> = Vec::new();
            for (idx, p) in files.iter().enumerate() {
                let root = p.parent().unwrap_or(Path::new(".")).to_path_buf();
                if let Some(entry) = by_root.iter_mut().find(|(r, _)| *r == root) {
                    entry.1.push((idx, p.clone()));
                } else {
                    by_root.push((root, vec![(idx, p.clone())]));
                }
            }
            for (i, (root, items)) in by_root.into_iter().enumerate() {
                let out = unified
                    .clone()
                    .unwrap_or_else(|| default_output_dir_for(&root));
                jobs.push((i, root, items, out));
            }
        } else {
            for (i, job) in self.queue.iter().enumerate() {
                let out = unified.clone().unwrap_or_else(|| self.job_out_dir(job));
                let items: Vec<(usize, PathBuf)> = job
                    .indices
                    .iter()
                    .filter_map(|&idx| files.get(idx).map(|p| (idx, p.clone())))
                    .collect();
                jobs.push((i, job.root.clone(), items, out));
            }
        }

        let worker_count = if config.parallel_workers == 0 {
            auto_detect_worker_count_for_files(files.len()).clamp(1, 4)
        } else {
            config.parallel_workers.clamp(1, 4)
        };
        self.log(&format!(
            "CPU cores = {}, 并行文件数 = {}, 队列 {} 项",
            detect_cpu_cores(),
            worker_count,
            jobs.len()
        ));
        for (i, (_, root, items, out)) in jobs.iter().enumerate() {
            self.log(&format!(
                "队列 {}/{}：{} → {}（{} 条）",
                i + 1,
                jobs.len(),
                root.display(),
                out.display(),
                items.len()
            ));
        }

        cancel_flag.store(false, Ordering::SeqCst);
        if let Ok(mut running) = is_running.lock() {
            *running = true;
        }
        {
            if let Ok(mut s) = stats.lock() {
                s.total = files.len();
                s.success = 0;
                s.failed = 0;
            }
        }
        tx.send(AppEvent::ProcessingStarted(files.len(), worker_count))
            .ok();

        self.runtime.spawn(async move {
            let mut config = config;
            if config.parallel_workers == 0 {
                config.parallel_workers = worker_count;
            }
            let processor = Arc::new(VideoProcessor::new(config, ffmpeg_tool));
            let mut success_count = 0usize;
            let mut last_output: Option<PathBuf> = None;
            let job_total = jobs.len();

            for (job_idx, root, items, out) in jobs {
                if cancel_flag.load(Ordering::SeqCst) {
                    let _ = tx.send(AppEvent::JobFinished(job_idx, out, 0, 0));
                    continue;
                }
                let _ = std::fs::create_dir_all(&out);
                let _ = tx.send(AppEvent::TranscribeProgress(format!(
                    "[队列 {}/{}] {} → {}（{} 条）",
                    job_idx + 1,
                    job_total,
                    root.display(),
                    out.display(),
                    items.len()
                )));

                // 幂等续跑：已出过连环画的自动跳过，不重复解码
                let pending: Vec<(usize, PathBuf)> = items
                    .iter()
                    .filter(|(_, p)| {
                        let jpg = companion_jpg_for(&out, p);
                        !jpg.is_file() || jpg.metadata().map(|m| m.len() == 0).unwrap_or(true)
                    })
                    .cloned()
                    .collect();
                let skipped = items.len() - pending.len();
                if skipped > 0 {
                    let _ = tx.send(AppEvent::TranscribeProgress(format!(
                        "跳过已生成 {} 条（幂等续跑）",
                        skipped
                    )));
                }

                let mut job_ok = 0usize;
                let mut job_fail = 0usize;
                if !pending.is_empty() {
                    let tx_asr = tx.clone();
                    let tx_start = tx.clone();
                    let tx_done = tx.clone();
                    let cancel_asr = cancel_flag.clone();
                    let cancel_check = cancel_flag.clone();
                    video_storyboard_rs::run_batch(
                        &processor,
                        &pending,
                        &out,
                        worker_count,
                        move |msg| {
                            if !cancel_asr.load(Ordering::SeqCst) {
                                let _ = tx_asr.send(AppEvent::TranscribeProgress(msg));
                            }
                        },
                        move |idx| {
                            let _ = tx_start.send(AppEvent::ProcessingItemStarted(idx));
                        },
                        |i, result| {
                            if result.success {
                                job_ok += 1;
                                success_count += 1;
                                if !result.output_path.as_os_str().is_empty() {
                                    last_output = Some(result.output_path.clone());
                                }
                            } else {
                                job_fail += 1;
                            }
                            let output_opt =
                                if result.success && !result.output_path.as_os_str().is_empty() {
                                    Some(result.output_path.clone())
                                } else {
                                    None
                                };
                            tx_done
                                .send(AppEvent::ProcessingProgress(
                                    i + 1,
                                    result.success,
                                    result.error,
                                    output_opt,
                                ))
                                .ok();
                        },
                        move || cancel_check.load(Ordering::SeqCst),
                    )
                    .await;
                }

                // 每个队列任务独立写映射、清外置盘伴生文件
                let mut map = select::SourceMap::load(&out);
                for (_, p) in &items {
                    map.insert(&companion_jpg_for(&out, p), p);
                }
                if let Err(e) = map.save(&out) {
                    let _ = tx.send(AppEvent::TranscribeProgress(format!(
                        "精选映射写入失败: {}",
                        e
                    )));
                }
                let ads = clean_appledouble(&out);
                if ads > 0 {
                    let _ = tx.send(AppEvent::TranscribeProgress(format!(
                        "已清理外置盘伴生文件 {} 个",
                        ads
                    )));
                }
                let _ = tx.send(AppEvent::JobFinished(
                    job_idx,
                    out.clone(),
                    job_ok,
                    job_fail + skipped,
                ));
            }

            {
                if let Ok(mut s) = stats.lock() {
                    s.success = success_count;
                    s.failed = files.len() - success_count;
                }
            }
            if let Ok(mut running) = is_running.lock() {
                *running = false;
            }
            tx.send(AppEvent::ProcessingFinished(
                files.len(),
                success_count,
                last_output,
            ))
            .ok();
        });
    }

    fn transcribe_video(&mut self) {
        if self.files.is_empty() {
            self.log("没有待处理的视频文件");
            return;
        }

        let tx = self.tx.clone();
        let mode = self.transcribe_mode.clone();
        let ffmpeg_tool = self.ffmpeg_tool.clone();
        let first_file = self.files[0].path.clone();
        let out_dir = self.config.output_folder.clone().unwrap_or_else(|| {
            first_file
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        });

        self.transcribing = true;
        tx.send(AppEvent::TranscribeStarted).ok();
        tx.send(AppEvent::TranscribeProgress(
            "常驻 ASR worker 转写中（仅加载一次）…".to_string(),
        ))
        .ok();

        std::thread::spawn(move || {
            let result = (|| -> Result<Vec<PathBuf>, String> {
                std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
                let ffmpeg = ffmpeg_tool.ok_or("FFmpeg 未找到")?;
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                rt.block_on(async {
                    let tx_asr = tx.clone();
                    let mut worker = AsrWorker::start(move |msg| {
                        let _ = tx_asr.send(AppEvent::TranscribeProgress(msg));
                    })
                    .await
                    .ok_or("常驻 ASR worker 启动失败，详见日志")?;
                    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
                    let wav = dir.path().join("asr.wav");
                    let mut cmd = std::process::Command::new(&ffmpeg.ffmpeg_path);
                    cmd.args(["-hide_banner", "-loglevel", "error", "-i"])
                        .arg(&first_file)
                        .args(["-vn", "-ac", "1", "-ar", "16000", "-y"])
                        .arg(&wav);
                    #[cfg(windows)]
                    cmd.creation_flags(0x08000000);
                    let out = cmd.output().map_err(|e| e.to_string())?;
                    if !out.status.success() || !wav.is_file() {
                        return Err("抽取音频失败".into());
                    }
                    let mut items = worker
                        .transcribe_batch(&[wav])
                        .await
                        .map_err(|e| e.to_string())?;
                    let item = items.pop().ok_or("ASR 返回为空")?;
                    let stem = first_file
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("video");
                    let mut outs = Vec::new();
                    if matches!(mode, TranscribeMode::Subtitle | TranscribeMode::Both) {
                        let dst = out_dir.join(format!("{}.zh.srt", stem));
                        std::fs::write(&dst, item.to_srt()).map_err(|e| e.to_string())?;
                        outs.push(dst);
                    }
                    if matches!(mode, TranscribeMode::Article | TranscribeMode::Both) {
                        let article = item
                            .segments
                            .iter()
                            .filter_map(|s| clean_caption(&s.text, 200))
                            .collect::<Vec<_>>()
                            .join(" ");
                        let dst = out_dir.join(format!("{}_文章.txt", stem));
                        std::fs::write(&dst, article).map_err(|e| e.to_string())?;
                        outs.push(dst);
                    }
                    Ok(outs)
                })
            })();
            match result {
                Ok(outs) => {
                    for p in outs {
                        tx.send(AppEvent::TranscribeProgress(format!(
                            "已生成: {}",
                            p.display()
                        )))
                        .ok();
                    }
                    tx.send(AppEvent::TranscribeProgress("完成".to_string()))
                        .ok();
                }
                Err(e) => {
                    tx.send(AppEvent::TranscribeProgress(format!("转写失败: {}", e)))
                        .ok();
                }
            }
            tx.send(AppEvent::TranscribeFinished).ok();
        });
    }
}

impl eframe::App for VideoStoryboardApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                AppEvent::ProcessingStarted(total, workers) => {
                    self.processing = true;
                    // 正常流程：设置与列表已看完，开始后自动折叠腾出空间看进度与日志；
                    // 运行中用户可随时自行展开任一板块。
                    self.settings_open = false;
                    self.files_open = false;
                    self.log_open = true;
                    self.processing_started_at = Some(Instant::now());
                    self.item_started_at.clear();
                    self.active_items.clear();
                    self.source_map = select::SourceMap::default();
                    self.select_dest = None;
                    self.select_confirm = false;
                    self.select_result.clear();
                    self.processed_count = 0;
                    self.success_count = 0;
                    self.failed_count = 0;
                    for item in &mut self.files {
                        item.processed = false;
                        item.success = false;
                        item.error = None;
                        item.output_path = None;
                        item.elapsed_sec = None;
                    }
                    self.log(&format!("开始处理 {} 个文件（并行 {} 路）", total, workers));
                }
                AppEvent::JobFinished(job_idx, out, ok, fail) => {
                    if let Some(job) = self.queue.get_mut(job_idx) {
                        job.state = "完成".into();
                        job.ok = ok;
                        job.fail = fail;
                    }
                    self.log(&format!(
                        "队列项 {}/{} 完成：{}（成功 {}，跳过/失败 {}）",
                        job_idx + 1,
                        self.queue.len().max(1),
                        out.display(),
                        ok,
                        fail
                    ));
                    self.last_output_dir = Some(out);
                }
                AppEvent::ProcessingItemStarted(idx) => {
                    self.item_started_at.insert(idx, Instant::now());
                    self.active_items.insert(idx);
                }
                AppEvent::ProcessingProgress(index, success, error, output_path) => {
                    self.active_items.remove(&(index - 1));
                    let elapsed = self
                        .item_started_at
                        .remove(&(index - 1))
                        .map(|t| t.elapsed().as_secs_f64());
                    let files_len = self.files.len();
                    let file_name = self
                        .files
                        .get(index - 1)
                        .map(|item| item.path.display().to_string())
                        .unwrap_or_else(|| format!("index {}", index));
                    let src_video = self.files.get(index - 1).map(|it| it.path.clone());

                    if let Some(item) = self.files.get_mut(index - 1) {
                        item.processed = true;
                        item.success = success;
                        item.output_path = output_path.clone();
                        item.error = error.clone();
                        item.elapsed_sec = elapsed;
                        if success {
                            self.success_count += 1;
                        } else {
                            self.failed_count += 1;
                        }
                    }
                    // V1.2.1：记录缩略图→源视频，供「精选归集」一键移动
                    if success {
                        if let (Some(ref out), Some(src)) = (&output_path, src_video) {
                            self.source_map.insert(out, &src);
                        }
                    }
                    self.processed_count = self.success_count + self.failed_count;

                    let cost = elapsed
                        .map(|s| format!("，耗时 {:.1}s", s))
                        .unwrap_or_default();
                    if success {
                        self.log(&format!(
                            "{}/{} ok{}: {}",
                            index, files_len, cost, file_name
                        ));
                    } else {
                        let err_msg = error.unwrap_or_else(|| "unknown".to_string());
                        self.log(&format!(
                            "{}/{} fail{}: {} - {}",
                            index, files_len, cost, file_name, err_msg
                        ));
                    }
                }
                AppEvent::ProcessingFinished(_total, _success, last_output) => {
                    self.processing = false;
                    self.active_items.clear();
                    self.item_started_at.clear();
                    if let Some(ref path) = last_output {
                        if let Some(parent) = path.parent() {
                            self.last_output_dir = Some(parent.to_path_buf());
                        }
                    }
                    if self.last_output_dir.is_none() {
                        if let Some(ref dir) = self.config.output_folder {
                            self.last_output_dir = Some(dir.clone());
                        } else if let Some(first) = self.files.front() {
                            self.last_output_dir =
                                first.path.parent().map(|p: &Path| p.to_path_buf());
                        }
                    }
                    if let Some(dir) = self.last_output_dir.clone() {
                        self.log(&format!("输出目录: {}", dir.display()));
                        if let Err(e) = self.source_map.save(&dir) {
                            self.log(&format!("精选映射写入失败: {}", e));
                        }
                        let ads = clean_appledouble(&dir);
                        if ads > 0 {
                            self.log(&format!("已清理外置盘伴生文件 {} 个", ads));
                        }
                    }
                    let total_sec = self
                        .processing_started_at
                        .map(|t| t.elapsed().as_secs_f64())
                        .unwrap_or(0.0);
                    let times: Vec<f64> = self.files.iter().filter_map(|f| f.elapsed_sec).collect();
                    let summary = if times.is_empty() {
                        String::new()
                    } else {
                        let avg = times.iter().sum::<f64>() / times.len() as f64;
                        let min = times.iter().copied().fold(f64::INFINITY, f64::min);
                        let max = times.iter().copied().fold(0.0_f64, f64::max);
                        format!(
                            "，总耗时 {}，平均 {:.1}s/条（最快 {:.1}s / 最慢 {:.1}s）",
                            fmt_duration(total_sec),
                            avg,
                            min,
                            max
                        )
                    };
                    self.log(&format!(
                        "处理完成：成功 {} / 失败 {}{}",
                        self.success_count, self.failed_count, summary
                    ));
                    if self.queue.len() > 1 {
                        let outs: Vec<String> = self
                            .queue
                            .iter()
                            .map(|j| self.job_out_dir(j).display().to_string())
                            .collect();
                        self.log(&format!(
                            "队列完成（{} 项）：{}",
                            self.queue.len(),
                            outs.join("  |  ")
                        ));
                    }
                }
                AppEvent::ClearFiles => {
                    self.clear_files();
                }
                AppEvent::TranscribeStarted => {
                    self.transcribing = true;
                    self.log_open = true;
                    self.log("开始转文字");
                }
                AppEvent::TranscribeProgress(msg) => {
                    self.log(&msg);
                }
                AppEvent::TranscribeFinished => {
                    self.transcribing = false;
                    self.log("转文字完成");
                }
            }
        }

        if !self.startup_checked {
            self.startup_checked = true;
            self.log(&format!("ASR 引擎: {}", asr_backend_summary()));
            if let Some(ref dir) = self.config.output_folder {
                if !dir.exists() {
                    self.log(&format!("输出目录不存在: {}", dir.display()));
                    self.config.output_folder = None;
                    let _ = save_config(&self.config);
                } else {
                    self.log(&format!("输出目录: {}", dir.display()));
                }
            }
            if self.config.output_folder.is_none() {
                if let Some(desktop) = dirs::desktop_dir() {
                    self.config.output_folder = Some(desktop);
                    self.log("输出目录默认设为桌面");
                    let _ = save_config(&self.config);
                }
            }
        }

        let is_running_now = self.is_running.lock().map(|g| *g).unwrap_or(false);

        if !ctx.input(|i| i.raw.dropped_files.is_empty()) {
            let paths: Vec<PathBuf> = ctx.input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .filter_map(|f| f.path.clone())
                    .collect()
            });
            self.add_paths(paths);
        }

        let ink = egui::Color32::from_rgb(40, 55, 70);
        let steel = egui::Color32::from_rgb(130, 150, 165);
        let cobalt = egui::Color32::from_rgb(72, 126, 164);
        let fern = egui::Color32::from_rgb(46, 125, 86);
        let red = egui::Color32::from_rgb(200, 60, 60);
        let border_color = egui::Color32::from_rgb(207, 216, 220);
        let btn_h = 32.0;

        // ====== Bottom: fixed action bar ======
        egui::TopBottomPanel::bottom("bottom_buttons")
            .resizable(false)
            .show_separator_line(false)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .inner_margin(egui::Margin::symmetric(8.0, 10.0))
                    .show(ui, |ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                            ui.separator();
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        !is_running_now,
                                        egui::Button::new(
                                            egui::RichText::new("清空文件").size(12.0),
                                        )
                                        .min_size(egui::vec2(80.0, btn_h)),
                                    )
                                    .clicked()
                                {
                                    self.tx.send(AppEvent::ClearFiles).ok();
                                }
                                ui.add_space(8.0);
                                let main_label = if is_running_now {
                                    "停止"
                                } else {
                                    "开始生成连环画"
                                };
                                let main_btn = egui::Button::new(
                                    egui::RichText::new(main_label)
                                        .size(13.0)
                                        .strong()
                                        .color(egui::Color32::WHITE),
                                )
                                .min_size(egui::vec2(160.0, btn_h))
                                .fill(if is_running_now { red } else { cobalt })
                                .rounding(btn_h / 2.0);
                                if ui.add(main_btn).clicked() {
                                    if is_running_now {
                                        self.cancel_flag.store(true, Ordering::SeqCst);
                                        self.log("正在停止：当前批完成后退出，不再调度新文件");
                                    } else {
                                        self.run_processing();
                                    }
                                }

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let trans_label = if self.transcribing {
                                            "转文字中…"
                                        } else {
                                            "视频转文字"
                                        };
                                        let trans_btn = egui::Button::new(
                                            egui::RichText::new(trans_label)
                                                .size(12.0)
                                                .strong()
                                                .color(egui::Color32::WHITE),
                                        )
                                        .min_size(egui::vec2(110.0, btn_h))
                                        .fill(fern)
                                        .rounding(btn_h / 2.0);
                                        if ui
                                            .add_enabled(
                                                !is_running_now
                                                    && !self.transcribing
                                                    && !self.files.is_empty(),
                                                trans_btn,
                                            )
                                            .on_hover_text(
                                                "用常驻 ASR worker 把列表第一个视频转为文字（不生成拼图）",
                                            )
                                            .clicked()
                                        {
                                            self.transcribe_video();
                                        }
                                        ui.add_space(6.0);
                                        ui.add_enabled_ui(
                                            !is_running_now && !self.transcribing,
                                            |ui| {
                                                egui::ComboBox::from_id_source("transcribe_mode")
                                                    .selected_text(self.transcribe_mode.label())
                                                    .width(130.0)
                                                    .show_ui(ui, |ui| {
                                                        ui.selectable_value(
                                                            &mut self.transcribe_mode,
                                                            TranscribeMode::Article,
                                                            "带标点文章 (默认)",
                                                        );
                                                        ui.selectable_value(
                                                            &mut self.transcribe_mode,
                                                            TranscribeMode::Subtitle,
                                                            "SRT 字幕文件",
                                                        );
                                                        ui.selectable_value(
                                                            &mut self.transcribe_mode,
                                                            TranscribeMode::Both,
                                                            "文章 + 字幕",
                                                        );
                                                    });
                                            },
                                        );
                                    },
                                );
                            });
                        });
                    });
            });

        // ====== Central: single full-area scroll ======
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.style_mut().spacing.item_spacing = egui::vec2(8.0, 8.0);
                        ui.add_space(4.0);

                        // ====== 1. Header ======
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("星TAP 视频连环画摘要")
                                    .size(15.0)
                                    .strong()
                                    .color(ink),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let now = Instant::now();
                                if self
                                    .brand_last_click
                                    .map(|t| now.duration_since(t).as_secs() > 3)
                                    .unwrap_or(false)
                                {
                                    self.brand_clicks = 0;
                                }
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("星TAP实验室")
                                                .size(10.0)
                                                .color(steel),
                                        )
                                        .frame(false),
                                    )
                                    .clicked()
                                {
                                    self.brand_last_click = Some(now);
                                    self.brand_clicks = self.brand_clicks.saturating_add(1);
                                    if self.brand_clicks >= 3 {
                                        self.brand_clicks = 0;
                                        self.asr_advanced_open = true;
                                        self.asr_diag_text = asr_diagnostics();
                                    }
                                }
                            });
                        });
                        ui.add_space(8.0);

                        // ====== 2. Progress (always visible once started) ======
                        if self.processing || self.processed_count > 0 {
                            let total = self.files.len().max(1);
                            let done = self.success_count + self.failed_count;
                            let frac = done as f32 / total as f32;
                            let mut progress_open_dir: Option<PathBuf> = None;
                            egui::Frame::none()
                                .fill(egui::Color32::WHITE)
                                .stroke(egui::Stroke::new(1.0_f32, border_color))
                                .rounding(6.0)
                                .inner_margin(egui::Margin::symmetric(12.0, 12.0))
                                .show(ui, |ui| {
                                    let out_dir = self
                                        .last_output_dir
                                        .clone()
                                        .or_else(|| self.config.output_folder.clone());
                                    if let Some(dir) = out_dir {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new("任务进度")
                                                    .strong()
                                                    .size(12.0)
                                                    .color(ink),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui
                                                        .add_sized(
                                                            [76.0, 22.0],
                                                            egui::Button::new(
                                                                egui::RichText::new("打开输出")
                                                                    .size(10.5),
                                                            ),
                                                        )
                                                        .clicked()
                                                    {
                                                        progress_open_dir = Some(dir);
                                                    }
                                                    // V1.2.1：精选归集入口
                                                    if ui
                                                        .add_sized(
                                                            [86.0, 22.0],
                                                            egui::Button::new(
                                                                egui::RichText::new("精选归集")
                                                                    .size(10.5),
                                                            ),
                                                        )
                                                        .on_hover_text(
                                                            "在输出目录删掉不要的缩略图，只留想要的，点这里一键把对应原视频移动到精选文件夹（移动不复制，不占额外空间）",
                                                        )
                                                        .clicked()
                                                    {
                                                        self.select_open = !self.select_open;
                                                        self.select_dest = None;
                                                        self.select_confirm = false;
                                                    }
                                                },
                                            );
                                        });
                                        ui.add_space(4.0);
                                    }
                                    ui.add(
                                        egui::ProgressBar::new(frac).text(format!(
                                            "{}/{} 完成  ·  成功 {}  ·  失败 {}  ·  进行中 {}",
                                            done,
                                            total,
                                            self.success_count,
                                            self.failed_count,
                                            self.active_items.len()
                                        )),
                                    );
                                    if let Some(started) = self.processing_started_at {
                                        let elapsed = started.elapsed().as_secs_f64();
                                        let eta = if self.processing && done > 0 && done < total {
                                            let avg = elapsed / done as f64;
                                            format!(
                                                "，预计剩余 {}",
                                                fmt_duration(avg * (total - done) as f64)
                                            )
                                        } else {
                                            String::new()
                                        };
                                        ui.add_space(4.0);
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "已用 {}{}",
                                                fmt_duration(elapsed),
                                                eta
                                            ))
                                            .size(10.5)
                                            .color(steel),
                                        );
                                    }
                                    if !self.active_items.is_empty() {
                                        let running_names: Vec<String> = self
                                            .active_items
                                            .iter()
                                            .filter_map(|i| self.files.get(*i))
                                            .map(|f| {
                                                f.path
                                                    .file_name()
                                                    .map(|n| n.to_string_lossy().into_owned())
                                                    .unwrap_or_default()
                                            })
                                            .collect();
                                        ui.add_space(6.0);
                                        ui.style_mut().wrap_mode =
                                            Some(egui::TextWrapMode::Truncate);
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "正在处理: {}",
                                                running_names.join("、")
                                            ))
                                            .size(10.0)
                                            .color(cobalt),
                                        );
                                        ui.add_space(4.0);
                                    }
                                });
                            if let Some(dir) = progress_open_dir {
                                match open_in_system(&dir) {
                                    Ok(()) => self.log(&format!("已打开: {}", dir.display())),
                                    Err(e) => self
                                        .log(&format!("打开失败: {} ({})", dir.display(), e)),
                                }
                            }
                            ui.add_space(8.0);
                        }

                        // ====== 2.5 精选归集（V1.2.1）：筛完缩略图一键移动对应原视频 ======
                        if self.select_open {
                            let thumb_dir = self
                                .last_output_dir
                                .clone()
                                .or_else(|| self.config.output_folder.clone());
                            if let Some(ref dir) = thumb_dir {
                                let map = select::SourceMap::load(dir);
                                let kept = select::list_kept_thumbnails(dir);
                                let dest = self
                                    .select_dest
                                    .clone()
                                    .unwrap_or_else(|| select::default_dest_dir(dir, &map));
                                let mut open_thumb = false;
                                let mut pick_dest = false;
                                let mut do_collect = false;
                                egui::Frame::none()
                                    .fill(egui::Color32::from_rgb(247, 252, 248))
                                    .stroke(egui::Stroke::new(1.0_f32, fern))
                                    .rounding(6.0)
                                    .inner_margin(egui::Margin::symmetric(12.0, 10.0))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new("精选归集")
                                                    .strong()
                                                    .size(12.0)
                                                    .color(ink),
                                            );
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "输出目录保留 {} 张缩略图",
                                                    kept.len()
                                                ))
                                                .size(10.5)
                                                .color(steel),
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui
                                                        .add_sized(
                                                            [82.0, 22.0],
                                                            egui::Button::new(
                                                                egui::RichText::new("打开缩略图")
                                                                    .size(10.5),
                                                            ),
                                                        )
                                                        .clicked()
                                                    {
                                                        open_thumb = true;
                                                    }
                                                },
                                            );
                                        });
                                        ui.add_space(3.0);
                                        ui.label(
                                            egui::RichText::new(
                                                "① 打开缩略图目录，删掉不要的，只留想要的  ② 点按钮把对应原视频「移动」到精选（不复制，不占额外空间）",
                                            )
                                            .size(10.0)
                                            .color(steel),
                                        );
                                        ui.add_space(5.0);
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new("精选目录").size(10.5),
                                            );
                                            ui.style_mut().wrap_mode =
                                                Some(egui::TextWrapMode::Truncate);
                                            ui.label(
                                                egui::RichText::new(dest.display().to_string())
                                                    .size(10.0)
                                                    .color(cobalt),
                                            )
                                            .on_hover_text(dest.display().to_string());
                                            if ui.button("更换").clicked() {
                                                pick_dest = true;
                                            }
                                        });
                                        ui.add_space(5.0);
                                        if !self.select_confirm {
                                            if ui
                                                .add_enabled(
                                                    !kept.is_empty(),
                                                    egui::Button::new(
                                                        egui::RichText::new(format!(
                                                            "移动 {} 个原视频到精选",
                                                            kept.len()
                                                        ))
                                                        .strong()
                                                        .size(11.0),
                                                    ),
                                                )
                                                .clicked()
                                            {
                                                self.select_confirm = true;
                                            }
                                        } else if ui
                                            .button(
                                                egui::RichText::new(
                                                    "再点一次确认移动（原位置不保留，绝不覆盖同名）",
                                                )
                                                .strong()
                                                .size(11.0)
                                                .color(red),
                                            )
                                            .clicked()
                                        {
                                            do_collect = true;
                                        }
                                        if !self.select_result.is_empty() {
                                            ui.add_space(3.0);
                                            ui.label(
                                                egui::RichText::new(self.select_result.clone())
                                                    .size(10.0)
                                                    .color(fern),
                                            );
                                        }
                                    });
                                if open_thumb {
                                    match open_in_system(dir) {
                                        Ok(()) => self.log(&format!("已打开: {}", dir.display())),
                                        Err(e) => self.log(&format!("打开失败: {}", e)),
                                    }
                                }
                                if pick_dest {
                                    if let Some(paths) = pick_paths_dialog("folder") {
                                        if let Some(p) = paths.first() {
                                            self.select_dest = Some(p.clone());
                                            self.select_confirm = false;
                                        }
                                    }
                                }
                                if do_collect {
                                    self.apply_select(dir);
                                }
                            }
                        }

                        // ====== 3. Collapsible add/settings ======
                        egui::Frame::none()
                            .fill(egui::Color32::WHITE)
                            .stroke(egui::Stroke::new(1.0_f32, border_color))
                            .rounding(6.0)
                            .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let arrow = if self.settings_open { "▾" } else { "▸" };
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new(format!(
                                                    "{} 添加素材与输出设置",
                                                    arrow
                                                ))
                                                .strong()
                                                .size(13.0)
                                                .color(ink),
                                            )
                                            .frame(false),
                                        )
                                        .clicked()
                                    {
                                        self.settings_open = !self.settings_open;
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let pw = if self.config.parallel_workers == 0 {
                                                auto_detect_worker_count_for_files(self.files.len())
                                                    .clamp(1, 4)
                                            } else {
                                                self.config.parallel_workers.clamp(1, 4)
                                            };
                                            ui.label(
                                                egui::RichText::new(format!("并行 {} 路", pw))
                                                    .size(10.0)
                                                    .color(steel),
                                            );
                                        },
                                    );
                                });

                                if self.settings_open {
                                    ui.separator();
                                    ui.add_space(4.0);

                                    // 左右两栏铺满窗口宽度：左=拖放添加，右=输出参数
                                    ui.columns(2, |columns| {
                                        let ui = &mut columns[0];

                                    // 拖放 + 按钮
                                    let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
                                    let drop_border = if hovering { cobalt } else { border_color };
                                    let drop_fill = if hovering {
                                        egui::Color32::from_rgb(235, 245, 252)
                                    } else {
                                        egui::Color32::from_rgb(250, 251, 253)
                                    };
                                    egui::Frame::none()
                                        .fill(drop_fill)
                                        .stroke(egui::Stroke::new(1.2_f32, drop_border))
                                        .rounding(6.0)
                                        .inner_margin(egui::Margin::symmetric(10.0, 8.0))
                                        .show(ui, |ui| {
                                            ui.with_layout(
                                                egui::Layout::top_down(egui::Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        egui::RichText::new(
                                                            "拖放视频或文件夹到此处添加",
                                                        )
                                                        .size(11.0)
                                                        .color(steel),
                                                    );
                                                    ui.add_space(6.0);
                                                    ui.horizontal(|ui| {
                                                        if ui
                                                            .add_enabled(
                                                                !is_running_now,
                                                                egui::Button::new(
                                                                    egui::RichText::new("添加文件")
                                                                        .size(11.0),
                                                                ),
                                                            )
                                                            .clicked()
                                                        {
                                                            if let Some(paths) =
                                                                pick_paths_dialog("files")
                                                            {
                                                                self.add_paths(paths);
                                                            } else {
                                                                self.log("未选择文件");
                                                            }
                                                        }
                                                        ui.add_space(8.0);
                                                        if ui
                                                            .add_enabled(
                                                                !is_running_now,
                                                                egui::Button::new(
                                                                    egui::RichText::new(
                                                                        "添加文件夹",
                                                                    )
                                                                    .size(11.0),
                                                                ),
                                                            )
                                                            .clicked()
                                                        {
                                                            if let Some(paths) =
                                                                pick_paths_dialog("folder")
                                                            {
                                                                self.add_paths(paths);
                                                            } else {
                                                                self.log("未选择文件夹");
                                                            }
                                                        }
                                                        let open_dir = self
                                                            .last_output_dir
                                                            .clone()
                                                            .or_else(|| {
                                                                self.config.output_folder.clone()
                                                            });
                                                        if open_dir.is_some() {
                                                            ui.add_space(8.0);
                                                            if ui
                                                                .add_enabled(
                                                                    !is_running_now,
                                                                    egui::Button::new(
                                                                        egui::RichText::new(
                                                                            "打开输出",
                                                                        )
                                                                        .size(11.0),
                                                                    ),
                                                                )
                                                                .clicked()
                                                            {
                                                                if let Some(dir) = open_dir {
                                                                    match open_in_system(&dir) {
                                                                        Ok(()) => self.log(
                                                                            &format!(
                                                                                "已打开: {}",
                                                                                dir.display()
                                                                            ),
                                                                        ),
                                                                        Err(e) => self.log(
                                                                            &format!(
                                                                                "打开失败: {} ({})",
                                                                                dir.display(),
                                                                                e
                                                                            ),
                                                                        ),
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    });
                                                },
                                            );
                                        });
                                        // V1.2.2 文件夹队列：一眼看清排队顺序与各自输出目录
                                        if !self.queue.is_empty() {
                                            ui.add_space(8.0);
                                            egui::Frame::none()
                                                .fill(egui::Color32::from_rgb(250, 251, 253))
                                                .stroke(egui::Stroke::new(1.0_f32, border_color))
                                                .rounding(6.0)
                                                .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "任务队列（{} 个文件夹，按顺序自动跑完）",
                                                            self.queue.len()
                                                        ))
                                                        .strong()
                                                        .size(11.0)
                                                        .color(ink),
                                                    );
                                                    let mut running_shown = false;
                                                    for i in 0..self.queue.len().min(6) {
                                                        let job = &self.queue[i];
                                                        let out = self.job_out_dir(job);
                                                        let custom = job.out_override.is_some();
                                                        let root_name = job
                                                            .root
                                                            .file_name()
                                                            .unwrap_or_default()
                                                            .to_string_lossy()
                                                            .into_owned();
                                                        let out_name = out
                                                            .file_name()
                                                            .unwrap_or_default()
                                                            .to_string_lossy()
                                                            .into_owned();
                                                        let count = job.indices.len();
                                                        let state = if job.state == "完成" {
                                                            "完成".to_string()
                                                        } else if self.processing
                                                            && !running_shown
                                                        {
                                                            running_shown = true;
                                                            "处理中".to_string()
                                                        } else {
                                                            "等待".to_string()
                                                        };
                                                        ui.horizontal(|ui| {
                                                            ui.label(
                                                                egui::RichText::new(format!(
                                                                    "{}. {}",
                                                                    i + 1,
                                                                    root_name
                                                                ))
                                                                .size(10.5)
                                                                .color(ink),
                                                            );
                                                            ui.label(
                                                                egui::RichText::new(format!(
                                                                    "→ {}{}（{} 条 · {}）",
                                                                    if custom { "★" } else { "" },
                                                                    out_name,
                                                                    count,
                                                                    state
                                                                ))
                                                                .size(10.0)
                                                                .color(steel),
                                                            );
                                                            if !is_running_now
                                                                && !self.unified_output
                                                            {
                                                                if ui.small_button("改输出").clicked()
                                                                {
                                                                    if let Some(paths) =
                                                                        pick_paths_dialog("output")
                                                                    {
                                                                        if let Some(dir) =
                                                                            paths.first()
                                                                        {
                                                                            self.queue[i]
                                                                                .out_override =
                                                                                Some(dir.clone());
                                                                            self.log(&format!(
                                                                                "队列 {} 输出目录改为：{}",
                                                                                i + 1,
                                                                                dir.display()
                                                                            ));
                                                                        }
                                                                    }
                                                                }
                                                                if custom
                                                                    && ui
                                                                        .small_button("恢复默认")
                                                                        .clicked()
                                                                {
                                                                    self.queue[i].out_override =
                                                                        None;
                                                                    self.log(&format!(
                                                                        "队列 {} 恢复默认输出目录",
                                                                        i + 1
                                                                    ));
                                                                }
                                                            }
                                                        });
                                                    }
                                                    if self.queue.len() > 6 {
                                                        ui.label(
                                                            egui::RichText::new(format!(
                                                                "… 另有 {} 项",
                                                                self.queue.len() - 6
                                                            ))
                                                            .size(10.0)
                                                            .color(steel),
                                                        );
                                                    }
                                                });
                                        }
                                        ui.add_space(10.0);
                                        egui::Frame::none()
                                            .fill(egui::Color32::from_rgb(250, 251, 253))
                                            .stroke(egui::Stroke::new(1.0_f32, border_color))
                                            .rounding(6.0)
                                            .inner_margin(egui::Margin::symmetric(12.0, 10.0))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    egui::RichText::new("批量提速策略")
                                                        .strong()
                                                        .size(11.0)
                                                        .color(ink),
                                                );
                                                ui.add_space(6.0);
                                                for tip in [
                                                    "• 自动分批调度，拖入几百条也不会扎堆卡死",
                                                    "• 常驻 ASR worker：一次加载模型，分批交错出图",
                                                    "• 按音轨与 VAD 跳过静音 / 无音轨素材",
                                                    "• 单遍均匀抽帧，内存直通免中间图片",
                                                    "• 运行中可随时「停止」，当前批完成后安全退出",
                                                ] {
                                                    ui.label(
                                                        egui::RichText::new(tip)
                                                            .size(10.5)
                                                            .color(steel),
                                                    );
                                                    ui.add_space(3.0);
                                                }
                                            });
                                        let ui = &mut columns[1];
                                    ui.add_space(2.0);

                                    egui::Grid::new("config_grid")
                                        .num_columns(2)
                                        .spacing([12.0, 6.0])
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new("输出位置").size(11.0),
                                            );
                                            ui.vertical(|ui| {
                                                if ui
                                                    .add_enabled(
                                                        !is_running_now,
                                                        egui::Checkbox::new(
                                                            &mut self.unified_output,
                                                            "统一输出到同一个文件夹",
                                                        ),
                                                    )
                                                    .changed()
                                                {
                                                    self.log(if self.unified_output {
                                                        "已启用统一输出：所有队列项写到同一目录"
                                                    } else {
                                                        "已关闭统一输出：各文件夹各归各（可单独改输出）"
                                                    });
                                                }
                                                if self.unified_output {
                                                    ui.horizontal(|ui| {
                                                        let mut dir_str_mut = self
                                                            .config
                                                            .output_folder
                                                            .as_ref()
                                                            .map(|p| {
                                                                p.to_string_lossy().into_owned()
                                                            })
                                                            .unwrap_or_default();
                                                        let response = ui.add_enabled(
                                                            !is_running_now,
                                                            egui::TextEdit::singleline(
                                                                &mut dir_str_mut,
                                                            )
                                                            .desired_width(200.0)
                                                            .margin(egui::vec2(4.0, 2.0)),
                                                        );
                                                        if response.changed() {
                                                            self.config.output_folder =
                                                                if dir_str_mut.is_empty() {
                                                                    None
                                                                } else {
                                                                    Some(PathBuf::from(
                                                                        dir_str_mut,
                                                                    ))
                                                                };
                                                            let _ = save_config(&self.config);
                                                        }
                                                        if ui
                                                            .add_enabled(
                                                                !is_running_now,
                                                                egui::Button::new("选择"),
                                                            )
                                                            .clicked()
                                                        {
                                                            if let Some(paths) =
                                                                pick_paths_dialog("output")
                                                            {
                                                                if let Some(path) = paths.first() {
                                                                    self.config.output_folder =
                                                                        Some(path.clone());
                                                                    let _ =
                                                                        save_config(&self.config);
                                                                }
                                                            }
                                                        }
                                                    });
                                                    ui.label(
                                                        egui::RichText::new(
                                                            "→ 所有队列项都写到上面这个目录",
                                                        )
                                                        .size(10.0)
                                                        .color(steel),
                                                    );
                                                } else {
                                                    let first = self.queue.first().map(|j| {
                                                        j.root
                                                            .file_name()
                                                            .unwrap_or_default()
                                                            .to_string_lossy()
                                                            .into_owned()
                                                    });
                                                    ui.label(
                                                        egui::RichText::new(match first {
                                                            Some(name) => format!(
                                                                "→ 各归各：{} → {}视频摘要；队列里可单独点「改输出」",
                                                                name, name
                                                            ),
                                                            None => "→ 各归各：每个文件夹同级生成「原文件夹名视频摘要」，不混进原片".to_string(),
                                                        })
                                                        .size(10.0)
                                                        .color(steel),
                                                    );
                                                }
                                            });
                                            ui.end_row();

                                            ui.label(egui::RichText::new("采样模式").size(11.0));
                                            ui.add_enabled_ui(!is_running_now, |ui| {
                                                egui::ComboBox::from_id_source("capture_mode")
                                                    .selected_text(
                                                        match self.config.capture_mode {
                                                            CaptureMode::Interval => "固定间隔",
                                                            _ => "全片均匀 (推荐)",
                                                        },
                                                    )
                                                    .width(170.0)
                                                    .show_ui(ui, |ui| {
                                                        if ui
                                                            .selectable_value(
                                                                &mut self.config.capture_mode,
                                                                CaptureMode::Scene,
                                                                "全片均匀 (推荐)",
                                                            )
                                                            .on_hover_text(
                                                                "按全片时长均分抽帧，长片也能覆盖到结尾；单遍解码最快",
                                                            )
                                                            .changed()
                                                        {
                                                            let _ = save_config(&self.config);
                                                        }
                                                        if ui
                                                            .selectable_value(
                                                                &mut self.config.capture_mode,
                                                                CaptureMode::Interval,
                                                                "固定间隔",
                                                            )
                                                            .on_hover_text(
                                                                "按下方「采样间隔」秒数抽帧，受最大帧数上限保护",
                                                            )
                                                            .changed()
                                                        {
                                                            let _ = save_config(&self.config);
                                                        }
                                                    });
                                            });
                                            ui.end_row();

                                            let is_interval =
                                                self.config.capture_mode == CaptureMode::Interval;
                                            ui.label(egui::RichText::new("采样间隔").size(11.0));
                                            if ui
                                                .add_enabled(
                                                    !is_running_now && is_interval,
                                                    egui::Slider::new(
                                                        &mut self.config.interval_seconds,
                                                        1.0..=30.0,
                                                    )
                                                    .suffix(" 秒")
                                                    .show_value(true),
                                                )
                                                .on_hover_text(
                                                    "仅在「固定间隔」模式生效；全片均匀模式按片长自动均分",
                                                )
                                                .changed()
                                            {
                                                let _ = save_config(&self.config);
                                            }
                                            ui.end_row();

                                            ui.label(egui::RichText::new("极速预览").size(11.0));
                                            if ui
                                                .add_enabled(
                                                    !is_running_now,
                                                    egui::Checkbox::new(
                                                        &mut self.config.fast_preview,
                                                        "仅解关键帧（相对全解码档 11–60× 提速，尾部覆盖可能折损）",
                                                    ),
                                                )
                                                .on_hover_text(
                                                    "快速筛素材用：跳过非关键帧解码，实测 11–60× 提速；GOP 较长时尾部覆盖会折损，正式出图请取消勾选",
                                                )
                                                .changed()
                                            {
                                                let _ = save_config(&self.config);
                                            }
                                            ui.end_row();

                                            ui.label(egui::RichText::new("布局模式").size(11.0));
                                            ui.add_enabled_ui(!is_running_now, |ui| {
                                                egui::ComboBox::from_id_source("layout_mode")
                                                    .selected_text(match self.config.density_mode {
                                                        DensityMode::Auto => "自动",
                                                        DensityMode::Compact => "紧凑",
                                                        DensityMode::Loose => "宽松",
                                                    })
                                                    .width(170.0)
                                                    .show_ui(ui, |ui| {
                                                        let mut changed = false;
                                                        changed |= ui
                                                            .selectable_value(
                                                                &mut self.config.density_mode,
                                                                DensityMode::Auto,
                                                                "自动",
                                                            )
                                                            .changed();
                                                        changed |= ui
                                                            .selectable_value(
                                                                &mut self.config.density_mode,
                                                                DensityMode::Compact,
                                                                "紧凑",
                                                            )
                                                            .changed();
                                                        changed |= ui
                                                            .selectable_value(
                                                                &mut self.config.density_mode,
                                                                DensityMode::Loose,
                                                                "宽松",
                                                            )
                                                            .changed();
                                                        if changed {
                                                            let _ = save_config(&self.config);
                                                        }
                                                    });
                                            });
                                            ui.end_row();

                                            ui.label(egui::RichText::new("缩略图宽").size(11.0));
                                            if ui
                                                .add_enabled(
                                                    !is_running_now,
                                                    egui::Slider::new(
                                                        &mut self.config.thumb_width,
                                                        400..=1000,
                                                    )
                                                    .show_value(true),
                                                )
                                                .changed()
                                            {
                                                let _ = save_config(&self.config);
                                            }
                                            ui.end_row();

                                            ui.label(egui::RichText::new("并行文件").size(11.0))
                                                .on_hover_text(
                                                    "自动档：≤20 条用 2 路（单条响应更快），>20 条才按内存上限放开；实测 8 核 4 路仅快 5% 但单条慢 2.8×",
                                                );
                                            ui.add_enabled_ui(!is_running_now, |ui| {
                                                egui::ComboBox::from_id_source("parallel_workers")
                                                    .selected_text(
                                                        if self.config.parallel_workers == 0 {
                                                            "自动 (≤4)".to_string()
                                                        } else {
                                                            format!(
                                                                "{} 路",
                                                                self.config.parallel_workers
                                                            )
                                                        },
                                                    )
                                                    .width(170.0)
                                                    .show_ui(ui, |ui| {
                                                        for n in 0..=4 {
                                                            let text = if n == 0 {
                                                                "自动 (≤4)".to_string()
                                                            } else {
                                                                format!("{} 路", n)
                                                            };
                                                            if ui
                                                                .selectable_value(
                                                                    &mut self.config
                                                                        .parallel_workers,
                                                                    n,
                                                                    text,
                                                                )
                                                                .changed()
                                                            {
                                                                let _ = save_config(&self.config);
                                                            }
                                                        }
                                                    });
                                            });
                                            ui.end_row();

                                            ui.label(egui::RichText::new("字幕引擎").size(11.0));
                                            ui.label(
                                                egui::RichText::new(
                                                    "SenseVoiceSmall int8 / Paraformer int8 + Silero VAD 硬门控",
                                                )
                                                .size(10.5)
                                                .color(steel),
                                            )
                                            .on_hover_text(
                                                "内置常驻 worker，一次加载；百毫秒级 VAD 前置筛人声，无人声直接跳过识别、杜绝噪声幻觉；无需启动第三方软件",
                                            );
                                            ui.end_row();

                                            ui.label(egui::RichText::new("方向校正").size(11.0));
                                            if ui
                                                .add_enabled(
                                                    !is_running_now,
                                                    egui::Checkbox::new(
                                                        &mut self.config.auto_orient_vlm,
                                                        "无旋转标记时四宫格判定方向",
                                                    ),
                                                )
                                                .on_hover_text(
                                                    "仅当视频无旋转元数据时按批次抽样 1 次（非逐条判定）；四宫格交视觉模型挑出正立方向后整批套用；约 ¥0.0005/批，需 DASHSCOPE_API_KEY",
                                                )
                                                .changed()
                                            {
                                                let _ = save_config(&self.config);
                                            }
                                            ui.end_row();

                                            ui.label(egui::RichText::new("显示选项").size(11.0));
                                            ui.horizontal(|ui| {
                                                if ui
                                                    .add_enabled(
                                                        !is_running_now,
                                                        egui::Checkbox::new(
                                                            &mut self.config.deduplicate,
                                                            "智能去重",
                                                        ),
                                                    )
                                                    .changed()
                                                {
                                                    let _ = save_config(&self.config);
                                                }
                                                if ui
                                                    .add_enabled(
                                                        !is_running_now,
                                                        egui::Checkbox::new(
                                                            &mut self.config.show_frame_number,
                                                            "序号",
                                                        ),
                                                    )
                                                    .changed()
                                                {
                                                    let _ = save_config(&self.config);
                                                }
                                                if ui
                                                    .add_enabled(
                                                        !is_running_now,
                                                        egui::Checkbox::new(
                                                            &mut self.config.show_timestamp,
                                                            "时间戳",
                                                        ),
                                                    )
                                                    .changed()
                                                {
                                                    let _ = save_config(&self.config);
                                                }
                                                if ui
                                                    .add_enabled(
                                                        !is_running_now,
                                                        egui::Checkbox::new(
                                                            &mut self.config.show_captions,
                                                            "字幕大意",
                                                        ),
                                                    )
                                                    .on_hover_text(
                                                        "可选（默认关）：常驻 SenseVoice worker 识别后把大字卡片印在图片下方；首次加载模型约 40–80 秒，批量筛素材保持关闭可更快出拼图",
                                                    )
                                                    .changed()
                                                {
                                                    let _ = save_config(&self.config);
                                                }
                                            });
                                            ui.end_row();

                                            ui.label(egui::RichText::new("可选输出").size(11.0));
                                            ui.horizontal(|ui| {
                                                if ui
                                                    .add_enabled(
                                                        !is_running_now,
                                                        egui::Checkbox::new(
                                                            &mut self.config.export_gist_txt,
                                                            "大意文本",
                                                        ),
                                                    )
                                                    .on_hover_text(
                                                        "勾选才额外输出 <片名>_大意.txt，默认不输出",
                                                    )
                                                    .changed()
                                                {
                                                    let _ = save_config(&self.config);
                                                }
                                                if ui
                                                    .add_enabled(
                                                        !is_running_now,
                                                        egui::Checkbox::new(
                                                            &mut self.config.export_srt,
                                                            "字幕 SRT",
                                                        ),
                                                    )
                                                    .on_hover_text(
                                                        "勾选才额外输出 <片名>.zh.srt，默认不输出",
                                                    )
                                                    .changed()
                                                {
                                                    let _ = save_config(&self.config);
                                                }
                                            });
                                            ui.end_row();
                                        });
                                    });
                                }
                            });
                        ui.add_space(8.0);

                        // ====== 4. File list ======
                        egui::Frame::none()
                            .fill(egui::Color32::WHITE)
                            .stroke(egui::Stroke::new(1.0_f32, border_color))
                            .rounding(6.0)
                            .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let arrow = if self.files_open { "▾" } else { "▸" };
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                egui::RichText::new(format!("{} 文件列表", arrow))
                                                    .strong()
                                                    .size(13.0)
                                                    .color(ink),
                                            )
                                            .frame(false),
                                        )
                                        .clicked()
                                    {
                                        self.files_open = !self.files_open;
                                    }
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "共 {} 个 · 完成 {} · 失败 {}",
                                            self.files.len(),
                                            self.success_count,
                                            self.failed_count
                                        ))
                                        .size(10.0)
                                        .color(steel),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add_sized(
                                                    [52.0, 24.0],
                                                    egui::Button::new(
                                                        egui::RichText::new("清空").size(11.0),
                                                    ),
                                                )
                                                .clicked()
                                            {
                                                self.clear_files();
                                            }
                                        },
                                    );
                                });
                                ui.separator();
                                if self.files_open {
                                if self.files.is_empty() {
                                    ui.with_layout(
                                        egui::Layout::top_down(egui::Align::Center),
                                        |ui| {
                                            ui.add_space(14.0);
                                            ui.label(
                                                egui::RichText::new("暂无文件")
                                                    .size(11.0)
                                                    .color(steel),
                                            );
                                            ui.label(
                                                egui::RichText::new(
                                                    "拖放视频或点击上方「添加文件」",
                                                )
                                                .size(10.0)
                                                .color(steel),
                                            );
                                            ui.add_space(14.0);
                                        },
                                    );
                                } else {
                                    egui::ScrollArea::vertical()
                                        .max_height(240.0)
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            let mut open_errors: Vec<String> = Vec::new();
                                            let mut opened: Vec<PathBuf> = Vec::new();
                                            let files_to_remove: Vec<usize> = self
                                                .files
                                                .iter()
                                                .enumerate()
                                                .filter_map(|(i, item)| {
                                                    let name = item
                                                        .path
                                                        .file_name()
                                                        .map(|n| n.to_string_lossy().into_owned())
                                                        .unwrap_or_default();
                                                    let display_name = if name.chars().count() > 38 {
                                                        let short: String =
                                                            name.chars().take(37).collect();
                                                        format!("{}…", short)
                                                    } else {
                                                        name.clone()
                                                    };
                                                    let (status_text, status_color) =
                                                        if self.active_items.contains(&i) {
                                                            ("◉", cobalt)
                                                        } else if item.processed {
                                                            if item.success {
                                                                ("✓", fern)
                                                            } else {
                                                                ("✗", red)
                                                            }
                                                        } else {
                                                            ("○", steel)
                                                        };
                                                    let mut should_remove = false;
                                                    ui.horizontal(|ui| {
                                                        let status_resp = ui.label(
                                                            egui::RichText::new(status_text)
                                                                .size(13.0)
                                                                .color(status_color),
                                                        );
                                                        if let Some(ref err) = item.error {
                                                            status_resp.on_hover_text(err);
                                                        }
                                                        ui.add_space(4.0);
                                                        ui.label(
                                                            egui::RichText::new(display_name)
                                                                .size(13.0)
                                                                .color(ink),
                                                        );
                                                        if let Some(sec) = item.elapsed_sec {
                                                            ui.add_space(8.0);
                                                            ui.label(
                                                                egui::RichText::new(format!(
                                                                    "{:.1}s",
                                                                    sec
                                                                ))
                                                                .size(10.5)
                                                                .color(steel),
                                                            );
                                                        }
                                                        ui.with_layout(
                                                            egui::Layout::right_to_left(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                if ui
                                                                    .add_sized(
                                                                        [22.0, 22.0],
                                                                        egui::Button::new(
                                                                            egui::RichText::new(
                                                                                "×",
                                                                            )
                                                                            .size(14.0)
                                                                            .color(red),
                                                                        )
                                                                        .frame(false),
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    should_remove = true;
                                                                }
                                                                if item.processed && item.success {
                                                                    if let Some(ref out) =
                                                                        item.output_path
                                                                    {
                                                                        if ui
                                                                            .add_sized(
                                                                                [42.0, 22.0],
                                                                                egui::Button::new(
                                                                                    egui::RichText::new(
                                                                                        "打开",
                                                                                    )
                                                                                    .size(10.0)
                                                                                    .color(
                                                                                        cobalt,
                                                                                    ),
                                                                                ),
                                                                            )
                                                                            .clicked()
                                                                        {
                                                            match open_in_system(out) {
                                                                Ok(()) => {
                                                                    opened.push(out.clone())
                                                                }
                                                                Err(e) => open_errors.push(
                                                                    format!(
                                                                        "打开结果失败: {}",
                                                                        e
                                                                    ),
                                                                ),
                                                            }
                                                                        }
                                                                    }
                                                                }
                                                            },
                                                        );
                                                    });
                                                    ui.add_space(2.0);
                                                    ui.separator();
                                                    if should_remove {
                                                        Some(i)
                                                    } else {
                                                        None
                                                    }
                                                })
                                                .collect();
                                            for i in files_to_remove.into_iter().rev() {
                                                self.files.remove(i);
                                            }
                                            for p in opened {
                                                self.log(&format!("已打开: {}", p.display()));
                                            }
                                            for msg in open_errors {
                                                self.log(&msg);
                                            }
                                        });
                                }
                                }
                            });
                        ui.add_space(8.0);

                        // ====== 5. Collapsible log ======
                        if !self.log_messages.is_empty() || is_running_now || self.transcribing {
                            egui::Frame::none()
                                .fill(egui::Color32::WHITE)
                                .stroke(egui::Stroke::new(1.0_f32, border_color))
                                .rounding(6.0)
                                .inner_margin(egui::Margin::symmetric(12.0, 6.0))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let arrow = if self.log_open { "▾" } else { "▸" };
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    egui::RichText::new(format!("{} 日志", arrow))
                                                        .size(11.0)
                                                        .color(steel),
                                                )
                                                .frame(false),
                                            )
                                            .clicked()
                                        {
                                            self.log_open = !self.log_open;
                                        }
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui
                                                    .add_sized(
                                                        [48.0, 20.0],
                                                        egui::Button::new(
                                                            egui::RichText::new("清空").size(10.0),
                                                        ),
                                                    )
                                                    .clicked()
                                                {
                                                    self.log_messages.clear();
                                                }
                                                if ui
                                                    .add_sized(
                                                        [62.0, 20.0],
                                                        egui::Button::new(
                                                            egui::RichText::new(
                                                                if self.log_follow {
                                                                    "跟随: 开"
                                                                } else {
                                                                    "跟随: 关"
                                                                },
                                                            )
                                                            .size(10.0),
                                                        ),
                                                    )
                                                    .on_hover_text(
                                                        "开启时始终显示最新日志（含每条耗时与完成汇总）；关闭后可自由向上翻看",
                                                    )
                                                    .clicked()
                                                {
                                                    self.log_follow = !self.log_follow;
                                                }
                                            },
                                        );
                                    });
                                    if self.log_open {
                                        // 标准分区：跟随开启时只画最近 14 行（220px 内恰好排满，
                                        // 无须任何滚动偏移）；关闭时再用 ScrollArea 显示全部历史供翻看。
                                        if self.log_follow {
                                            for msg in self.log_messages.iter().rev().take(14).rev() {
                                                ui.label(
                                                    egui::RichText::new(msg)
                                                        .size(10.0)
                                                        .color(steel),
                                                );
                                            }
                                        } else {
                                            egui::ScrollArea::vertical()
                                                .max_height(220.0)
                                                .auto_shrink([false, false])
                                                .show(ui, |ui| {
                                                    for msg in &self.log_messages {
                                                        ui.label(
                                                            egui::RichText::new(msg)
                                                                .size(10.0)
                                                                .color(steel),
                                                        );
                                                    }
                                                });
                                        }
                                    }
                                });
                        }
                        ui.add_space(6.0);
                    });
                });
        });

        self.render_asr_advanced(ctx);
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
}

fn main() -> Result<(), eframe::Error> {
    simplelog::TermLogger::init(
        simplelog::LevelFilter::Warn,
        simplelog::Config::default(),
        simplelog::TerminalMode::Mixed,
        simplelog::ColorChoice::Auto,
    )
    .ok();

    let icon_bytes = include_bytes!("../app_icon.png");

    let icon_data = image::load_from_memory(icon_bytes).ok().map(|img| {
        let rgba = img.to_rgba8();
        let (width, height) = rgba.dimensions();
        egui::IconData {
            rgba: rgba.into_raw(),
            width,
            height,
        }
    });

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([880.0, 720.0])
        .with_min_inner_size([640.0, 520.0]);
    if let Some(icon) = icon_data {
        viewport = viewport.with_icon(icon);
    }

    eframe::run_native(
        "星TAP 视频连环画摘要",
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(|cc| Ok(Box::new(VideoStoryboardApp::new(cc)))),
    )
}
