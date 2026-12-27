//! 常驻 ASR worker 客户端（VAD 硬门控 + 双后端择优，一次加载、JSONL 批量通信）。
//! 1) sensevoice-int8：node + sherpa-onnx 原生库 + SenseVoiceSmall INT8（默认，抗噪声幻觉、带标点，冷启 ~2.6s）；
//! 2) paraformer-int8：同运行时 + paraformer-zh INT8（旧快速模型，可通过 STORYBOARD_ASR_BACKEND 指定）；
//! 3) sensevoice：Python + FunASR SenseVoiceSmall + FSMN VAD（多语种高质量回退）。
//!
//! VAD 前置：Silero VAD 百毫秒级扫一遍，无语音段直接跳过 ASR；只把语音段送进识别器。
//! 零 SmartSub daemon / 零重复进程启动，Windows 下所有子进程统一 CREATE_NO_WINDOW。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsrSegment {
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsrItem {
    pub text: String,
    pub segments: Vec<AsrSegment>,
}

/// Rust 侧幻觉兜底过滤（覆盖 Python 回退后端）：
/// 无语音时 CTC/Encoder-Decoder 模型可能吐出「被告被告原告的的的的的个的证证据据…」
/// 这类高重复字符序列；正常中文语句字符种类丰富，不会命中高重复特征。
fn is_hallucination(text: &str) -> bool {
    let plain: Vec<char> = text.chars().filter(|c| c.is_alphanumeric()).collect();
    let n = plain.len();
    if n < 2 {
        return true;
    }
    let mut uniq = HashSet::new();
    let mut freq: HashMap<char, usize> = HashMap::new();
    for c in &plain {
        uniq.insert(*c);
        *freq.entry(*c).or_insert(0) += 1;
    }
    let max_char = freq.values().copied().max().unwrap_or(0);
    if n >= 8 && uniq.len() * 100 < n * 30 {
        return true;
    }
    if n >= 10 && max_char * 100 >= n * 35 {
        return true;
    }
    if n >= 8 {
        let mut bi: HashMap<(char, char), usize> = HashMap::new();
        for w in plain.windows(2) {
            *bi.entry((w[0], w[1])).or_insert(0) += 1;
        }
        let max_bi = bi.values().copied().max().unwrap_or(0);
        if max_bi * 100 >= (n - 1) * 20 {
            return true;
        }
    }
    false
}

impl AsrItem {
    /// 过滤整条与逐段幻觉文本，保证 GUI/CLI/MCP 所有入口一致
    pub fn sanitize(&mut self) {
        if is_hallucination(&self.text) {
            self.text.clear();
            self.segments.clear();
            return;
        }
        self.segments.retain_mut(|s| !is_hallucination(&s.text));
    }

    /// 生成标准 SRT（段级毫秒时间码，与拼图逐帧 pts_time 对齐）
    pub fn to_srt(&self) -> String {
        let mut out = String::new();
        for (i, s) in self.segments.iter().enumerate() {
            if s.text.trim().is_empty() {
                continue;
            }
            out.push_str(&format!(
                "{}\n{} --> {}\n{}\n\n",
                i + 1,
                ms_to_srt(s.start_ms),
                ms_to_srt(s.end_ms),
                s.text.trim()
            ));
        }
        out
    }
}

fn ms_to_srt(ms: i64) -> String {
    let ms = ms.max(0);
    let h = ms / 3_600_000;
    let m = (ms % 3_600_000) / 60_000;
    let s = (ms % 60_000) / 1000;
    let rem = ms % 1000;
    format!("{:02}:{:02}:{:02},{:03}", h, m, s, rem)
}

pub struct AsrWorker {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr_lines: std::sync::Arc<tokio::sync::Mutex<Vec<String>>>,
}

impl AsrWorker {
    /// 超时/出错重建 worker 时立即杀掉卡死的子进程，否则残留占满 CPU 与内存
    pub fn kill(&mut self) {
        let _ = self._child.start_kill();
    }

    /// 取最近的错误行供 GUI 日志显示
    pub async fn stderr_tail(&self) -> String {
        let guard = self.stderr_lines.lock().await;
        guard
            .iter()
            .rev()
            .take(6)
            .rev()
            .cloned()
            .collect::<Vec<_>>()
            .join(" | ")
    }
}

impl Drop for AsrWorker {
    fn drop(&mut self) {
        self.kill();
    }
}

/// 按字节读一行并容错解码：C 扩展偶发往 stdout 吐非 UTF-8 字节时，
/// 不再让整个常驻 worker 判死（Windows 无 PYTHONIOENCODING 时尤其关键）。
async fn read_line_lossy<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<String>> {
    buf.clear();
    let n = reader.read_until(b'\n', buf).await?;
    if n == 0 {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(buf).into_owned()))
}

impl AsrWorker {
    /// on_log 把 worker 启动与错误原因透传到 GUI 日志（Windows GUI 无控制台，eprintln 会被丢弃）
    pub async fn start<F: Fn(String)>(on_log: F) -> Option<Self> {
        crate::asr_config::load_and_apply();
        let Some(spec) = find_worker() else {
            on_log(format!(
                "ASR worker 不可用：未找到 paraformer-int8 或 sensevoice 运行环境。{}",
                asr_diagnostics()
            ));
            return None;
        };
        on_log(format!(
            "ASR worker [{}]: {} {}",
            spec.kind,
            spec.program.display(),
            spec.script.display()
        ));
        let mut cmd = Command::new(&spec.program);
        cmd.arg(&spec.script);
        // 只给 JS 后端注入 sherpa 路径与选中的模型类型；
        // 否则会把 INT8 目录误传给 Python FunASR，或把 paraformer 覆盖掉 sensevoice。
        if matches!(spec.kind, "paraformer-int8" | "sensevoice-int8") {
            if let Some(dir) = sherpa_lib_dir() {
                cmd.env("STORYBOARD_SHERPA_LIB_DIR", dir);
            }
            if let Some(dir) = &spec.model_dir {
                cmd.env("STORYBOARD_ASR_MODEL", dir);
            }
            if let Some(mtype) = spec.model_type {
                cmd.env("STORYBOARD_ASR_MODEL_TYPE", mtype);
            }
            if let Some(vad) = vad_model_file() {
                cmd.env("STORYBOARD_VAD_MODEL", vad);
            }
        }
        cmd
            // GUI 由 Explorer 启动，不会继承开发环境的 UTF-8 变量；
            // 显式锁定 Python stdout UTF-8，避免中文 JSON 以 GBK 输出。
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUTF8", "1")
            .env("MODELSCOPE_OFFLINE", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                on_log(format!("ASR worker 启动失败: {}", e));
                return None;
            }
        };
        let stdin = child.stdin.take()?;
        let stdout = BufReader::new(child.stdout.take()?);
        // 转发 worker 错误输出到 CLI stderr 并缓存最近 40 行；
        // GUI 无控制台，启动/握手失败时由调用方把缓存行写入界面日志。
        let stderr_lines: std::sync::Arc<tokio::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        if let Some(stderr) = child.stderr.take() {
            let sink = stderr_lines.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut buf = Vec::new();
                while let Ok(Some(line)) = read_line_lossy(&mut reader, &mut buf).await {
                    let line = line.trim_end().to_string();
                    if line.contains("[asr_worker]")
                        || line.to_lowercase().contains("error")
                        || line.to_lowercase().contains("traceback")
                    {
                        eprintln!("[asr_worker] {}", line);
                        let mut guard = sink.lock().await;
                        guard.push(line);
                        if guard.len() > 40 {
                            guard.remove(0);
                        }
                    }
                }
            });
        }
        let mut worker = Self {
            _child: child,
            stdin,
            stdout,
            stderr_lines,
        };
        let mut buf = Vec::new();
        let ready = tokio::time::timeout(Duration::from_secs(150), async {
            for _ in 0..16 {
                match read_line_lossy(&mut worker.stdout, &mut buf).await {
                    Ok(Some(line)) if line.contains("\"ready\"") => return true,
                    Ok(Some(_)) => continue,
                    _ => return false,
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        if !ready {
            let tail = worker.stderr_tail().await;
            on_log(format!(
                "ASR worker 未返回 ready（模型加载失败或进程退出）{}",
                if tail.is_empty() {
                    String::new()
                } else {
                    format!(": {}", tail)
                }
            ));
            return None;
        }
        Some(worker)
    }

    pub async fn transcribe_batch(&mut self, wavs: &[PathBuf]) -> Result<Vec<AsrItem>> {
        if wavs.is_empty() {
            return Ok(Vec::new());
        }
        let paths: Vec<String> = wavs
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        let req = serde_json::json!({"wavs": paths, "language": "auto"});
        self.stdin
            .write_all(format!("{}\n", req).as_bytes())
            .await?;
        self.stdin.flush().await?;
        let mut buf = Vec::new();
        // V1.1.6 T3：按分片长度设超时，单片失败不牵连整批
        let timeout_secs = (60 + wavs.len() as u64 * 20).clamp(60, 400);
        let resp: serde_json::Value =
            tokio::time::timeout(Duration::from_secs(timeout_secs), async {
                loop {
                    match read_line_lossy(&mut self.stdout, &mut buf).await {
                        Ok(Some(line)) => {
                            let t = line.trim();
                            if t.is_empty() {
                                continue;
                            }
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
                                return Some(v);
                            }
                            let preview: String = t.chars().take(160).collect();
                            log::warn!("[asr_worker] 忽略非 JSON 输出: {}", preview);
                        }
                        _ => return None,
                    }
                }
            })
            .await
            .context("ASR worker 分片超时")?
            .context("ASR worker 已退出")?;
        let items = resp
            .get("results")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(items.len());
        for v in items {
            let mut item = serde_json::from_value(v).unwrap_or(AsrItem {
                text: String::new(),
                segments: Vec::new(),
            });
            item.sanitize();
            out.push(item);
        }
        Ok(out)
    }
}

struct WorkerSpec {
    program: PathBuf,
    script: PathBuf,
    kind: &'static str,
    /// 选中的 sherpa INT8 模型目录（仅 JS 后端使用）
    model_dir: Option<PathBuf>,
    /// 传给 JS worker 的模型类型（sensevoice | paraformer）
    model_type: Option<&'static str>,
}

/// 常驻 ASR 后端优先级（本机实测，见 2026-12-25/26 对比报告）：
/// 1) sensevoice-int8（默认）：node + sherpa-onnx 原生 + SenseVoiceSmall INT8
///    冷启 2.6s / 推理 ~1s，带标点、数字规范化，纯水流噪声无幻觉；
/// 2) paraformer-int8：同运行时 + paraformer-zh INT8，更快但环境音易幻觉；
/// 3) sensevoice：FunASR Python + FSMN VAD（冷启 ~121s，多语种回退）。
///
/// 三者统一经过 Silero VAD 硬门控（17.9s 音频 ~157ms，114x 实时）：
/// 无语音段直接跳过识别，有语音只裁剪语音段送 ASR。
/// 可用 STORYBOARD_ASR_BACKEND=auto|sensevoice-int8|paraformer|sensevoice 指定，
/// 或 GUI 隐藏设置保存。
fn find_worker() -> Option<WorkerSpec> {
    let prefer = std::env::var("STORYBOARD_ASR_BACKEND")
        .unwrap_or_else(|_| "auto".to_string())
        .to_ascii_lowercase();
    let try_python = !matches!(prefer.as_str(), "paraformer" | "sensevoice-int8");
    let try_sherpa = prefer != "sensevoice-python";
    if try_sherpa && sherpa_lib_dir().is_some() && vad_model_file().is_some() {
        if let (Some(node), Some(js)) = (find_node(), find_script_named("asr_worker.js")) {
            let picked = match prefer.as_str() {
                "paraformer" => {
                    paraformer_model_dir().map(|d| (d, "paraformer-int8", "paraformer"))
                }
                "sensevoice" | "sensevoice-int8" => sensevoice_model_dir()
                    .map(|d| (d, "sensevoice-int8", "sensevoice"))
                    .or_else(|| {
                        paraformer_model_dir().map(|d| (d, "paraformer-int8", "paraformer"))
                    }),
                _ => sensevoice_model_dir()
                    .map(|d| (d, "sensevoice-int8", "sensevoice"))
                    .or_else(|| {
                        paraformer_model_dir().map(|d| (d, "paraformer-int8", "paraformer"))
                    }),
            };
            if let Some((model_dir, kind, model_type)) = picked {
                return Some(WorkerSpec {
                    program: node,
                    script: js,
                    kind,
                    model_dir: Some(model_dir),
                    model_type: Some(model_type),
                });
            }
        }
    }
    if try_python {
        if let (Ok(py), Some(ps)) = (find_python(), find_script_named("asr_worker.py")) {
            return Some(WorkerSpec {
                program: py,
                script: ps,
                kind: "sensevoice",
                model_dir: None,
                model_type: None,
            });
        }
    }
    None
}

/// 当前实际会选用的后端摘要（GUI 启动时输出一行，直接确认升级生效）
pub fn asr_backend_summary() -> String {
    match find_worker() {
        Some(spec) => format!(
            "{} ({} + {})",
            spec.kind,
            spec.program.display(),
            spec.script.display()
        ),
        None => "未检测到（本批仅出纯拼图）".to_string(),
    }
}

/// 找不到 worker 或打开隐藏设置时输出逐项诊断，一眼定位缺哪个组件
pub fn asr_diagnostics() -> String {
    let mark = |ok: bool| if ok { "OK" } else { "缺失" };
    let sherpa = sherpa_lib_dir();
    let sv = sensevoice_model_dir();
    let pf = paraformer_model_dir();
    let vad = vad_model_file();
    let js = find_script_named("asr_worker.js");
    let py = find_python().ok().filter(|p| has_funasr(p));
    format!(
        "随包检测: node={} js={} | 本机环境: node={} sherpa={} sensevoice模型={} paraformer模型={} VAD={} python(funasr)={} | 当前后端: {}",
        mark(find_app_node().is_some()),
        mark(js.is_some()),
        find_node()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "无".into()),
        mark(sherpa.is_some()),
        mark(sv.is_some()),
        mark(pf.is_some()),
        mark(vad.is_some()),
        py.map(|p| p.display().to_string())
            .unwrap_or_else(|| "无".into()),
        asr_backend_summary(),
    ) + " | VAD 硬门控已启用（无语音不识别） | 找不到模型时可连点界面右上角「星TAP实验室」3 次打开隐藏设置手动指定路径"
}

fn find_script_named(name: &str) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if name == "asr_worker.py" {
        if let Ok(p) = std::env::var("STORYBOARD_ASR_SCRIPT") {
            candidates.push(PathBuf::from(p));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(name));
        }
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name));
    candidates.into_iter().find(|p| p.is_file())
}

/// App 内自带 node（完全自包含分发的核心）
fn find_app_node() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    #[cfg(target_os = "macos")]
    let names = ["node", "asr/node"];
    #[cfg(not(target_os = "macos"))]
    let names = ["node.exe", "asr/node.exe"];
    names
        .iter()
        .map(|n| exe_dir.join(n))
        .chain(exe_dir.parent().map(|c| c.join("Resources/node")))
        .find(|p| p.is_file())
}

/// Node 运行时：环境变量 → App 内自带 → 系统安装 → WorkBuddy 内置版本（GUI 启动时 PATH 很窄）→ PATH
fn find_node() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("STORYBOARD_NODE") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Some(p) = find_app_node() {
        return Some(p);
    }
    let mut cands = Vec::new();
    #[cfg(target_os = "macos")]
    {
        cands.push(PathBuf::from("/opt/homebrew/bin/node"));
        cands.push(PathBuf::from("/usr/local/bin/node"));
    }
    #[cfg(windows)]
    {
        cands.push(PathBuf::from(r"C:\Program Files\nodejs\node.exe"));
        cands.push(PathBuf::from(r"C:\Program Files (x86)\nodejs\node.exe"));
    }
    let mut homes = Vec::new();
    if let Ok(p) = std::env::var("USERPROFILE") {
        homes.push(PathBuf::from(p));
    }
    if let Some(h) = dirs::home_dir() {
        homes.push(h);
    }
    if let Ok(h) = std::env::var("HOME") {
        homes.push(PathBuf::from(h));
    }
    for home in &homes {
        let mut bases = vec![home.join(".workbuddy/binaries/node/versions")];
        #[cfg(target_os = "macos")]
        bases.push(home.join(".workbuddy/binaries/node/platforms/darwin-arm64/versions"));
        for base in bases {
            if let Ok(entries) = std::fs::read_dir(&base) {
                let mut dirs: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok().map(|x| x.path()))
                    .filter(|p| {
                        p.is_dir()
                            && !p
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .starts_with('.')
                    })
                    .collect();
                dirs.sort();
                dirs.reverse(); // 版本号降序，优先新版
                for d in dirs {
                    #[cfg(target_os = "macos")]
                    cands.push(d.join("bin/node"));
                    #[cfg(not(target_os = "macos"))]
                    cands.push(d.join("node.exe"));
                }
            }
        }
    }
    if let Ok(p) = which::which("node") {
        cands.push(p);
    }
    cands.into_iter().find(|p| p.is_file())
}

/// 有限深度/有限目录数扫描常见位置里的 SmartSub.app / SmartSub（含桌面、下载、外接盘任意子目录）
fn smartsub_extra_roots() -> &'static Vec<PathBuf> {
    static CACHE: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        let mut roots = Vec::new();
        let mut bases = Vec::new();
        #[cfg(target_os = "macos")]
        {
            if let Some(home) = dirs::home_dir() {
                bases.push(home.join("Applications"));
                bases.push(home.join("Desktop"));
                bases.push(home.join("Downloads"));
                bases.push(home.join("Documents"));
            }
            bases.push(PathBuf::from("/Applications"));
            if let Ok(vols) = std::fs::read_dir("/Volumes") {
                for e in vols.flatten() {
                    let p = e.path();
                    if p.is_dir()
                        && p.file_name()
                            .and_then(|s| s.to_str())
                            .map(|s| s != "Macintosh HD")
                            .unwrap_or(true)
                    {
                        bases.push(p);
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            if let Ok(p) = std::env::var("USERPROFILE") {
                let home = PathBuf::from(p);
                bases.push(home.join("AppData/Local/Programs"));
                bases.push(home.join("Desktop"));
                bases.push(home.join("Downloads"));
                bases.push(home.join("Documents"));
            }
            bases.push(PathBuf::from(r"C:\Program Files"));
            bases.push(PathBuf::from(r"C:\Program Files (x86)"));
        }
        for base in bases {
            #[cfg(target_os = "macos")]
            let targets = ["SmartSub.app", "SmartSub"];
            #[cfg(not(target_os = "macos"))]
            let targets = ["SmartSub"];
            for target in targets {
                for app in find_dirs_named(&base, target, 3, 300) {
                    let er = app.join("Contents/Resources/extraResources");
                    let win = app.join("resources/extraResources");
                    for candidate in [er, win] {
                        if candidate.is_dir() && !roots.contains(&candidate) {
                            roots.push(candidate);
                        }
                    }
                }
            }
        }
        roots
    })
}

/// 有限深度目录名搜索，避免扫描大盘卡住 GUI
fn find_dirs_named(
    root: &std::path::Path,
    target: &str,
    max_depth: usize,
    max_dirs: usize,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut visited = 0usize;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let skip = [
        "node_modules",
        ".git",
        ".workbuddy",
        "Library",
        ".Trash",
        "AppData",
        "$RECYCLE.BIN",
    ];
    while let Some((dir, depth)) = stack.pop() {
        if visited >= max_dirs || out.len() >= 6 {
            break;
        }
        visited += 1;
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let name = e.file_name();
            let s = name.to_string_lossy();
            if s.starts_with('.') || skip.contains(&s.as_ref()) {
                continue;
            }
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            if s.eq_ignore_ascii_case(target) {
                out.push(p.clone());
                if out.len() >= 6 {
                    break;
                }
                continue; // 命中 SmartSub 后不再深入其内部
            }
            if depth + 1 < max_depth {
                stack.push((p, depth + 1));
            }
        }
    }
    out
}

fn sherpa_lib_dir() -> Option<PathBuf> {
    let sub = if cfg!(target_os = "macos") {
        "darwin-arm64"
    } else {
        "win-x64"
    };
    let mut cands = Vec::new();
    if let Ok(p) = std::env::var("STORYBOARD_SHERPA_LIB_DIR") {
        cands.push(PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("sherpa/native").join(sub));
            if let Some(contents) = dir.parent() {
                cands.push(contents.join("Frameworks/sherpa/native").join(sub));
            }
        }
    }
    for er in smartsub_extra_roots() {
        cands.push(er.join("sherpa/native").join(sub));
    }
    #[cfg(target_os = "macos")]
    cands.push(PathBuf::from(
        "/Applications/SmartSub.app/Contents/Resources/extraResources/sherpa/native/darwin-arm64",
    ));
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("USERPROFILE") {
            cands.push(PathBuf::from(p).join(
                "AppData/Local/Programs/SmartSub/resources/extraResources/sherpa/native/win-x64",
            ));
        }
        cands.push(PathBuf::from(
            r"C:\Program Files\SmartSub\resources\extraResources\sherpa\native\win-x64",
        ));
    }
    cands.into_iter().find(|d| {
        d.join("sherpa-onnx.node").is_file()
            && d.join("../../vendor/sherpa-onnx.js").is_file()
            && d.join("../../vad/silero_vad.onnx").is_file()
    })
}

fn vad_model_file() -> Option<PathBuf> {
    let mut cands = Vec::new();
    if let Ok(p) = std::env::var("STORYBOARD_VAD_MODEL") {
        cands.push(PathBuf::from(p));
    }
    if let Some(d) = sherpa_lib_dir() {
        cands.push(d.join("../../vad/silero_vad.onnx"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("models/silero_vad.onnx"));
        }
    }
    cands.into_iter().find(|p| p.is_file())
}

fn is_int8_model_dir(dir: &std::path::Path) -> bool {
    dir.join("model.int8.onnx").is_file() && dir.join("tokens.txt").is_file()
}

fn env_asr_model_dir() -> Option<PathBuf> {
    let p = std::env::var("STORYBOARD_ASR_MODEL").ok()?;
    let pb = PathBuf::from(p);
    Some(if pb.is_dir() {
        pb
    } else {
        pb.parent().map(|d| d.to_path_buf()).unwrap_or(pb)
    })
}

fn name_contains(dir: &std::path::Path, needle: &str) -> bool {
    dir.file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase().contains(needle))
        .unwrap_or(false)
}

/// SenseVoiceSmall INT8 模型目录（默认优先：抗噪声幻觉、带标点、数字更准，冷启更快）
fn sensevoice_model_dir() -> Option<PathBuf> {
    let mut cands = Vec::new();
    if let Some(d) = env_asr_model_dir() {
        if name_contains(&d, "sensevoice") {
            cands.push(d);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("models/sensevoice-small"));
        }
    }
    if let Ok(p) = std::env::var("APPDATA") {
        cands.push(PathBuf::from(p).join("smartsub/models/funasr/sensevoice-small"));
    }
    if let Ok(p) = std::env::var("USERPROFILE") {
        let home = PathBuf::from(p);
        cands.push(home.join("AppData/Roaming/smartsub/models/funasr/sensevoice-small"));
        cands.push(home.join("AppData/Local/SmartSub/models/funasr/sensevoice-small"));
    }
    for er in smartsub_extra_roots() {
        cands.push(er.join("models/funasr/sensevoice-small"));
        cands.push(er.join("models/sensevoice-small"));
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = dirs::home_dir() {
        cands
            .push(home.join("Library/Application Support/SmartSub/models/funasr/sensevoice-small"));
    }
    cands.into_iter().find(|d| is_int8_model_dir(d))
}

fn paraformer_model_dir() -> Option<PathBuf> {
    let mut cands = Vec::new();
    if let Some(d) = env_asr_model_dir() {
        if !name_contains(&d, "sensevoice") {
            cands.push(d);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("models/paraformer-zh"));
        }
    }
    // 本机 SmartSub 中文模型实际落在 Roaming/smartsub（小写），必须放在候选里
    if let Ok(p) = std::env::var("APPDATA") {
        cands.push(PathBuf::from(p).join("smartsub/models/funasr/paraformer-zh"));
    }
    if let Ok(p) = std::env::var("USERPROFILE") {
        let home = PathBuf::from(p);
        cands.push(home.join("AppData/Roaming/smartsub/models/funasr/paraformer-zh"));
        cands.push(home.join("AppData/Local/SmartSub/models/funasr/paraformer-zh"));
    }
    for er in smartsub_extra_roots() {
        cands.push(er.join("models/funasr/paraformer-zh"));
        cands.push(er.join("models/paraformer-zh"));
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = dirs::home_dir() {
        cands.push(home.join("Library/Application Support/SmartSub/models/funasr/paraformer-zh"));
    }
    cands.into_iter().find(|d| is_int8_model_dir(d))
}

/// Git Bash / MSYS 的 HOME 形如 `/c/Users/foo`，Windows Rust 的 is_file() 不认；
/// 统一转成 `C:\Users\foo`。
#[cfg(windows)]
fn normalize_home_path(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix('/') {
        let b = rest.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b'/' {
            let drive = b[0].to_ascii_uppercase() as char;
            return PathBuf::from(format!("{}:{}", drive, &rest[1..]).replace('/', "\\"));
        }
    }
    p
}

#[cfg(not(windows))]
fn normalize_home_path(p: PathBuf) -> PathBuf {
    p
}

/// 环境变量 → USERPROFILE/HOMEDRIVE/HOME(含 MSYS) → PATH → 常见安装位；
/// 优先自带 FunASR 的 conda 环境，避免命中无依赖的受管/Store Python。
fn find_python() -> anyhow::Result<PathBuf> {
    if let Ok(p) = std::env::var("STORYBOARD_PYTHON") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Ok(path);
        }
    }
    let mut homes: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("USERPROFILE") {
        homes.push(PathBuf::from(p));
    }
    if let (Ok(d), Ok(p)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
        homes.push(PathBuf::from(format!("{}{}", d, p)));
    }
    if let Some(h) = dirs::home_dir() {
        homes.push(normalize_home_path(h));
    }
    if let Ok(h) = std::env::var("HOME") {
        homes.push(normalize_home_path(PathBuf::from(h)));
    }
    let mut candidates = Vec::new();
    for home in &homes {
        for d in ["miniconda3", "anaconda3", "miniforge3", "micromamba"] {
            candidates.push(home.join(d).join("python.exe"));
            candidates.push(home.join(d).join("bin/python"));
        }
    }
    candidates.push(PathBuf::from(r"C:\Python313\python.exe"));
    candidates.push(PathBuf::from(r"C:\Python312\python.exe"));
    candidates.push(PathBuf::from("/usr/local/bin/python3"));
    if let Ok(p) = which::which("python3") {
        candidates.push(p);
    }
    if let Ok(p) = which::which("python") {
        candidates.push(p);
    }
    let mut first_existing: Option<PathBuf> = None;
    for p in &candidates {
        if !p.is_file() {
            continue;
        }
        if first_existing.is_none() {
            first_existing = Some(p.clone());
        }
        // 优先挑真正装了 funasr 的解释器，避免 GUI 命中无依赖的受管/系统 Python
        // 白等 150 秒握手超时。
        if has_funasr(p) {
            return Ok(p.clone());
        }
    }
    if let Some(p) = first_existing {
        return Ok(p);
    }
    let tried: Vec<String> = candidates
        .iter()
        .take(6)
        .map(|p| p.display().to_string())
        .collect();
    anyhow::bail!(
        "已尝试 {}（以及 PATH）；请设置 STORYBOARD_PYTHON",
        tried.join(" / ")
    )
}

/// 轻量探测解释器是否装了 funasr：只查模块 spec，绝不 import。
/// 实测 `import funasr` 冷启 36.8s（会把 asr-diag / GUI 启动拖死），
/// 而 `importlib.util.find_spec('funasr')` 仅 0.48s，结果一致。
fn has_funasr(python: &std::path::Path) -> bool {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(python);
    cmd.args([
        "-c",
        "import importlib.util,sys; sys.exit(0 if importlib.util.find_spec('funasr') else 1)",
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW：探测解释器绝不弹黑窗
    cmd.status().map(|s| s.success()).unwrap_or(false)
}
