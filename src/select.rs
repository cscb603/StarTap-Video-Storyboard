//! 精选归集（V1.2.1）：按保留的连环画缩略图，把对应原始视频「移动」到独立精选文件夹。
//!
//! 流程（最少步骤）：
//! 1) 批处理完成后自动在输出目录写 `_源视频映射.json`（缩略图文件名 → 原视频绝对路径）；
//! 2) 用户在资源管理器打开输出目录，按缩略图删掉不要的，只留想要的；
//! 3) 点一次「精选归集」按钮 → 只移动保留缩略图对应的原始视频，不复制、不占额外空间。
//!
//! 安全：绝不覆盖目标同名文件；源视频已不存在则跳过并报告；跨盘自动回退「复制+校验+删源」。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const MAP_FILE_NAME: &str = "_源视频映射.json";
pub const COLLAGE_SUFFIX: &str = "_连环画摘要.jpg";
pub const SELECT_FOLDER_NAME: &str = "精选";

#[derive(Debug, Serialize, Deserialize)]
pub struct SourceMap {
    #[serde(default = "schema_one")]
    pub schema_version: u32,
    #[serde(default)]
    /// 缩略图文件名（不含目录） → 源视频绝对路径
    pub items: BTreeMap<String, String>,
}

fn schema_one() -> u32 {
    1
}

impl Default for SourceMap {
    fn default() -> Self {
        Self {
            schema_version: 1,
            items: BTreeMap::new(),
        }
    }
}

impl SourceMap {
    pub fn load(output_dir: &Path) -> Self {
        let path = output_dir.join(MAP_FILE_NAME);
        fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<SourceMap>(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, output_dir: &Path) -> Result<()> {
        fs::create_dir_all(output_dir)?;
        let path = output_dir.join(MAP_FILE_NAME);
        let text = serde_json::to_string_pretty(self)?;
        // 映射文件很小，直接覆盖写；偶发文件锁重试一次
        if let Err(e) = fs::write(&path, &text) {
            std::thread::sleep(std::time::Duration::from_millis(80));
            fs::write(&path, text).with_context(|| format!("写入映射失败: {}", e))?;
        }
        Ok(())
    }

    pub fn insert(&mut self, jpg: &Path, video: &Path) {
        if let Some(name) = jpg.file_name().and_then(|s| s.to_str()) {
            if !name.is_empty() {
                let clean = strip_verbatim(video);
                self.items
                    .insert(name.to_string(), clean.to_string_lossy().into_owned());
            }
        }
    }

    /// 推断本次批次原始视频所在的共同目录（用于默认精选目录）
    pub fn common_source_dir(&self) -> Option<PathBuf> {
        let paths: Vec<PathBuf> = self
            .items
            .values()
            .filter_map(|s| {
                let p = PathBuf::from(s);
                p.is_absolute().then_some(p)
            })
            .collect();
        common_parent(&paths)
    }
}

/// Windows `canonicalize()` 会加 `\\?\` verbatim 前缀，映射落盘与展示时去掉
fn strip_verbatim(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// 一组绝对路径的最长公共父目录
fn common_parent(paths: &[PathBuf]) -> Option<PathBuf> {
    let first = paths.first()?;
    let mut common: Vec<Component> = first.parent()?.components().collect();
    for p in paths.iter().skip(1) {
        let cur: Vec<Component> = p.parent()?.components().collect();
        let n = common.len().min(cur.len());
        let mut keep = 0;
        for (a, b) in common.iter().zip(cur.iter()).take(n) {
            if a == b {
                keep += 1;
            } else {
                break;
            }
        }
        common.truncate(keep);
    }
    let out: PathBuf = common.iter().collect();
    (!out.as_os_str().is_empty()).then_some(out)
}

#[derive(Debug, Default, Serialize)]
pub struct CollectReport {
    pub dest_dir: PathBuf,
    pub kept_thumbnails: usize,
    pub moved: usize,
    pub dry_run: bool,
    #[serde(default)]
    pub skipped_missing_source: Vec<String>,
    #[serde(default)]
    pub skipped_dest_exists: Vec<String>,
    #[serde(default)]
    pub skipped_unmapped: Vec<String>,
    #[serde(default)]
    pub errors: Vec<String>,
}

impl CollectReport {
    pub fn summary_line(&self) -> String {
        let action = if self.dry_run {
            "预计移动"
        } else {
            "已移动"
        };
        let mut parts = vec![format!("{}{} 个原视频", action, self.moved)];
        if !self.skipped_missing_source.is_empty() {
            parts.push(format!(
                "源已不存在 {} 个",
                self.skipped_missing_source.len()
            ));
        }
        if !self.skipped_dest_exists.is_empty() {
            parts.push(format!(
                "精选中已存在 {} 个",
                self.skipped_dest_exists.len()
            ));
        }
        if !self.skipped_unmapped.is_empty() {
            parts.push(format!("无映射 {} 个", self.skipped_unmapped.len()));
        }
        if !self.errors.is_empty() {
            parts.push(format!("失败 {} 个", self.errors.len()));
        }
        parts.join(" · ")
    }
}

/// 扫描输出目录中保留的缩略图（顶层 `*_连环画摘要.jpg`）
pub fn list_kept_thumbnails(thumb_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(thumb_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.ends_with(COLLAGE_SUFFIX))
                    .unwrap_or(false)
            {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// 默认精选目录 = 原视频共同目录/精选
pub fn default_dest_dir(thumb_dir: &Path, map: &SourceMap) -> PathBuf {
    map.common_source_dir()
        .map(|d| d.join(SELECT_FOLDER_NAME))
        .unwrap_or_else(|| thumb_dir.join(SELECT_FOLDER_NAME))
}

/// 归集：把「仍保留缩略图」对应的原视频移动到 dest_dir。
/// dest_dir 为 None 时自动取默认精选目录。
pub fn collect_selected(
    thumb_dir: &Path,
    dest_dir: Option<PathBuf>,
    dry_run: bool,
) -> Result<CollectReport> {
    let thumb_dir = strip_verbatim(
        &thumb_dir
            .canonicalize()
            .with_context(|| format!("缩略图目录不存在: {}", thumb_dir.display()))?,
    );
    let map = SourceMap::load(&thumb_dir);
    let dest = dest_dir.unwrap_or_else(|| default_dest_dir(&thumb_dir, &map));
    let mut report = CollectReport {
        dest_dir: dest.clone(),
        dry_run,
        ..Default::default()
    };
    let kept = list_kept_thumbnails(&thumb_dir);
    report.kept_thumbnails = kept.len();
    if kept.is_empty() {
        return Ok(report);
    }
    if !dry_run {
        fs::create_dir_all(&dest)
            .with_context(|| format!("无法创建精选目录: {}", dest.display()))?;
    }

    for jpg in kept {
        let name = jpg
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let Some(src_str) = map.items.get(&name) else {
            report.skipped_unmapped.push(name);
            continue;
        };
        let src = PathBuf::from(src_str);
        if !src.is_file() {
            report.skipped_missing_source.push(name);
            continue;
        }
        let Some(file_name) = src.file_name().map(|n| n.to_os_string()) else {
            report.skipped_unmapped.push(name);
            continue;
        };
        let dst = dest.join(&file_name);
        if dst.exists() {
            // 绝不覆盖已有文件
            report
                .skipped_dest_exists
                .push(file_name.to_string_lossy().into_owned());
            continue;
        }
        if dry_run {
            report.moved += 1;
            continue;
        }
        match move_file(&src, &dst) {
            Ok(()) => report.moved += 1,
            Err(e) => report
                .errors
                .push(format!("{}: {}", file_name.to_string_lossy(), e)),
        }
    }
    Ok(report)
}

/// 优先原子 rename；跨卷失败时 copy + 大小校验 + 删源（不会留下双份）
fn move_file(src: &Path, dst: &Path) -> Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let src_size = fs::metadata(src)?.len();
    fs::copy(src, dst).with_context(|| format!("复制失败: {}", src.display()))?;
    let dst_size = fs::metadata(dst)?.len();
    if dst_size != src_size {
        let _ = fs::remove_file(dst);
        anyhow::bail!("复制校验不一致（{} != {}）", dst_size, src_size);
    }
    fs::remove_file(src).with_context(|| format!("删除源文件失败: {}", src.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(tag: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("storyboard_select_{}_{}", tag, n));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn collect_moves_only_kept_videos() {
        let root = tmp_dir("basic");
        let orig = root.join("原片");
        let out = root.join("缩略图");
        fs::create_dir_all(&orig).unwrap();
        fs::create_dir_all(&out).unwrap();
        for name in ["A.mp4", "B.mp4", "C.mp4"] {
            fs::write(orig.join(name), b"video-bytes").unwrap();
        }
        let mut map = SourceMap::default();
        for name in ["A", "B", "C"] {
            map.insert(
                &out.join(format!("{}{}", name, COLLAGE_SUFFIX)),
                &orig.join(format!("{}.mp4", name)),
            );
        }
        map.save(&out).unwrap();

        // 用户删掉 B、C 的缩略图，只保留 A
        fs::write(out.join(format!("A{}", COLLAGE_SUFFIX)), b"jpg").unwrap();

        let dry = collect_selected(&out, None, true).unwrap();
        assert_eq!(dry.moved, 1);
        assert_eq!(dry.dest_dir, orig.join(SELECT_FOLDER_NAME));
        assert!(orig.join("A.mp4").exists()); // dry-run 不动文件

        let report = collect_selected(&out, None, false).unwrap();
        assert_eq!(report.moved, 1);
        assert_eq!(report.dest_dir, orig.join(SELECT_FOLDER_NAME));
        assert!(!orig.join("A.mp4").exists()); // 已移动走
        assert!(orig.join("B.mp4").exists());
        assert!(orig.join("C.mp4").exists());
        assert!(orig.join(SELECT_FOLDER_NAME).join("A.mp4").exists());
        assert_eq!(report.kept_thumbnails, 1);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn collect_never_overwrites_and_dry_run_is_readonly() {
        let root = tmp_dir("safe");
        let orig = root.join("原片");
        let out = root.join("缩略图");
        let dest = root.join("精选");
        fs::create_dir_all(&orig).unwrap();
        fs::create_dir_all(&out).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(orig.join("A.mp4"), b"new").unwrap();
        fs::write(dest.join("A.mp4"), b"existing").unwrap();
        fs::write(out.join(format!("A{}", COLLAGE_SUFFIX)), b"jpg").unwrap();
        let mut map = SourceMap::default();
        map.insert(
            &out.join(format!("A{}", COLLAGE_SUFFIX)),
            &orig.join("A.mp4"),
        );
        map.save(&out).unwrap();

        let dry = collect_selected(&out, Some(dest.clone()), true).unwrap();
        assert_eq!(dry.moved, 0);
        assert_eq!(dry.skipped_dest_exists.len(), 1); // 目标已存在，dry-run 同样跳过
        assert!(orig.join("A.mp4").exists());

        let real = collect_selected(&out, Some(dest.clone()), false).unwrap();
        assert_eq!(real.moved, 0);
        assert_eq!(real.skipped_dest_exists.len(), 1);
        assert_eq!(fs::read(dest.join("A.mp4")).unwrap(), b"existing");
        assert_eq!(fs::read(orig.join("A.mp4")).unwrap(), b"new");
        fs::remove_dir_all(&root).unwrap();
    }
}
