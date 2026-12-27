#!/usr/bin/env node
// -*- coding: utf-8 -*-
/**
 * 星TAP 视频连环画摘要 · 常驻 ASR worker（sherpa-onnx SenseVoiceSmall int8 优先 + Silero VAD）
 *
 * 复用本机 SmartSub 3.13.0 已下载的中文 INT8 模型与 win-x64 原生库，
 * 零 Python / 零 PyTorch，常驻一次加载，按 ≤4 条分片交错，协议与 asr_worker.py 完全一致：
 *   in : {"wavs": ["a.wav", "b.wav"], "language": "auto"}
 *   out: {"results": [{"text": "...", "segments": [{"start_ms":0,"end_ms":1200,"text":"..."}]}]}
 *
 * V1.1.9 防幻觉：
 *   1) Silero VAD 硬门控：一段人声都没有（例如纯水流/环境音）直接返回空，绝不调用 ASR；
 *   2) 只把 VAD 语音段送进识别器，不再用能量兜底强行造段；
 *   3) 输出幻觉过滤：重复字/重复词过密或字符种类过少的文本一律丢弃。
 */
'use strict';
const fs = require('fs');
const os = require('os');
const path = require('path');

const PAD_MS = 200;
const MAX_SEGMENTS = 40;
const SR = 16000;
const VAD_WINDOW = 512;

function log(msg) {
  process.stderr.write(`[asr_worker] ${msg}\n`);
}

function firstExisting(cands, pred) {
  for (const p of cands) {
    if (!p) continue;
    try {
      if (pred ? pred(p) : fs.existsSync(p)) return p;
    } catch (_) {}
  }
  return null;
}

function hasModelFiles(dir) {
  return fs.existsSync(path.join(dir, 'model.int8.onnx')) && fs.existsSync(path.join(dir, 'tokens.txt'));
}

function envModelDir() {
  const raw = process.env.STORYBOARD_ASR_MODEL;
  if (!raw) return null;
  try {
    return fs.statSync(raw).isDirectory() ? raw : path.dirname(raw);
  } catch (_) {
    return null;
  }
}

function discover() {
  const home = os.homedir();
  const scriptDir = __dirname;
  const appDir = path.dirname(scriptDir); // macOS .app/Contents/MacOS -> Contents
  const envDir = envModelDir();
  const want = (process.env.STORYBOARD_ASR_MODEL_TYPE || '').toLowerCase();
  // 手工模型目录名含 sensevoice 时自动按 SenseVoice 加载，无需另填类型
  const envIsSenseVoice = envDir && /sensevoice/i.test(envDir);
  const envIsParaformer = envDir && /paraformer/i.test(envDir);

  const libDir = firstExisting(
    [
      process.env.STORYBOARD_SHERPA_LIB_DIR,
      path.join(scriptDir, 'sherpa', 'native', process.platform === 'darwin' ? 'darwin-arm64' : 'win-x64'),
      path.join(appDir, 'Frameworks', 'sherpa', 'native', process.platform === 'darwin' ? 'darwin-arm64' : 'win-x64'),
      '/Applications/SmartSub.app/Contents/Resources/extraResources/sherpa/native/darwin-arm64',
      path.join(home, 'AppData', 'Local', 'Programs', 'SmartSub', 'resources', 'extraResources', 'sherpa', 'native', 'win-x64'),
      'C:\\Program Files\\SmartSub\\resources\\extraResources\\sherpa\\native\\win-x64',
    ],
    (p) => fs.existsSync(path.join(p, 'sherpa-onnx.node')) && fs.existsSync(path.join(p, '..', '..', 'vendor', 'sherpa-onnx.js'))
  );

  const senseVoiceCands = [
    envIsSenseVoice ? envDir : null,
    want === 'sensevoice' || want === 'sensevoice-int8' ? envDir : null,
    path.join(scriptDir, 'models', 'sensevoice-small'),
    path.join(appDir, 'Resources', 'models', 'sensevoice-small'),
    path.join(home, 'Library', 'Application Support', 'SmartSub', 'models', 'funasr', 'sensevoice-small'),
    path.join(home, 'AppData', 'Roaming', 'smartsub', 'models', 'funasr', 'sensevoice-small'),
    path.join(home, 'AppData', 'Local', 'SmartSub', 'models', 'funasr', 'sensevoice-small'),
    'C:\\Program Files\\SmartSub\\resources\\extraResources\\models\\funasr\\sensevoice-small',
  ];
  const paraformerCands = [
    envIsParaformer ? envDir : null,
    want === 'paraformer' ? envDir : null,
    path.join(scriptDir, 'models', 'paraformer-zh'),
    path.join(appDir, 'Resources', 'models', 'paraformer-zh'),
    path.join(home, 'Library', 'Application Support', 'SmartSub', 'models', 'funasr', 'paraformer-zh'),
    path.join(home, 'AppData', 'Roaming', 'smartsub', 'models', 'funasr', 'paraformer-zh'),
    path.join(home, 'AppData', 'Local', 'SmartSub', 'models', 'funasr', 'paraformer-zh'),
    'C:\\Program Files\\SmartSub\\resources\\extraResources\\models\\funasr\\paraformer-zh',
  ];
  // 默认优先更高级的 SenseVoiceSmall int8（抗噪声幻觉、带标点、数字更准）；
  // 可用 STORYBOARD_ASR_MODEL_TYPE=paraformer 切回旧快速模型。
  const allowSenseVoice = want !== 'paraformer' && !envIsParaformer;
  const allowParaformer = want !== 'sensevoice' && want !== 'sensevoice-int8' && !envIsSenseVoice;
  const modelDir = (allowSenseVoice ? firstExisting(senseVoiceCands, hasModelFiles) : null)
    || (allowParaformer ? firstExisting(paraformerCands, hasModelFiles) : null);
  const modelType = modelDir && /sensevoice/i.test(modelDir) ? 'sensevoice' : 'paraformer';

  const vadModel = firstExisting(
    [
      process.env.STORYBOARD_VAD_MODEL,
      libDir ? path.join(libDir, '..', '..', 'vad', 'silero_vad.onnx') : null,
      path.join(scriptDir, 'models', 'silero_vad.onnx'),
    ],
    (p) => fs.existsSync(p)
  );
  return { libDir, modelDir, modelType, vadModel };
}

function readWavPcm16(file) {
  const buf = fs.readFileSync(file);
  if (buf.length < 44 || buf.toString('ascii', 0, 4) !== 'RIFF' || buf.toString('ascii', 8, 12) !== 'WAVE') {
    throw new Error('不是标准 WAV 文件');
  }
  let off = 12;
  let channels = 1;
  let sr = SR;
  let bits = 16;
  let dataOff = -1;
  let dataLen = 0;
  while (off + 8 <= buf.length) {
    const id = buf.toString('ascii', off, off + 4);
    const len = buf.readUInt32LE(off + 4);
    const body = off + 8;
    if (id === 'fmt ') {
      channels = buf.readUInt16LE(body + 2);
      sr = buf.readUInt32LE(body + 4);
      bits = buf.readUInt16LE(body + 14);
    } else if (id === 'data') {
      dataOff = body;
      dataLen = Math.min(len, buf.length - body);
      break;
    }
    off = body + len + (len % 2);
  }
  if (dataOff < 0 || bits !== 16) throw new Error('WAV 缺少 PCM16 data 块');
  const n = Math.floor(dataLen / 2 / channels);
  const out = new Float32Array(n);
  for (let i = 0; i < n; i++) {
    let sum = 0;
    for (let c = 0; c < channels; c++) {
      sum += buf.readInt16LE(dataOff + (i * channels + c) * 2);
    }
    out[i] = sum / channels / 32768.0;
  }
  return { samples: out, sampleRate: sr };
}

function mergeSegments(segs, gapMs = 800, maxCount = MAX_SEGMENTS) {
  if (!segs.length) return [];
  const merged = [[segs[0][0], segs[0][1]]];
  for (let i = 1; i < segs.length; i++) {
    const [st, en] = segs[i];
    if (st - merged[merged.length - 1][1] <= gapMs) {
      merged[merged.length - 1][1] = Math.max(merged[merged.length - 1][1], en);
    } else {
      merged.push([st, en]);
    }
  }
  while (merged.length > maxCount) {
    let best = 0;
    let bestGap = Infinity;
    for (let i = 0; i < merged.length - 1; i++) {
      const g = merged[i + 1][0] - merged[i][1];
      if (g < bestGap) { bestGap = g; best = i; }
    }
    merged[best][1] = merged[best + 1][1];
    merged.splice(best + 1, 1);
  }
  return merged;
}

/** 仅在 VAD 已确认有语音、但合并成 1 段过长时，按能量包络细分该段。 */
function splitVadSegment(samples, sr, stMs, enMs, winS = 0.5) {
  const a = Math.max(0, Math.floor(stMs / 1000 * sr));
  const b = Math.min(samples.length, Math.floor(enMs / 1000 * sr));
  const len = b - a;
  const win = Math.max(1, Math.floor(winS * sr));
  const n = Math.floor(len / win);
  if (n < 2) return [[stMs, enMs]];
  const rms = new Float32Array(n);
  let peak = 0;
  for (let i = 0; i < n; i++) {
    let s = 0;
    for (let j = 0; j < win; j++) s += samples[a + i * win + j] ** 2;
    rms[i] = Math.sqrt(s / win);
    if (rms[i] > peak) peak = rms[i];
  }
  const thr = Math.max(0.008, peak * 0.12);
  const segs = [];
  let st = null;
  for (let i = 0; i < n; i++) {
    const active = rms[i] > thr;
    if (active && st === null) st = i;
    else if (!active && st !== null) {
      if (i - st >= 1) segs.push([stMs + Math.floor(st * win * 1000 / sr), stMs + Math.floor(i * win * 1000 / sr)]);
      st = null;
    }
  }
  if (st !== null) segs.push([stMs + Math.floor(st * win * 1000 / sr), enMs]);
  const merged = mergeSegments(segs, 500, 12);
  return merged.length >= 2 ? merged : [[stMs, enMs]];
}

function assignTimedSegments(full, segs) {
  if (!full || !segs.length) return [];
  const chars = Math.max(1, full.length);
  const totalMs = Math.max(1, segs.reduce((acc, s) => acc + (s[1] - s[0]), 0));
  let pos = 0;
  const out = [];
  for (const [st, en] of segs) {
    let share = Math.max(1, Math.round(chars * (en - st) / totalMs));
    share = Math.min(share, chars - pos);
    if (share <= 0) break;
    const text = cleanSegmentText(full.slice(pos, pos + share));
    pos += share;
    if (text) out.push({ start_ms: st, end_ms: en, text });
  }
  return out;
}

function stripMarkers(text) {
  return String(text || '').replace(/<\|[^|]*\|>/g, '').replace(/▁/g, ' ').replace(/  /g, ' ').trim();
}

/** 纯标点、空白、无意义符号不输出字幕 */
function cleanSegmentText(text) {
  const s = stripMarkers(text).replace(/^[\s.,。，、；;：:！!？?·…\-—_"'“”‘’()（）\[\]【】]+|[\s.,。，、；;：:！!？?·…\-—_"'“”‘’()（）\[\]【】]+$/g, '');
  return s;
}

/**
 * 无语音幻觉检测：paraformer 一类 CTC 模型在纯环境音上会吐出
 * 「被告被告原告的的的的的个的证证据据据…」这类高重复字符序列。
 * 正常中文语句的字符种类丰富，几乎不会同时命中下列高重复特征。
 */
function isHallucination(text) {
  const plain = String(text || '').replace(/[\s\p{P}\p{S}]/gu, '');
  const n = plain.length;
  if (n < 2) return true;
  const chars = Array.from(plain);
  const uniq = new Set(chars).size;
  if (n >= 8 && uniq / n < 0.30) return true;
  const freq = new Map();
  for (const c of chars) freq.set(c, (freq.get(c) || 0) + 1);
  const maxChar = Math.max(...freq.values());
  if (n >= 10 && maxChar / n >= 0.35) return true;
  if (n >= 8) {
    const bi = new Map();
    for (let i = 0; i < chars.length - 1; i++) {
      const k = chars[i] + chars[i + 1];
      bi.set(k, (bi.get(k) || 0) + 1);
    }
    const maxBi = Math.max(...bi.values());
    if (maxBi / (chars.length - 1) >= 0.20) return true;
  }
  return false;
}

function cleanAsrText(raw) {
  const s = stripMarkers(raw);
  return isHallucination(s) ? '' : s;
}

function main() {
  for (const s of [process.stdout, process.stderr]) {
    try { s.setEncoding('utf8'); } catch (_) {}
  }
  const t0 = Date.now();
  const { libDir, modelDir, modelType, vadModel } = discover();
  if (!libDir || !modelDir || !vadModel) {
    log(`模型/原生库未找到 lib=${libDir} model=${modelDir} vad=${vadModel}；可设置 STORYBOARD_SHERPA_LIB_DIR / STORYBOARD_ASR_MODEL / STORYBOARD_VAD_MODEL`);
    process.exit(2);
  }
  process.env.SHERPA_ONNX_LIB_DIR = libDir;
  const vendorJs = path.join(libDir, '..', '..', 'vendor', 'sherpa-onnx.js');
  const sherpa = require(vendorJs);
  const threads = Math.max(1, Math.min(4, Math.floor(os.cpus().length / 2)));
  const modelConfig = {
    tokens: path.join(modelDir, 'tokens.txt'),
    numThreads: threads,
    provider: 'cpu',
    debug: 0,
  };
  if (modelType === 'sensevoice') {
    modelConfig.senseVoice = {
      model: path.join(modelDir, 'model.int8.onnx'),
      language: 'auto',
      useInverseTextNormalization: 1,
    };
  } else {
    modelConfig.paraformer = { model: path.join(modelDir, 'model.int8.onnx') };
  }
  const rec = new sherpa.OfflineRecognizer({
    featConfig: { sampleRate: SR, featureDim: 80 },
    modelConfig,
  });
  const vad = new sherpa.Vad({
    sileroVad: {
      model: vadModel,
      threshold: 0.5,
      minSpeechDuration: 0.2,
      minSilenceDuration: 0.5,
      windowSize: VAD_WINDOW,
      maxSpeechDuration: 100000,
    },
    sampleRate: SR,
    numThreads: 1,
    debug: 0,
  }, 60);
  log(`${modelType}-int8 加载完成 ${((Date.now() - t0) / 1000).toFixed(2)}s threads=${threads}`);

  function vadSegments(samples) {
    try {
      vad.reset();
      for (let i = 0; i < samples.length; i += VAD_WINDOW) {
        vad.acceptWaveform(samples.subarray(i, i + VAD_WINDOW));
      }
      vad.flush();
      const out = [];
      while (!vad.isEmpty()) {
        const seg = vad.front(false);
        if (seg && seg.samples && seg.samples.length) {
          const startMs = Math.floor((seg.start || 0) * 1000 / SR);
          const endMs = startMs + Math.floor(seg.samples.length * 1000 / SR);
          out.push([startMs, endMs]);
        }
        vad.pop();
      }
      return mergeSegments(out, 800);
    } catch (e) {
      log(`VAD 失败，保守返回无语音（不喂噪声给 ASR）: ${e.message}`);
      return [];
    }
  }

  function decode(samples, sr) {
    const stream = rec.createStream();
    stream.acceptWaveform({ samples, sampleRate: sr });
    rec.decode(stream);
    return cleanAsrText(rec.getResult(stream).text);
  }

  function transcribeOne(wavPath) {
    if (!fs.existsSync(wavPath)) return { text: '', segments: [] };
    const { samples, sampleRate } = readWavPcm16(wavPath);
    const durMs = Math.floor(samples.length * 1000 / sampleRate);
    let segs = vadSegments(samples);
    // V1.1.9 核心：VAD 一段人声都没检出 → 纯环境音，直接返回空，杜绝幻觉字幕
    if (!segs.length) {
      log(`VAD 无语音段，跳过识别（纯环境音）: ${path.basename(wavPath)}`);
      return { text: '', segments: [] };
    }
    // VAD 常把整条口播合并成 1 段；仅在已确认有语音时用能量包络细分
    if (segs.length < 2 && (segs[0][1] - segs[0][0]) >= 6000) {
      segs = splitVadSegment(samples, sampleRate, segs[0][0], segs[0][1]);
    }
    // 只拼接 VAD 语音段（含 200ms 上下文），不把整条环境噪声送进识别器
    const pieces = [];
    for (const [st, en] of segs) {
      const a = Math.max(0, Math.floor((st - PAD_MS) / 1000 * sampleRate));
      const b = Math.min(samples.length, Math.floor((en + PAD_MS) / 1000 * sampleRate));
      if (b > a) pieces.push(samples.subarray(a, b));
    }
    if (!pieces.length) return { text: '', segments: [] };
    const total = pieces.reduce((acc, p) => acc + p.length, 0);
    const cut = new Float32Array(total);
    let pos = 0;
    for (const p of pieces) { cut.set(p, pos); pos += p.length; }
    const full = decode(cut, sampleRate);
    if (!full) {
      log(`识别结果为空或判为幻觉，丢弃: ${path.basename(wavPath)}`);
      return { text: '', segments: [] };
    }
    // 与拼图逐帧时间点对齐（按语音段时长比例分配文字）
    if (segs.length >= 2 && durMs > 30000) {
      return { text: full, segments: assignTimedSegments(full, segs) };
    }
    return { text: full, segments: [{ start_ms: segs[0][0], end_ms: segs[segs.length - 1][1], text: full }] };
  }

  process.stdout.write(JSON.stringify({ ready: true }) + '\n');
  let input = '';
  process.stdin.setEncoding('utf8');
  process.stdin.on('data', (chunk) => {
    input += chunk;
    let idx;
    while ((idx = input.indexOf('\n')) >= 0) {
      const line = input.slice(0, idx).trim();
      input = input.slice(idx + 1);
      if (!line) continue;
      try {
        const req = JSON.parse(line);
        const wavs = req.wavs || [];
        const results = [];
        for (const w of wavs) {
          try {
            results.push(transcribeOne(w));
          } catch (e) {
            log(`item error ${w}: ${e.message}`);
            results.push({ text: '', segments: [] });
          }
        }
        process.stdout.write(JSON.stringify({ results }) + '\n');
      } catch (e) {
        log(`request error: ${e.message}`);
        process.stdout.write(JSON.stringify({ results: [] }) + '\n');
      }
    }
  });
  process.stdin.on('end', () => process.exit(0));
}

main();
