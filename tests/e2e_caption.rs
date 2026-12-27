//! 手动端到端回归：`cargo test --test e2e_caption -- --ignored --nocapture`
//! 依赖本机 SmartSub 3.13.0 + 真素材，平时 cargo test 自动跳过。
use std::path::PathBuf;
use video_storyboard_rs::{AppConfig, CaptureMode, FFmpegTool, VideoProcessor};

#[tokio::test]
#[ignore]
async fn e2e_storyboard_with_caption() {
    let video = PathBuf::from("/Users/xtap/Documents/AI/佳越项目/12月3日.mp4");
    let out =
        PathBuf::from(std::env::var("HOME").unwrap()).join("__scratch__/storyboard-caption-check");
    let cfg = AppConfig {
        capture_mode: CaptureMode::Interval,
        interval_seconds: 4.0,
        thumb_width: 480,
        deduplicate: false,
        show_captions: true,
        export_gist_txt: true,
        export_srt: true,
        ..Default::default()
    };
    assert!(!AppConfig::default().export_gist_txt);
    assert!(!AppConfig::default().export_srt);
    let proc = VideoProcessor::new(cfg, FFmpegTool::new().unwrap());
    let res = proc.process_video(&video, &out).await.unwrap();
    assert!(res.success, "失败: {:?}", res.error);
    println!("OUTPUT={}", res.output_path.display());
    assert!(out.join("12月3日_大意.txt").exists());
    assert!(out.join("12月3日.zh.srt").exists());
}

/// 商业级健壮性回归：静音/平稳噪声/4K 单遍抽帧
/// V1.2.0：旧能量启发式人声预筛已删，人声门控统一由 Silero VAD 在 ASR worker 中完成
#[tokio::test]
#[ignore]
async fn e2e_silent_and_proxy() {
    use video_storyboard_rs::FFmpegTool;
    let ffmpeg = FFmpegTool::new().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let silent = dir.path().join("silent.mp4");
    let noise = dir.path().join("noise.mp4");
    let uhd = dir.path().join("uhd.mp4");

    let run_ff = |args: &[&str]| {
        let s = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(args)
            .status()
            .unwrap();
        assert!(s.success(), "ffmpeg 生成测试素材失败");
    };
    run_ff(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=640x360:r=25",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=16000:cl=mono",
        "-t",
        "4",
        "-shortest",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-c:a",
        "aac",
        silent.to_str().unwrap(),
    ]);
    run_ff(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=640x360:r=25",
        "-f",
        "lavfi",
        "-i",
        "anoisesrc=d=4:c=white:a=0.05",
        "-t",
        "4",
        "-shortest",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-c:a",
        "aac",
        noise.to_str().unwrap(),
    ]);
    run_ff(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=gray:s=3840x2160:r=10",
        "-t",
        "2",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        uhd.to_str().unwrap(),
    ]);

    assert!(silent.exists() && noise.exists(), "测试素材生成成功");

    let info = ffmpeg.get_video_info(&uhd).await.unwrap();
    assert_eq!(info.width, 3840);
    // V1.1.3：取消代理转码，改为单遍解码一次抽帧
    let frames = ffmpeg
        .extract_frames_single_pass(
            &uhd,
            &CaptureMode::Interval,
            info.duration,
            25,
            5.0,
            600,
            600,
            dir.path(),
            false,
        )
        .await
        .unwrap();
    assert!(!frames.is_empty(), "单遍抽帧应产出帧");
    assert!(frames.len() <= 25, "抽帧数应硬封顶");
    println!("VAD + SINGLE-PASS OK, frames={}", frames.len());
}

/// 边界回归：1 秒短视频 + 剧烈抖动/快速切镜视频，均不应崩溃或抽帧爆炸
#[tokio::test]
#[ignore]
async fn e2e_edge_cases() {
    use video_storyboard_rs::FFmpegTool;
    let ffmpeg = FFmpegTool::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let short = dir.path().join("short_1s.mp4");
    let chaotic = dir.path().join("chaotic_15s.mp4");
    let run_ff = |args: &[&str]| {
        let s = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(args)
            .status()
            .unwrap();
        assert!(s.success(), "ffmpeg 生成测试素材失败");
    };
    run_ff(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=640x360:r=25",
        "-t",
        "1",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-an",
        short.to_str().unwrap(),
    ]);
    run_ff(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=640x360:r=25",
        "-vf",
        "hue=h=t*120",
        "-t",
        "15",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-an",
        chaotic.to_str().unwrap(),
    ]);

    let cfg = AppConfig {
        show_captions: false,
        capture_mode: CaptureMode::Scene,
        ..Default::default()
    };
    let proc = VideoProcessor::new(cfg, ffmpeg);
    for v in [&short, &chaotic] {
        let r = proc.process_video(v, dir.path()).await.unwrap();
        assert!(r.success, "边界素材失败 {:?}: {:?}", v, r.error);
        println!("EDGE OK: {} -> {}", v.display(), r.output_path.display());
    }
}
