//! 免进程启动的 ISO BMFF (MP4/MOV) 元信息直读。
//! 只读 moov 所在的文件头/尾片段，零 ffprobe 子进程；非 MP4/MOV 返回 None 由调用方回退 ffprobe。

// 容器头解析器按偏移/上限/输出槽显式传参，统一允许较多参数
#![allow(clippy::too_many_arguments)]

use crate::VideoInfo;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const PROBE_HEAD: u64 = 64 * 1024;
const TAIL_BYTES: u64 = 512 * 1024;
const MAX_MOOV: u64 = 16 * 1024 * 1024;

struct BufReader {
    data: Vec<u8>,
    base: u64,
}

impl BufReader {
    fn slice(&self, start: u64, len: u64) -> Option<&[u8]> {
        if start < self.base {
            return None;
        }
        let off = (start - self.base) as usize;
        let end = off.checked_add(len as usize)?;
        if end > self.data.len() {
            return None;
        }
        Some(&self.data[off..end])
    }
}

fn read_box_header(buf: &BufReader, off: u64) -> Option<(u64, [u8; 4], u64)> {
    let h = buf.slice(off, 8)?;
    let mut size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
    let mut name = [0u8; 4];
    name.copy_from_slice(&h[4..8]);
    let mut hdr = 8u64;
    if size == 1 {
        let ext = buf.slice(off + 8, 8)?;
        size = u64::from_be_bytes(ext.try_into().ok()?);
        hdr = 16;
    } else if size == 0 {
        size = buf.base + buf.data.len() as u64 - off;
    }
    if size < hdr {
        return None;
    }
    Some((off + hdr, name, size - hdr))
}

fn is_container(name: &[u8; 4]) -> bool {
    matches!(
        name,
        b"moov" | b"trak" | b"mdia" | b"udta" | b"meta" | b"ilst"
    )
}

fn walk(
    buf: &BufReader,
    start: u64,
    end: u64,
    depth: u8,
    duration: &mut f64,
    has_audio: &mut bool,
    rotation: &mut i32,
    width: &mut u32,
    height: &mut u32,
    in_trak: bool,
    in_meta: bool,
) {
    if depth > 6 {
        return;
    }
    let mut off = start;
    while off + 8 <= end {
        let Some((body, name, body_len)) = read_box_header(buf, off) else {
            break;
        };
        let box_end = body + body_len;
        if box_end > end {
            break;
        }
        // meta 是 FullBox，前 4 字节 version/flags
        let payload_off = if &name == b"meta" { body + 4 } else { body };

        match &name {
            b"mvhd" => {
                if let Some(d) = buf.slice(body, 4) {
                    let ver = d[0];
                    let (ts_off, dur_off, dur_size) = if ver == 1 {
                        (body + 20, body + 24, 8u64)
                    } else {
                        (body + 12, body + 16, 4u64)
                    };
                    if let (Some(ts), Some(dr)) =
                        (buf.slice(ts_off, 4), buf.slice(dur_off, dur_size))
                    {
                        let ts = u32::from_be_bytes(ts.try_into().ok().unwrap_or([0; 4])) as f64;
                        let dv = if dur_size == 8 {
                            u64::from_be_bytes(dr.try_into().ok().unwrap_or([0; 8])) as f64
                        } else {
                            u32::from_be_bytes(dr.try_into().ok().unwrap_or([0; 4])) as f64
                        };
                        if ts > 0.0 && dv > 0.0 {
                            *duration = dv / ts;
                        }
                    }
                }
            }
            b"hdlr" => {
                if in_trak {
                    if let Some(t) = buf.slice(body + 8, 4) {
                        if t == b"soun" {
                            *has_audio = true;
                        }
                    }
                }
            }
            b"tkhd" => {
                if let Some(v) = buf.slice(body, 1) {
                    let mat_off = if v[0] == 1 { body + 52 } else { body + 40 };
                    if let Some(m) = buf.slice(mat_off, 36) {
                        let i32_at = |i: usize| -> f64 {
                            let s = &m[i * 4..i * 4 + 4];
                            let raw = i32::from_be_bytes(s.try_into().ok().unwrap_or([0; 4]));
                            raw as f64 / 65536.0
                        };
                        let a = i32_at(0);
                        let b = i32_at(1);
                        let deg = (-b.atan2(a) * 180.0 / std::f64::consts::PI).round() as i32;
                        let deg = deg.rem_euclid(360);
                        if matches!(deg, 90 | 180 | 270) {
                            *rotation = deg;
                        }
                    }
                    let wh_off = mat_off + 36;
                    if let Some(wh) = buf.slice(wh_off, 8) {
                        let w =
                            u32::from_be_bytes(wh[0..4].try_into().ok().unwrap_or([0; 4])) >> 16;
                        let h =
                            u32::from_be_bytes(wh[4..8].try_into().ok().unwrap_or([0; 4])) >> 16;
                        if w > 0 && h > 0 {
                            *width = w;
                            *height = h;
                        }
                    }
                }
            }
            b"data" if in_meta => {
                // udta/meta/ilst/©rot/data：type indicator(4) + locale(4) + int32/ASCII
                if let Some(d) = buf.slice(body + 12, 4) {
                    let ascii = std::str::from_utf8(d)
                        .ok()
                        .map(|s| ["0", "90", "180", "270"].contains(&s.trim()))
                        .unwrap_or(false);
                    let deg = if ascii {
                        std::str::from_utf8(d)
                            .ok()
                            .and_then(|s| s.trim().parse::<i32>().ok())
                    } else {
                        Some(i32::from_be_bytes(d.try_into().ok().unwrap_or([0; 4])))
                    };
                    if let Some(deg) = deg {
                        let deg = deg.rem_euclid(360);
                        if matches!(deg, 90 | 180 | 270) {
                            *rotation = deg;
                        }
                    }
                }
            }
            _ => {}
        }

        if is_container(&name) {
            // ©rot 出现在 udta/meta/ilst 下，data box 在 ilst 内直接检测
            let meta_flag = in_meta || &name == b"meta";
            walk(
                buf,
                payload_off,
                box_end,
                depth + 1,
                duration,
                has_audio,
                rotation,
                width,
                height,
                in_trak || &name == b"trak",
                meta_flag,
            );
        }
        off = box_end;
    }
}

fn read_range(f: &mut File, start: u64, len: u64) -> Option<(Vec<u8>, u64)> {
    let mut data = vec![0u8; len as usize];
    f.seek(SeekFrom::Start(start)).ok()?;
    f.read_exact(&mut data).ok()?;
    Some((data, start))
}

/// 直读 MP4/MOV 元信息，成功返回 VideoInfo，失败/非 ISO BMFF 返回 None。
/// V1.1.6 T11：先探 64KB 头/尾定位 moov，再按 moov 实际大小精确扩读；过大则回退 ffprobe。
pub fn read_video_info_fast(path: &Path) -> Option<VideoInfo> {
    let mut f = File::open(path).ok()?;
    let total = f.metadata().ok()?.len();
    if total < 128 {
        return None;
    }
    let (head, _) = read_range(&mut f, 0, total.min(PROBE_HEAD))?;
    if &head[4..8] != b"ftyp" && &head[4..8] != b"moov" {
        return None;
    }
    let (moov_start, moov_size) = if let Some(m) = find_top_box(&head, b"moov") {
        m
    } else {
        let tail_len = total.min(TAIL_BYTES);
        let tail_start = total - tail_len;
        let (tail, _) = read_range(&mut f, tail_start, tail_len)?;
        let (off, size) = find_top_box(&tail, b"moov")?;
        (tail_start + off, size)
    };
    let moov_end = moov_start.checked_add(moov_size)?;
    if moov_size > MAX_MOOV || moov_end > total || moov_size < 16 {
        return None;
    }
    let (data, base) = read_range(&mut f, moov_start, moov_size)?;
    let buf = BufReader { data, base };
    let mut duration = 0.0;
    let mut has_audio = false;
    let mut rotation = 0;
    let mut width = 0;
    let mut height = 0;
    walk(
        &buf,
        moov_start + 8,
        moov_end,
        0,
        &mut duration,
        &mut has_audio,
        &mut rotation,
        &mut width,
        &mut height,
        false,
        false,
    );
    if duration <= 0.0 {
        return None;
    }
    Some(VideoInfo {
        duration,
        width,
        height,
        rotation,
        fps: 0.0,
        bitrate: 0,
        codec: String::new(),
        has_audio,
    })
}

fn find_top_box(data: &[u8], target: &[u8; 4]) -> Option<(u64, u64)> {
    let mut off = 0usize;
    while off + 8 <= data.len() {
        let size = u32::from_be_bytes(data[off..off + 4].try_into().ok()?) as usize;
        if size < 8 {
            break;
        }
        let name = &data[off + 4..off + 8];
        if name == target {
            return Some((off as u64, size as u64));
        }
        off += size;
    }
    None
}
