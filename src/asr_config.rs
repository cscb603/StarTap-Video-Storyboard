//! 手动 ASR 运行时覆盖配置（GUI 隐藏面板保存，GUI / CLI / MCP 共用）。
//! 仅在自动发现（App 内自包含 → 递归扫描本机 SmartSub）失效时才需要填写。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AsrConfig {
    /// node 二进制路径
    pub node: Option<String>,
    /// sherpa/native/darwin-arm64 目录（其 ../.. 下须有 vendor/ 与 vad/）
    pub sherpa_lib_dir: Option<String>,
    /// paraformer-zh 模型目录（含 model.int8.onnx 与 tokens.txt）
    pub asr_model: Option<String>,
    /// silero_vad.onnx 文件路径
    pub vad_model: Option<String>,
    /// 带 FunASR 的 Python 解释器（SenseVoice 回退用）
    pub python: Option<String>,
    /// auto | paraformer | sensevoice
    pub backend: Option<String>,
}

impl AsrConfig {
    pub fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("com.xtap.video-storyboard").join("asr_config.json"))
    }

    pub fn load() -> Self {
        let Some(p) = Self::path() else {
            return Self::default();
        };
        let Ok(text) = std::fs::read_to_string(&p) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) -> Result<PathBuf, String> {
        let p = Self::path().ok_or_else(|| "无法确定系统配置目录".to_string())?;
        let dir = p.parent().ok_or_else(|| "无效配置路径".to_string())?;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&p, text).map_err(|e| e.to_string())?;
        Ok(p)
    }

    /// 把已保存的手工路径注入当前进程环境变量；空值不覆盖已有环境变量。
    pub fn apply(&self) {
        let put = |key: &str, val: &Option<String>| {
            if let Some(v) = val.as_deref() {
                let v = v.trim();
                if !v.is_empty() {
                    // 归一化 macOS 拖拽路径可能的 file:// 前缀与末尾换行
                    let v = v
                        .strip_prefix("file://")
                        .unwrap_or(v)
                        .trim_end_matches('\n');
                    std::env::set_var(key, v);
                }
            }
        };
        put("STORYBOARD_NODE", &self.node);
        put("STORYBOARD_SHERPA_LIB_DIR", &self.sherpa_lib_dir);
        put("STORYBOARD_ASR_MODEL", &self.asr_model);
        put("STORYBOARD_VAD_MODEL", &self.vad_model);
        put("STORYBOARD_PYTHON", &self.python);
        put("STORYBOARD_ASR_BACKEND", &self.backend);
    }

    /// 清空手工配置时同步移除进程内已注入的环境变量，恢复自动发现
    pub fn clear_env() {
        for key in [
            "STORYBOARD_NODE",
            "STORYBOARD_SHERPA_LIB_DIR",
            "STORYBOARD_ASR_MODEL",
            "STORYBOARD_VAD_MODEL",
            "STORYBOARD_PYTHON",
            "STORYBOARD_ASR_BACKEND",
        ] {
            std::env::remove_var(key);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.node.is_none()
            && self.sherpa_lib_dir.is_none()
            && self.asr_model.is_none()
            && self.vad_model.is_none()
            && self.python.is_none()
            && self.backend.is_none()
    }
}

/// 进程启动后调用一次，使 GUI / CLI / MCP 共用同一份手工配置
pub fn load_and_apply() -> AsrConfig {
    let cfg = AsrConfig::load();
    cfg.apply();
    cfg
}
