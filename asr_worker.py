#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""星TAP 视频连环画摘要 · 常驻 ASR worker（FunASR SenseVoiceSmall + FSMN VAD）。

一次加载模型、长驻内存、JSONL 批量处理，绕开 SmartSub daemon 调度。
VAD 先切出语音段并裁掉静音，逐段送 SenseVoice，返回段级毫秒时间码，
可直接生成与画面 pts_time 对齐的 SRT（短片也不再每格同一句）。

协议（stdin -> stdout，每行一个 JSON，所有日志走 stderr）：
  in : {"wavs": ["a.wav", "b.wav"], "language": "auto"}
  out: {"results": [{"text": "...", "segments": [{"start_ms":0,"end_ms":1200,"text":"..."}]}]}
"""
import contextlib
import glob
import json
import os
import re
import sys
import tempfile
import time
import wave

PAD_MS = 200
MAX_SEGMENTS = 40


def discover_models():
    """V1.1.6 T5：环境变量 → exe 同目录 models/ → modelscope/hf 缓存 → 常见位置。"""
    exe_dir = os.path.dirname(os.path.abspath(sys.executable))
    app_dir = os.path.dirname(exe_dir)
    sense_candidates = []
    vad_candidates = []

    if os.environ.get("STORYBOARD_ASR_MODEL"):
        sense_candidates.append(os.environ["STORYBOARD_ASR_MODEL"])
    if os.environ.get("STORYBOARD_VAD_MODEL"):
        vad_candidates.append(os.environ["STORYBOARD_VAD_MODEL"])

    for base in (exe_dir, app_dir):
        for sub in ("models/sensevoice", "models/SenseVoiceSmall", "models/asr"):
            sense_candidates.append(os.path.join(base, sub))
        for sub in ("models/fsmn_vad", "models/vad"):
            vad_candidates.append(os.path.join(base, sub))

    home = os.path.expanduser("~")
    cache = os.path.join(home, ".cache", "modelscope", "hub", "models")
    sense_candidates.extend(sorted(glob.glob(os.path.join(cache, "iic", "SenseVoiceSmall*"))))
    sense_candidates.extend(sorted(glob.glob(os.path.join(cache, "**", "SenseVoiceSmall"), recursive=True)))
    vad_candidates.extend(sorted(glob.glob(os.path.join(cache, "iic", "speech_fsmn_vad*"))))
    vad_candidates.extend(sorted(glob.glob(os.path.join(cache, "**", "speech_fsmn_vad*"), recursive=True)))
    # macOS / 旧版 modelscope 缓存直接落在 ~/.cache/modelscope/iic/（无 hub/models 层）
    legacy = os.path.join(home, ".cache", "modelscope", "iic")
    sense_candidates.extend(sorted(glob.glob(os.path.join(legacy, "SenseVoiceSmall*"))))
    vad_candidates.extend(sorted(glob.glob(os.path.join(legacy, "speech_fsmn_vad*"))))
    hf_cache = os.path.join(home, ".cache", "huggingface", "hub")
    sense_candidates.extend(sorted(glob.glob(os.path.join(hf_cache, "models--*SenseVoice*", "snapshots", "*"))))
    sense_candidates.append(r"C:\sensevoice_model")

    sense = next((p for p in sense_candidates if os.path.isdir(p)), None)
    vad = next((p for p in vad_candidates if os.path.isdir(p)), None)
    return sense, vad


def strip_markers(text: str) -> str:
    # SenseVoice 输出的标记与正文连写，需用正则剥离而非 split
    return re.sub(r"<\|[^|]*\|>", "", text).replace("▁", " ").replace("  ", " ").strip()


def read_wav(path: str):
    import numpy as np
    with wave.open(path, "rb") as f:
        sr = f.getframerate()
        ch = f.getnchannels()
        raw = f.readframes(f.getnframes())
        dtype = np.int16 if f.getsampwidth() == 2 else np.float32
    a = np.frombuffer(raw, dtype=dtype).astype(np.float32)
    if ch > 1:
        a = a.reshape(-1, ch).mean(axis=1)
    if sr != 16000:
        n = int(len(a) * 16000 / sr)
        a = np.interp(np.linspace(0, len(a) - 1, n), np.arange(len(a)), a).astype(np.float32)
        sr = 16000
    return a, sr


def write_wav(path: str, audio, sr: int = 16000):
    import numpy as np
    import soundfile as sf
    sf.write(path, np.asarray(audio, dtype=np.float32), sr, subtype="PCM_16")


def parse_segments(vres):
    if not vres:
        return []
    val = vres[0].get("value") or []
    flat = val[0] if val and isinstance(val[0], (list, tuple)) else val
    if len(flat) < 2:
        return []
    return [(int(flat[i]), int(flat[i + 1])) for i in range(0, len(flat) - 1, 2)]


def merge_segments(segs, gap_ms=500, max_count=MAX_SEGMENTS):
    """合并过密/过短的相邻语音段，避免逐段推理次数爆炸。"""
    if not segs:
        return []
    merged = [list(segs[0])]
    for st, en in segs[1:]:
        if st - merged[-1][1] <= gap_ms:
            merged[-1][1] = max(merged[-1][1], en)
        else:
            merged.append([st, en])
    while len(merged) > max_count:
        # 合并间隔最短的一对，直到段数达标
        gaps = [(merged[i + 1][0] - merged[i][1], i) for i in range(len(merged) - 1)]
        _, i = min(gaps)
        merged[i][1] = merged[i + 1][1]
        del merged[i + 1]
    return [(int(a), int(b)) for a, b in merged]


def split_by_energy(audio, sr, win_s=0.5):
    """VAD 无段/单段时按能量起伏给出近似时间码分段（识别输入仍是整条，不分片推理）。"""
    import numpy as np

    win = max(1, int(win_s * sr))
    n = len(audio) // win
    if n < 2:
        return []
    rms = np.sqrt(np.mean(audio[: n * win].reshape(n, win) ** 2, axis=1))
    peak = float(rms.max()) if len(rms) else 0.0
    thr = max(0.008, peak * 0.12)
    active = rms > thr
    segs = []
    st = None
    for i, a in enumerate(active):
        if a and st is None:
            st = i
        elif not a and st is not None:
            if i - st >= 1:
                segs.append((st * win * 1000 // sr, i * win * 1000 // sr))
            st = None
    if st is not None:
        segs.append((st * win * 1000 // sr, len(audio) * 1000 // sr))
    segs = merge_segments(segs, gap_ms=500, max_count=12)
    if len(segs) < 2:
        # 夜市等平稳环境音能量起伏不明显：按时间等分 2~4 段，保证每格有各自的近似大意
        total_ms = max(1, int(len(audio) * 1000 / sr))
        n = min(4, max(2, int(round(total_ms / 2000))))
        step = total_ms // n
        segs = [(i * step, (i + 1) * step if i + 1 < n else total_ms) for i in range(n)]
    return segs


def assign_timed_segments(full, segs):
    """把整条识别文本按字数比例贴回各时间段，得到与 pts_time 对齐的段级时间码。"""
    if not full or not segs:
        return []
    chars = max(1, len(full))
    total_ms = max(1, sum(en - st for st, en in segs))
    pos = 0
    out = []
    for st, en in segs:
        share = max(1, round(chars * (en - st) / total_ms))
        share = min(share, chars - pos)
        if share <= 0:
            break
        out.append({"start_ms": st, "end_ms": en, "text": full[pos:pos + share]})
        pos += share
    return out


def main():
    # Windows 由 Explorer 启动 GUI 时 stdout 默认 GBK，而 Rust 端按 UTF-8 读；
    # 强制 UTF-8 + JSON 纯 ASCII 输出，双保险杜绝 invalid UTF-8。
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass

    t0 = time.perf_counter()
    sense_model, vad_model = discover_models()
    if not sense_model or not vad_model:
        print(
            f"[asr_worker] 模型未找到 sense={sense_model} vad={vad_model}；"
            "请设置 STORYBOARD_ASR_MODEL / STORYBOARD_VAD_MODEL 或放入 exe 同目录 models/",
            file=sys.stderr, flush=True,
        )
        sys.exit(2)

    with contextlib.redirect_stdout(sys.stderr):
        import numpy as np
        from funasr import AutoModel

        vad = AutoModel(model=vad_model, disable_update=True)
        t1 = time.perf_counter()
        # macOS Apple Silicon: Metal(MPS) 加速推理（本机实测 30s 音频 1.47s → 0.56s）；
        # FunASR 在 MPS 不可用时自动回退 CPU，Windows 继续走 CPU。
        sense_device = "mps" if sys.platform == "darwin" else "cpu"
        sense = AutoModel(model=sense_model, device=sense_device, disable_update=True)
        print(f"[asr_worker] vad {t1-t0:.2f}s sense {time.perf_counter()-t1:.2f}s device={sense_device}",
              file=sys.stderr, flush=True)

    print(json.dumps({"ready": True}), flush=True)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            wavs = req.get("wavs") or []
            lang = req.get("language", "auto")
            results = []
            with tempfile.TemporaryDirectory(prefix="storyboard_asr_") as tmp:
                for w in wavs:
                    try:
                        if not os.path.isfile(w):
                            results.append({"text": "", "segments": []})
                            continue
                        with contextlib.redirect_stdout(sys.stderr):
                            audio, sr = read_wav(w)
                            dur_s = len(audio) / max(1, sr)
                            vres = vad.generate(input=w, disable_pbar=True)
                            segs = merge_segments(parse_segments(vres), gap_ms=800)

                            if dur_s <= 30.0:
                                # 短片整条送入以保留上下文（夜市等高噪声场景裁静音会明显降低识别率）；
                                # VAD 无段/单段时再用能量包络给出细分时间码，避免每格字幕都相同。
                                res = sense.generate(
                                    input=w, language=lang, use_itn=False,
                                    vad_model=None, disable_pbar=True,
                                )
                                full = strip_markers(res[0].get("text", "")) if res else ""
                                if len(segs) < 2:
                                    segs = split_by_energy(audio, sr)
                                segs_out = assign_timed_segments(full, segs) if len(segs) >= 2 else (
                                    [{"start_ms": 0, "end_ms": int(dur_s * 1000), "text": full}]
                                    if full else []
                                )
                                results.append({"text": full, "segments": segs_out})
                                continue

                            if not segs:
                                # 高噪声场景 VAD 可能 0 段：保守整条送入，保证不漏识别
                                res = sense.generate(
                                    input=w, language=lang, use_itn=False,
                                    vad_model=None, disable_pbar=True,
                                )
                                full = strip_markers(res[0].get("text", "")) if res else ""
                                segs_out = ([{"start_ms": 0, "end_ms": int(dur_s * 1000),
                                              "text": full}] if full else [])
                                results.append({"text": full, "segments": segs_out})
                                continue

                            # VAD 裁静音拼接成一条后一次推理：保留上下文，识别质量远高于逐短段推理；
                            # 再把文本按字数比例贴回各 VAD 段，得到与 pts_time 对齐的段级毫秒时间码。
                            pieces = []
                            for st, en in segs:
                                a = max(0, int((st - PAD_MS) / 1000.0 * sr))
                                b = min(len(audio), int((en + PAD_MS) / 1000.0 * sr))
                                if b > a:
                                    pieces.append(audio[a:b])
                            if not pieces:
                                results.append({"text": "", "segments": []})
                                continue
                            cut = np.concatenate(pieces)
                            cut_path = os.path.join(tmp, f"cut_{os.path.basename(w)}")
                            write_wav(cut_path, cut, sr)
                            try:
                                res = sense.generate(
                                    input=cut_path, language=lang, use_itn=False,
                                    vad_model=None, disable_pbar=True,
                                )
                                full = strip_markers(res[0].get("text", "")) if res else ""
                            finally:
                                try:
                                    os.remove(cut_path)
                                except OSError:
                                    pass
                            results.append({"text": full, "segments": assign_timed_segments(full, segs)})
                    except Exception as e:
                        print(f"[asr_worker] item error {w}: {e}", file=sys.stderr, flush=True)
                        results.append({"text": "", "segments": []})
            print(json.dumps({"results": results}, ensure_ascii=True), flush=True)
        except Exception as e:
            print(f"[asr_worker] request error: {e}", file=sys.stderr, flush=True)
            print(json.dumps({"results": []}), flush=True)


if __name__ == "__main__":
    main()
