# 视频连环画摘要 - 项目经验总结

## 🎯 项目目标
将 Python 视频连环画摘要迁移到 Rust，实现 GUI 应用 + macOS/Windows 打包分发。

---

## 💡 重要经验教训（避坑指南）

### 1. **图标文件必须用用户指定的，不要乱找**
- ❌ 错误：自作主张去其他项目目录找 `视频压缩图标.icns`
- ✅ 正确：用户已明确告知路径：`/Users/xtap/Documents/AI/视频连环画摘要/视频转连环画图标.icns`
- 教训：用户告知的路径直接使用，不要猜测。

### 2. **FFmpeg/ffprobe 工具查找的关键陷阱**
- ❌ 错误：在 `find_ffmpeg_tool` 函数里把所有路径硬编码成 `ffmpeg`：
  ```rust
  candidate_paths.push(PathBuf::from(format!("/opt/homebrew/bin/ffmpeg"))); // 写死了 ffmpeg
  // 找 ffprobe 时也是找 ffmpeg！必然报参数错
  ```
- ✅ 正确：使用 `format!("{}", tool_name)` 让 `tool_name` 参数生效
- 教训：**复制代码后必须全文搜一遍硬编码字符串**

### 3. **ffprobe 参数问题**
- ❌ 错误：`-of json` 旧版 ffprobe 不支持
- ✅ 正确：`-print_format json` 通用方案

### 4. **圆角矩形算法的正确实现（关键！）**
- ❌ 错误算法 1：用 `x.min(w-1-x), y.min(h-1-y)` 算角点到边距离
  - 实际会算出"凹"形（圆角向内凹）
- ❌ 错误算法 2：判断逻辑反了，`draw = false` 时机不对
- ✅ **正确算法（PIL 标准）**：
  - 左上角圆心 = `(r, r)`，右上角 = `(w-r, r)`，左下角 = `(r, h-r)`，右下角 = `(w-r, h-r)`
  - 当点在某个角区域内（`x<r && y<r` 等）且到对应圆心距离 `> r` 时，**不填充**（在圆外的角点部分）
  - 中心区域（不在 4 个角内）直接填充，**不需要算距离**（性能优化）

### 5. **中文字体路径优先级（macOS）**
- 第一优先：`/System/Library/Fonts/PingFang.ttc`（苹方-简）
- 备选：`/System/Library/Fonts/STHeiti Light.ttc`（黑体-简）
- 备选：`/System/Library/Fonts/Arial Unicode.ttf`
- 不要用 `Arial.ttf`（不支持中文）

### 6. **Rust GUI 编译时间长，避免重复编译**
- 编译一次完整 release 后，更改小问题不要再 clean
- 增量编译几十秒 vs 全量编译几分钟
- 用 `cargo build --release` 而不是 `cargo clean && cargo build`

### 7. **macOS App 打包关键步骤**
- Info.plist 必须包含 `CFBundleIconFile` 指向 `AppIcon.icns`
- `codesign --force --deep --sign -` 临时签名（开发用）
- `xattr -cr` 清除扩展属性（避免 Gatekeeper 拦截）
- `touch xxx.app && killall Finder` 刷新 Finder 图标缓存

### 8. **GUI 布局问题**
- ❌ 错误：直接把所有元素平铺，窗口小时底部被截断
- ✅ 正确：用 `ScrollArea` 包裹内容，让用户可以上下滚动
- 窗口尺寸 680x800，最小 500x650 比较合适

### 9. **拖放文件检测的坑**
- egui 的拖放回调可能重复触发
- 必须检查文件是否已经在列表里再添加

---

## 🚀 节省 token 的策略

### 1. **少用 Read，多用 Grep**
- 读文件前先用 Grep 定位行号
- 只 Read 必要的小段（offset + limit），不要 Read 整个大文件

### 2. **批量并行操作**
- 编译 + 打包可以串行在一个命令里
- 多个独立操作并行执行

### 3. **避免重复分析**
- 用户给过地址/文件名/参数，直接用，不要再去找
- 答案明确的问题不要反复确认

### 4. **精简输出**
- 修复完成后只输出关键信息：✅ 什么成功 + 📱 在哪里
- 不要重复总结所有细节（用户已经看过）

### 5. **代码修改集中**
- 一次 Edit 改完整段代码，不要改两次
- 避免 "改完 → 编译 → 失败 → 再改" 的循环

---

## 🏗️ 项目架构

```
视频连环画摘要/
├── src/
│   ├── lib.rs       # 核心库（配置、FFmpeg、图像、视频处理）
│   └── main.rs      # GUI（eframe/egui）
├── Cargo.toml
├── build_mac_app.sh # macOS 打包脚本
├── 视频转连环画图标.icns  # ✅ 项目专用图标
├── 视频转连环画图标.png   # PNG 图标
└── 星TAP视频连环画.app   # 构建产物
```

### 关键模块
- `AppConfig`：应用配置（捕获模式、布局、缩略图宽度等）
- `FFmpegTool`：FFmpeg/ffprobe 工具封装
- `ImageProcessor`：dHash 感知哈希 + 拼图创建
- `VideoProcessor`：视频帧提取、场景检测
- `VideoStoryboardApp`：GUI 主应用

---

## 🎨 拼图视觉规范

1. **画布**：浅灰底 `#F8F8FA`
2. **标题栏**：深色渐变 `#2D3237 → #F8F8FA`，白色文字 28pt 居中
3. **缩略图圆角**：6px 圆角
4. **缩略图阴影**：右下偏移 2px，深色 10%
5. **标签**：黑色背景 `#1E1E1E`，金色文字 `#FFD700`，胶囊形（r = h/2）
6. **标签文字**：20pt 居中
7. **序号/时间戳分隔**：3 个空格（避免混淆）

---

## 📋 待优化清单（未来可能改进）

1. **多线程批处理**：目前串行处理视频，可加 rayon 并行 ✅ 已用 tokio JoinSet
2. **进度条细化**：每帧处理进度反馈
3. **配置文件导入/导出**：方便不同场景切换
4. **视频预览**：处理前先看视频缩略图
5. **智能去重阈值调节**：当前固定 8 汉明距离
6. **Windows 打包脚本**：目前只有 macOS 脚本

---

## 🎁 通用分发版（自包含 ffmpeg）

### 关键成果
- `build_mac_universal.sh` 自动打包完整 App（**含 ffmpeg + 92 个 dylib**）
- App 大小：约 86 MB
- 用户**无需安装 ffmpeg**，双击即用
- 支持 Apple Silicon (ARM64)

### dylib 收集的关键经验
1. **dylib** = dynamic library，macOS 的动态链接库（类似 Windows 的 .dll）
2. **homebrew ffmpeg 不自包含** - 依赖 90+ 个 dylib，全部要打包
3. **@rpath 引用要用 `install_name_tool -add_rpath`** 添加搜索路径
4. **awk 模式要包含 `@rpath/`**，否则会漏掉间接依赖
5. **递归扫描要稳态终止**（最多 5 轮），否则无限循环

### 完整步骤
1. `cargo build --release`
2. 递归收集 ffmpeg/ffprobe 的所有 dylib 依赖（包括 @rpath 间接依赖）
3. 拷贝到 `App/Contents/Frameworks/`
4. `install_name_tool -change` 替换绝对路径为 `@executable_path/../Frameworks/`
5. `install_name_tool -id` 修改每个 dylib 自身的 install_name
6. `install_name_tool -add_rpath` 添加统一的 rpath 搜索路径
7. codesign + xattr -cr
8. 验证：直接运行 `App/Contents/MacOS/ffmpeg -version` 成功

### 验证方法
```bash
./App.app/Contents/MacOS/ffmpeg -version  # 应无 dyld 错误
./App.app/Contents/MacOS/ffprobe -version  # 应无 dyld 错误
```

### 适用平台
- ✅ Apple Silicon (M1/M2/M3/M4)
- ❌ Intel Mac（evermeet.cx 不提供 ARM64；要单独支持 Intel 需要额外下载）
- ❌ Windows（需要类似但用不同工具）
