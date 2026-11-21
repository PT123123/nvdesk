<p align="center">
  <strong>nvdesk</strong>
  <br />
  Windows 11 原生动态桌面：视频壁纸压在图标之下 + 桌面歌词/时钟 + 图标显隐
  <br />
  无 .NET、无浏览器内核、无解释器——单文件 C++ 引擎 + Rust 壳
</p>

---

nvdesk = **报告路线B** 的实现 + **aura**（壁纸管理器）的完整融合。

| 进程 | 语言 | 职责 |
|---|---|---|
| `wallpaper-engine.exe` | C++20（`/MT` 静态，约 205KB） | 双拓扑挂载（Win10 Classic / Win11 24H2+ raised）、D3D11+DComp 渲染、MF 视频帧服务器、WIC 图片/GIF、歌词/时钟文字层、暂停策略、命名管道服务 |
| `aura.exe`（daemon，Rust） | 融合自 aura | 托盘、调度/轮换、六个图源、模式仲裁（image/shader/video）、歌词服务（SMTC→LRCLIB）、天气服务（Open-Meteo）、图标显隐/网格整理、引擎生命周期 |
| `aura-ui.exe`（Rust+Slint） | 融合自 aura | 设置窗（壁纸/RSS/设置/**视频** 四标签页）、壁纸选择器 |

## ⚡ 功能

- **视频壁纸压图标之下**：Win10～Win11 23H2 走经典 WorkerW 挂载；Win11 24H2+/25H2
  自动切换为抬升桌面方案（顶层窗口 + DComp topmost 目标，壁纸在 DWM 壁纸层之上、
  普通窗口与任务栏之下——25H2 上 Progman 子窗口不再合成，经典挂载已废，
  与 Wallpaper Engine 的兼容方案同构）。抬升方案运行期间桌面图标会被覆盖，
  shell 自动隐藏图标、停止壁纸时恢复。Explorer 崩溃自动重挂。
- **硬解零拷贝**：`IMFMediaEngine` 帧服务器直写交换链后台缓冲
- **桌面歌词**：任意 SMTC 播放器（网易云/QQ音乐/foobar2000/Edge/mpv…）→ LRCLIB 逐行淡入
- **桌面时钟**：DWrite 文字层，仅内容变化时重绘
- **桌面天气**：Open-Meteo（免 API key，走 `proxy`）→ 通用文本 widget（ABI v4 `NV_TEXT_FEED`），
  daemon 是唯一联网方，引擎只渲染字符串
- **widget 显示器锚定**：时钟/歌词/天气可各自指定放在哪块显示器（`monitor = 1..N`）
- **桌面格子（organizer，真图标路线）**：扫描桌面文件夹按类型分组（文档/图片/视频/
  音乐/压缩包/安装包/快捷方式/文件夹/其他），**把真实桌面图标移动进格子区域**
  （icons.rs 跨进程 ListView 搬运，与 Explorer 吸附收敛），格子背景由常驻线程的
  HWND_BOTTOM 分层窗口绘制（25H2 探针验证的唯一图标层之下合成槽位，仅变化时重绘，
  空闲零开销）。图标保持真实可交互：右键菜单/拖拽/重命名/删除全是 Explorer 原生。
  image 模式日常可用（video 模式下自动休眠），托盘开关，关闭自动还原图标布局
- **桌面便签**：多行文本便签（`note.text`，设置 UI 可编辑），引擎重启后自动恢复
- **系统监控**：CPU / 内存占用文本 widget（`GetSystemTimes` + `GlobalMemoryStatusEx`，
  默认 2s 刷新，仅变化时发送）
- **图标显隐**：托盘一键（`WM_COMMAND 0x7402` + FolderView 兜底）
- **图标网格整理**：托盘一键吸附回 Explorer 原生网格（自动推导格点原点，幂等），
  整理前自动快照原布局，可一键恢复
- **aura 原有能力全保留**：image 模式（`IDesktopWallpaper`）、shader 模式（wgpu）、
  wallhaven/bing/pixabay/RSS/目录图源、缓存/预取、收藏/屏蔽、Squirrel 安装
- **暂停策略**：全屏 / 锁屏 / 熄屏 / 电池（可选）/ 远程会话，暂停 30s 后释放交换链
- **无运行时证明**：`scripts/check-imports.ps1` 导入表白名单，出现
  `webview2/coreclr/python*/node/cef` 即构建失败

## 💾 构建

依赖：Visual Studio 2022（C++ 桌面开发 + CMake）、Rust stable（MSVC target）。

```powershell
scripts\build-release.ps1            # 引擎 → cargo → 导入表合规检查
```

产物：
- `build\Release\wallpaper-engine.exe`（单文件，导入表仅系统 DLL）
- `target\release\aura.exe` + `aura-ui.exe`（同目录含 `wallpaper-engine.exe` 副本）

## 🚀 使用

```powershell
# 1) 引擎单独冒烟（验证挂载）：桌面出现动态渐变，图标仍可点击
build\Release\wallpaper-engine.exe --demo
scripts\verify-desktop.ps1           # PrintWindow 截图 + 管道 NvStats

# 2) daemon：编辑 ~/.config/aura.hcl
#      renderer = "video"
#      video = { path = "C:/wallpapers/loop.mp4", muted = true }
#      lyrics = { enabled = true, offset_ms = 0 }
#      clock = { enabled = true, align = "top_right" }
target\release\aura.exe
```

模式互斥：`video` 时引擎持有桌面窗口；切回 `image`/`shader` 时引擎自动解挂保持常驻，
aura 接管。托盘菜单新增「桌面图标」「歌词」两个即时开关。

## 📝 配置（aura.hcl 新增段）

```hcl
renderer = "image" | "shader" | "video"

video = {
  path = "C:/wallpapers/loop.mp4"   # mp4/mkv/webm/gif/jpg/png；空 = 演示渐变
  muted = true
  volume = 300                      # 0-1000
  pause_fullscreen = true
  pause_lock = true
  pause_monitor_off = true
  pause_battery = false
  pause_remote = true
}

lyrics = { enabled = false, offset_ms = 0, align = "bottom_center", font_scale = 1000, monitor = 0 }
clock  = { enabled = false, align = "top_right",    font_scale = 1000, monitor = 0 }

# 天气 widget：Open-Meteo 免费 API，location 为任意可地理编码的城市名
weather = { enabled = false, align = "top_left", location = "北京",
            refresh_min = 30, font_scale = 1000, monitor = 0 }
```

## 明确不做（产品边界）

- **HTML/JS 网页壁纸**：任何宣称无浏览器内核却支持网页壁纸的实现都在偷偷起浏览器
  进程；本项目不做，产品文案写"HTML 子集"之前连子集也不做（报告 §6）。
- Lattice 式图标编排（拖拽分组/journal 事务）：v0.5 路线图。
- HEVC/AV1：依赖系统的商店视频扩展，缺失时引擎自检降级为演示渐变。

## 🧪 验收脚本

| 脚本 | 验什么 |
|---|---|
| `scripts\check-imports.ps1` | 导入表 ⊆ 系统 DLL（无运行时的硬证据） |
| `scripts\verify-desktop.ps1` | NvStats（topology/fps/内存/CPU/暂停位）+ 全屏合成抓图判定引擎像素
  （PrintWindow 在 Win11 24H2+ 触不到 DComp 视觉树，仅作图标层完整性检查） |
| `cargo test --workspace` | ABI 尺寸断言、LRC 解析、HCL 往返、图源/管线/调度 |

报告 R1-R5 验收标准的真机执行见 `docs/adr/0001-architecture.md`。

## 🗂 目录

```
engine/src/     C++ 引擎（desktop_host / dcomp_tree / media_player / image_player /
                scene_layers / power_policy / pipe_server / config / log / nvdesk_abi.h）
crates/         aura-core（融合）· aura（daemon，含 VideoRenderer）·
                aura-ui（融合）· nvdesk-bridge（abi/engine_client/lyrics/icons）
shaders/ assets/ packaging/   aura 原有资产（build.rs 路径依赖，原样保留）
scripts/        build-release / check-imports / verify-desktop
docs/adr/       架构决策记录
```

<small>License: MIT（沿袭 aura；engine 为本项目原创 MIT）</small>
