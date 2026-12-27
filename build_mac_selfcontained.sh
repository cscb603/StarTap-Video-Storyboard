#!/bin/bash
# 星TAP 视频连环画 · macOS 完全自包含版打包脚本（Apple Silicon arm64）
# 在 build_mac_universal.sh 产出的 App 基础上，把 ASR 运行时全部内嵌：
#   node + sherpa-onnx 原生库/vendor/Silero VAD + paraformer-zh int8 模型
# 拷给另一台 Mac 后无需安装 SmartSub / Node / Python / ffmpeg 即可出字幕。
#
# 用法：
#   ./build_mac_selfcontained.sh
#   可选环境变量：
#     STORYBOARD_NODE            指定 node 二进制
#     STORYBOARD_SHERPA_EXTRA    指定 SmartSub 的 extraResources 目录
#     STORYBOARD_ASR_MODEL       指定 paraformer-zh 模型目录
#     STORYBOARD_OUTPUT_ZIP      指定输出 zip 路径

set -euo pipefail
cd "$(dirname "$0")"

APP_NAME="星TAP视频连环画"
APP_DIR="${APP_NAME}.app"
MACOS="${APP_DIR}/Contents/MacOS"
SUB="darwin-arm64"
OUTPUT_ZIP="${STORYBOARD_OUTPUT_ZIP:-${APP_NAME}_V1.2.1_Mac自包含版.zip}"

echo "=== 1. 基础 App ==="
if [ ! -f "${MACOS}/video-storyboard-cli" ] || [ ! -x "${MACOS}/video-storyboard" ]; then
  echo "未找到基础 App，先执行 build_mac_universal.sh ..."
  ./build_mac_universal.sh
fi

# ---------- 通用发现 ----------
find_dirs_named() {
  # root target max_depth max_dirs
  python3 - "$1" "$2" "$3" "$4" <<'PY'
import os, sys
root, target, max_depth, max_dirs = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
skip = {'node_modules', '.git', '.workbuddy', 'Library', '.Trash'}
stack = [(root, 0)]
visited = 0
out = []
while stack and visited < max_dirs and len(out) < 6:
    d, depth = stack.pop()
    if not os.path.isdir(d):
        continue
    visited += 1
    try:
        entries = sorted(os.scandir(d), key=lambda e: e.name)
    except OSError:
        continue
    for e in entries:
        if e.name.startswith('.') or e.name in skip:
            continue
        try:
            is_dir = e.is_dir()
        except OSError:
            continue
        if not is_dir:
            continue
        if e.name == target:
            out.append(e.path)
            if len(out) >= 6:
                break
            continue
        if depth + 1 < max_depth:
            stack.append((e.path, depth + 1))
print('\n'.join(out))
PY
}

find_smartsub_extra() {
  if [ -n "${STORYBOARD_SHERPA_EXTRA:-}" ] && [ -f "${STORYBOARD_SHERPA_EXTRA}/sherpa/native/${SUB}/sherpa-onnx.node" ]; then
    echo "${STORYBOARD_SHERPA_EXTRA}"; return 0
  fi
  local bases=("/Applications" "$HOME/Applications" "$HOME/Desktop" "$HOME/Downloads" "$HOME/Documents")
  if [ -d /Volumes ]; then
    for v in /Volumes/*; do
      [ "$(basename "$v")" = "Macintosh HD" ] && continue
      [ -d "$v" ] && bases+=("$v")
    done
  fi
  for base in "${bases[@]}"; do
    [ -d "$base" ] || continue
    local direct="${base}/SmartSub.app/Contents/Resources/extraResources"
    if [ -f "${direct}/sherpa/native/${SUB}/sherpa-onnx.node" ]; then
      echo "${direct}"; return 0
    fi
    while IFS= read -r app; do
      [ -n "$app" ] || continue
      local er="${app}/Contents/Resources/extraResources"
      if [ -f "${er}/sherpa/native/${SUB}/sherpa-onnx.node" ]; then
        echo "${er}"; return 0
      fi
    done < <(find_dirs_named "$base" "SmartSub.app" 3 300)
  done
  return 1
}

find_node_bin() {
  if [ -n "${STORYBOARD_NODE:-}" ] && [ -x "${STORYBOARD_NODE}" ]; then echo "${STORYBOARD_NODE}"; return 0; fi
  local cands=("/opt/homebrew/bin/node" "/usr/local/bin/node")
  if [ -d "$HOME/.workbuddy/binaries/node/platforms/darwin-arm64/versions" ]; then
    while IFS= read -r p; do cands+=("$p"); done < <(find "$HOME/.workbuddy/binaries/node/platforms/darwin-arm64/versions" -maxdepth 3 -type f -path '*/bin/node' | sort -r | head -3)
  fi
  if command -v node >/dev/null 2>&1; then cands+=("$(command -v node)"); fi
  for c in "${cands[@]}"; do [ -x "$c" ] && { echo "$c"; return 0; }; done
  return 1
}

find_model_dir() {
  if [ -n "${STORYBOARD_ASR_MODEL:-}" ] && [ -f "${STORYBOARD_ASR_MODEL}/model.int8.onnx" ]; then
    echo "${STORYBOARD_ASR_MODEL}"; return 0
  fi
  local cands=(
    "$HOME/Library/Application Support/SmartSub/models/funasr/paraformer-zh"
    "$HOME/AppData/Local/SmartSub/models/funasr/paraformer-zh"
  )
  [ -n "${EXTRA:-}" ] && cands+=(
    "${EXTRA}/models/funasr/paraformer-zh"
    "${EXTRA}/models/paraformer-zh"
  )
  for c in "${cands[@]}"; do
    if [ -f "${c}/model.int8.onnx" ] && [ -f "${c}/tokens.txt" ]; then echo "${c}"; return 0; fi
  done
  return 1
}

echo "=== 2. 发现 ASR 运行时 ==="
EXTRA="$(find_smartsub_extra)" || { echo "❌ 未找到 SmartSub 的 sherpa-onnx 运行时；请设置 STORYBOARD_SHERPA_EXTRA"; exit 1; }
NODE_BIN="$(find_node_bin)" || { echo "❌ 未找到 node 运行时；请设置 STORYBOARD_NODE"; exit 1; }
MODEL_DIR="$(find_model_dir)" || { echo "❌ 未找到 paraformer-zh int8 模型；请设置 STORYBOARD_ASR_MODEL"; exit 1; }
echo "  extraResources: ${EXTRA}"
echo "  node          : ${NODE_BIN}"
echo "  model         : ${MODEL_DIR}"

echo "=== 3. 内嵌运行时到 App ==="
mkdir -p "${MACOS}/sherpa/native/${SUB}" "${MACOS}/sherpa/vendor" "${MACOS}/sherpa/vad" "${MACOS}/models/paraformer-zh"
cp "${NODE_BIN}" "${MACOS}/node"
chmod +x "${MACOS}/node"
cp -R "${EXTRA}/sherpa/native/${SUB}/." "${MACOS}/sherpa/native/${SUB}/"
cp "${EXTRA}/sherpa/vendor/"*.js "${MACOS}/sherpa/vendor/"
VAD="${EXTRA}/sherpa/vad/silero_vad.onnx"
[ -f "${VAD}" ] || { echo "❌ 缺少 Silero VAD: ${VAD}"; exit 1; }
cp "${VAD}" "${MACOS}/sherpa/vad/silero_vad.onnx"
cp "${VAD}" "${MACOS}/models/silero_vad.onnx"
cp "${MODEL_DIR}/model.int8.onnx" "${MACOS}/models/paraformer-zh/"
cp "${MODEL_DIR}/tokens.txt" "${MACOS}/models/paraformer-zh/"

# 随包给对方的一键打开脚本（清 quarantine 后启动）
cat > "首次打开-点我.command" <<'EOF'
#!/bin/bash
cd "$(dirname "$0")"
xattr -cr "星TAP视频连环画.app" 2>/dev/null || true
open "星TAP视频连环画.app"
EOF
chmod +x "首次打开-点我.command"

echo "=== 4. 重签名 + 清 quarantine ==="
codesign --force --deep --sign - "${APP_DIR}" 2>&1 | tail -3 || true
xattr -cr "${APP_DIR}" 2>&1 || true

echo "=== 5. 打包 zip ==="
python3 - "${APP_DIR}" "${OUTPUT_ZIP}" <<'PY'
import os, sys, zipfile
app, out = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(out, 'w', zipfile.ZIP_DEFLATED, compresslevel=6) as z:
    for dp, dn, fn in os.walk(app):
        dn[:] = [d for d in dn if d not in ('__MACOSX',)]
        for f in fn:
            if f.startswith('._') or f == '.DS_Store':
                continue
            full = os.path.join(dp, f)
            z.write(full, os.path.relpath(full, os.path.dirname(app)))
    for f in ['首次打开-点我.command', '给另一台Mac的使用说明.txt', '使用说明.txt', '首次打开必看-视频连环画摘要.txt', 'AGENTS.md']:
        if os.path.isfile(f):
            z.write(f, f)
print('ZIP:', out, round(os.path.getsize(out)/1e6, 1), 'MB')
PY

echo "=== 完成 ==="
echo "App 大小: $(du -sh "${APP_DIR}" | cut -f1)"
echo "内嵌清单: node + sherpa-onnx(${SUB}) + silero_vad + paraformer-zh int8"
