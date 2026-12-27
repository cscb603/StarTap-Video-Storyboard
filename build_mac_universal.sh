#!/bin/bash
# 星TAP 视频连环画 - macOS App 通用分发打包脚本
# 自动收集 homebrew ffmpeg/ffprobe 及所有 dylib 依赖，打包成完全自包含的 App
# 支持 Apple Silicon (ARM64) Mac

set -e

APP_NAME="星TAP视频连环画"
APP_DIR="${APP_NAME}.app"
BINARY_NAME="video-storyboard"
FFMPEG_RESOURCES_DIR="ffmpeg_bundle"

echo "🚀 开始构建 ${APP_NAME}（通用分发版）..."

# ========== 1. 清理旧构建 ==========
echo "🧹 清理旧构建..."
rm -rf "${APP_DIR}"
rm -rf "${FFMPEG_RESOURCES_DIR}"

# ========== 2. 检查环境 ==========
ARCH=$(uname -m)
if [ "${ARCH}" != "arm64" ]; then
    echo "⚠️ 警告：本脚本针对 Apple Silicon (ARM64) 优化"
    echo "   当前架构: ${ARCH}"
fi

# 检查 ffmpeg
if ! command -v ffmpeg &>/dev/null; then
    echo "❌ 未找到 ffmpeg，请先执行：brew install ffmpeg"
    exit 1
fi

FFMPEG_PATH=$(which ffmpeg)
FFPROBE_PATH=$(which ffprobe)
echo "✅ 找到 ffmpeg: ${FFMPEG_PATH}"
echo "✅ 找到 ffprobe: ${FFPROBE_PATH}"

# ========== 3. 编译 Release ==========
echo "🦀 编译 Release 版本..."
if [ ! -f "target/release/video-storyboard-gui" ]; then
    cargo build --release
fi

# ========== 4. 收集所有 dylib 依赖 ==========
echo "📦 收集 ffmpeg dylib 依赖..."

mkdir -p "${FFMPEG_RESOURCES_DIR}/Frameworks"
mkdir -p "${FFMPEG_RESOURCES_DIR}/MacOS"

# 拷贝 ffmpeg 和 ffprobe
cp "${FFMPEG_PATH}" "${FFMPEG_RESOURCES_DIR}/MacOS/ffmpeg"
cp "${FFPROBE_PATH}" "${FFMPEG_RESOURCES_DIR}/MacOS/ffprobe"
chmod +x "${FFMPEG_RESOURCES_DIR}/MacOS/ffmpeg" "${FFMPEG_RESOURCES_DIR}/MacOS/ffprobe"

# 收集 ffmpeg 和 ffprobe 的所有依赖
collect_dylibs() {
    local binary="$1"
    otool -L "${binary}" 2>/dev/null | awk '/Cellar|homebrew.*\.dylib|opt\/.*\.dylib|\/opt\/homebrew\/lib\/|\/usr\/local\/lib\/|@rpath\/.*\.dylib/{print $1}' | while read -r dep; do
        local dylib_name=$(basename "${dep}")
        if [ ! -f "${FFMPEG_RESOURCES_DIR}/Frameworks/${dylib_name}" ]; then
            echo "   拷贝: ${dylib_name}"
            # @rpath 引用要特殊处理：先尝试常见 homebrew 路径
            if [[ "${dep}" == @rpath/* ]]; then
                for prefix in "/opt/homebrew/lib/" "/opt/homebrew/Cellar/" "/usr/local/lib/"; do
                    # 找到所有匹配的文件
                    found=$(find "${prefix}" -name "${dylib_name}" 2>/dev/null | head -1)
                    if [ -n "${found}" ] && [ -f "${found}" ]; then
                        cp -L "${found}" "${FFMPEG_RESOURCES_DIR}/Frameworks/${dylib_name}" 2>/dev/null
                        break
                    fi
                done
            else
                cp -L "${dep}" "${FFMPEG_RESOURCES_DIR}/Frameworks/${dylib_name}" 2>/dev/null || true
            fi
            # 递归处理该 dylib 的依赖
            if [ -f "${FFMPEG_RESOURCES_DIR}/Frameworks/${dylib_name}" ]; then
                collect_dylibs "${FFMPEG_RESOURCES_DIR}/Frameworks/${dylib_name}" || true
            fi
        fi
    done
}

# 收集 ffmpeg 和 ffprobe 的所有依赖
collect_dylibs "${FFMPEG_PATH}"
collect_dylibs "${FFPROBE_PATH}"

# 再次扫描 Frameworks 内的 dylib 的依赖（可能还有遗漏）
for dylib in "${FFMPEG_RESOURCES_DIR}/Frameworks/"*.dylib; do
    [ -f "$dylib" ] || continue
    otool -L "${dylib}" 2>/dev/null | awk '/Cellar|homebrew.*\.dylib|opt\/.*\.dylib|\/opt\/homebrew\/lib\/|\/usr\/local\/lib\/|@rpath\/.*\.dylib/{print $1}' | while read -r dep; do
        dylib_name=$(basename "${dep}")
        if [ ! -f "${FFMPEG_RESOURCES_DIR}/Frameworks/${dylib_name}" ]; then
            echo "   补充拷贝: ${dylib_name}"
            if [[ "${dep}" == @rpath/* ]]; then
                for prefix in "/opt/homebrew/lib/" "/opt/homebrew/Cellar/" "/usr/local/lib/"; do
                    found=$(find "${prefix}" -name "${dylib_name}" 2>/dev/null | head -1)
                    if [ -n "${found}" ] && [ -f "${found}" ]; then
                        cp -L "${found}" "${FFMPEG_RESOURCES_DIR}/Frameworks/${dylib_name}" 2>/dev/null
                        break
                    fi
                done
            else
                cp -L "${dep}" "${FFMPEG_RESOURCES_DIR}/Frameworks/${dylib_name}" 2>/dev/null || true
            fi
        fi
    done
done

# 第三轮：递归扫描直到稳定（解决依赖链中段的依赖）
MAX_ITER=5
for i in $(seq 1 $MAX_ITER); do
    new_count=0
    for dylib in "${FFMPEG_RESOURCES_DIR}/Frameworks/"*.dylib; do
        [ -f "$dylib" ] || continue
        otool -L "${dylib}" 2>/dev/null | awk '/Cellar|homebrew.*\.dylib|opt\/.*\.dylib|\/opt\/homebrew\/lib\/|\/usr\/local\/lib\/|@rpath\/.*\.dylib/{print $1}' | while read -r dep; do
            dylib_name=$(basename "${dep}")
            if [ ! -f "${FFMPEG_RESOURCES_DIR}/Frameworks/${dylib_name}" ]; then
                echo "   [第${i}轮] 补充: ${dylib_name}"
                if [[ "${dep}" == @rpath/* ]]; then
                    for prefix in "/opt/homebrew/lib/" "/opt/homebrew/Cellar/" "/usr/local/lib/"; do
                        found=$(find "${prefix}" -name "${dylib_name}" 2>/dev/null | head -1)
                        if [ -n "${found}" ] && [ -f "${found}" ]; then
                            cp -L "${found}" "${FFMPEG_RESOURCES_DIR}/Frameworks/${dylib_name}" 2>/dev/null
                            break
                        fi
                    done
                else
                    cp -L "${dep}" "${FFMPEG_RESOURCES_DIR}/Frameworks/${dylib_name}" 2>/dev/null || true
                fi
                new_count=$((new_count + 1))
            fi
        done
    done
    if [ "$new_count" -eq 0 ]; then
        break
    fi
done

echo "✅ 共收集 $(ls -1 ${FFMPEG_RESOURCES_DIR}/Frameworks/ | wc -l) 个 dylib"

# ========== 5b. 给所有 dylib 添加统一的 rpath 搜索路径 ==========
# 这样所有 @rpath/xxx.dylib 引用都能找到 Frameworks/ 里的
echo "🔧 为 dylib 添加 @executable_path/../Frameworks/ rpath"

for dylib in "${FFMPEG_RESOURCES_DIR}/Frameworks/"*.dylib; do
    [ -f "$dylib" ] || continue
    install_name_tool -add_rpath "@executable_path/../Frameworks/" "${dylib}" 2>/dev/null || true
done

# 给 ffmpeg 和 ffprobe 也加
for bin in "${FFMPEG_RESOURCES_DIR}/MacOS/ffmpeg" "${FFMPEG_RESOURCES_DIR}/MacOS/ffprobe"; do
    install_name_tool -add_rpath "@executable_path/../Frameworks/" "${bin}" 2>/dev/null || true
done

echo "✅ rpath 添加完成"

# ========== 5. 修改所有 dylib 的 install_name ==========
echo "🔧 修改 install_name 指向 @executable_path/../Frameworks/"

# 修改 ffmpeg 和 ffprobe 的依赖
for bin in "${FFMPEG_RESOURCES_DIR}/MacOS/ffmpeg" "${FFMPEG_RESOURCES_DIR}/MacOS/ffprobe"; do
    otool -L "${bin}" | awk '/Cellar|homebrew.*\.dylib|opt\/.*\.dylib|\/opt\/homebrew\/lib\/|\/usr\/local\/lib\//{print $1}' | while read -r dep; do
        dylib_name=$(basename "${dep}")
        install_name_tool -change "${dep}" "@executable_path/../Frameworks/${dylib_name}" "${bin}" 2>/dev/null || true
    done
done

# 修改所有 dylib 之间的依赖
for dylib in "${FFMPEG_RESOURCES_DIR}/Frameworks/"*.dylib; do
    [ -f "$dylib" ] || continue
    dylib_basename=$(basename "${dylib}")
    otool -L "${dylib}" | awk '/Cellar|homebrew.*\.dylib|opt\/.*\.dylib|\/opt\/homebrew\/lib\/|\/usr\/local\/lib\//{print $1}' | while read -r dep; do
        target_name=$(basename "${dep}")
        if [ "${target_name}" != "${dylib_basename}" ]; then
            install_name_tool -change "${dep}" "@executable_path/../Frameworks/${target_name}" "${dylib}" 2>/dev/null || true
        fi
    done
    # 同时修改 dylib 自身的 id
    install_name_tool -id "@executable_path/../Frameworks/${dylib_basename}" "${dylib}" 2>/dev/null || true
done

echo "✅ install_name 修改完成"

# ========== 6. 创建 App Bundle ==========
echo "📦 创建 App Bundle 结构..."
mkdir -p "${APP_DIR}/Contents/MacOS"
mkdir -p "${APP_DIR}/Contents/Resources"
mkdir -p "${APP_DIR}/Contents/Frameworks"

# 拷贝主程序 + Agent-First CLI + 常驻 ASR worker
cp "target/release/video-storyboard-gui" "${APP_DIR}/Contents/MacOS/${BINARY_NAME}"
cp "target/release/video-storyboard-cli" "${APP_DIR}/Contents/MacOS/video-storyboard-cli"
cp "asr_worker.py" "${APP_DIR}/Contents/MacOS/asr_worker.py"
cp "asr_worker.js" "${APP_DIR}/Contents/MacOS/asr_worker.js"
chmod +x "${APP_DIR}/Contents/MacOS/${BINARY_NAME}" "${APP_DIR}/Contents/MacOS/video-storyboard-cli"

# 拷贝 ffmpeg 和 ffprobe
cp "${FFMPEG_RESOURCES_DIR}/MacOS/ffmpeg" "${APP_DIR}/Contents/MacOS/"
cp "${FFMPEG_RESOURCES_DIR}/MacOS/ffprobe" "${APP_DIR}/Contents/MacOS/"
chmod +x "${APP_DIR}/Contents/MacOS/ffmpeg" "${APP_DIR}/Contents/MacOS/ffprobe"

# 拷贝所有 dylib 到 Frameworks
cp -R "${FFMPEG_RESOURCES_DIR}/Frameworks/"* "${APP_DIR}/Contents/Frameworks/"

# ========== 7. 拷贝图标 ==========
echo "🎨 拷贝图标..."
if [ -f "视频转连环画图标.icns" ]; then
    cp "视频转连环画图标.icns" "${APP_DIR}/Contents/Resources/AppIcon.icns"
    echo "✅ 使用 视频转连环画图标.icns"
fi

# 内置思源黑体（ab_glyph 不支持 TTC，随 App 分发保证任意 Mac 中文标题/字幕大意正常）
if [ -f "res/SourceHanSansSC-Regular.ttf" ]; then
    cp "res/SourceHanSansSC-Regular.ttf" "${APP_DIR}/Contents/Resources/SourceHanSansSC-Regular.ttf"
    echo "✅ 内置思源黑体"
fi

# ========== 8. 生成 Info.plist ==========
echo "📝 生成 Info.plist..."
cat > "${APP_DIR}/Contents/Info.plist" << EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>${BINARY_NAME}</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon.icns</string>
    <key>CFBundleIdentifier</key>
    <string>com.xtap.video-storyboard</string>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundleDisplayName</key>
    <string>${APP_NAME}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>1.2.2</string>
    <key>CFBundleVersion</key>
    <string>1.2.2</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSAppleScriptEnabled</key>
    <false/>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.video</string>
    <key>NSHumanReadableCopyright</key>
    <string>Copyright © 2026 星TAP实验室. All rights reserved.</string>
</dict>
</plist>
EOF

# ========== 9. 代码签名 ==========
echo "🔐 代码签名..."
codesign --force --deep --sign - "${APP_DIR}" 2>&1 | tail -2 || true

# ========== 10. 清除扩展属性 ==========
echo "🧽 清除扩展属性..."
xattr -cr "${APP_DIR}" 2>&1 || true

# ========== 11. 验证 ==========
echo ""
echo "======================================"
echo "✅ 通用分发版构建完成！"
echo "======================================"
echo "📱 App 位置：$(pwd)/${APP_DIR}"
echo "📦 App 大小：$(du -sh ${APP_DIR} | cut -f1)"
echo "🔧 ffmpeg: $(ls ${APP_DIR}/Contents/MacOS/ffmpeg 2>/dev/null && echo '✅ 已内嵌' || echo '❌ 未内嵌')"
echo "📚 dylib 数：$(ls ${APP_DIR}/Contents/Frameworks/ | wc -l)"
echo "🎬 此 App 完全自包含，无需用户安装 ffmpeg"
echo ""
