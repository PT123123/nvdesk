<p align="center">
  <strong>nvdesk</strong>
  <br />
  Windows 11 原生动态桌面：视频壁纸压在图标之下 + 桌面歌词/时钟 + 图标显隐
  <br />
  无 .NET、无浏览器内核、无解释器——单文件 C++ 引擎 + Rust 壳
</p>

---

nvdesk = **报告路线B** 的实现 + 上游 **Aura**（壁纸管理器）的完整融合，现已统一以 nvdesk 品牌发布。

| 进程 | 语言 | 职责 |
|---|---|---|
| `wallpaper-engine.exe` | C++20（`/MT` 静态，约 205KB） | 双拓扑挂载（Win10 Classic / Win11 24H2+ raised）、D3D11+DComp 渲染、MF 视频帧服务器、WIC 图片/GIF、歌词/时钟文字层、暂停策略、命名管道服务 |
| `nvdesk.exe`（daemon，Rust） | 融合自上游 Aura | 托盘、调度/轮换、六个图源、模式仲裁（image/shader/video）、歌词服务（SMTC→LRCLIB）、天气服务（Open-Meteo）、图标显隐/网格整理、引擎生命周期 |
| `nvdesk-ui.exe`（Rust+Slint） | 融合自上游 Aura | 设置窗（壁纸/RSS/设置/**视频** 四标签页）、壁纸选择器 |

## ⚡ 功能

- **视频壁纸压图标之下**：Win10～Win11 23H2 走经典 WorkerW 挂载；Win11 24H2+/25H2
  自动切换为抬升桌面方案（顶层窗口 + DComp topmost 目标，壁纸在 DWM 壁纸层之上、
  普通窗口与任务栏之下——25H2 上 Progman 子窗口不再合成，经典挂载已废，
  与 Wallpaper Engine 的兼容方案同构）。抬升方案运行期间桌面图标会被覆盖，
  shell 自动隐藏图标、停止壁纸时恢复。Explorer 崩溃自动重挂。
- **硬解零拷贝**：`IMFMediaEngine` 帧服务器直写交换链后台缓冲
- **桌面歌词**：任意 SMTC 播放器（网易云/QQ音乐/foobar2000/Edge/mpv…）→ LRCLIB 逐行淡入
- **桌面时钟**：DWrite 文字层，仅内容变化时重绘
- **桌面天气**：Open-Meteo（免 API key，走 `proxy`）→ 通用文本 widget（ABI v7 `NV_TEXT_FEED`），
  daemon 是唯一联网方，引擎只渲染字符串
- **widget 显示器锚定**：时钟/歌词/天气可各自指定放在哪块显示器（`monitor = 1..N`）
- **默认全动态**：静图在引擎里始终带程序化动效，所以每块屏默认都在动——目前有
  云层漂移、雨、雪、光尘四种（`video.effect = "clouds" | "rain" | "snow" | "dust"`，
  也可用 `video.screenEffects = [...]` 逐屏指定，序号为 EnumDisplayMonitors 序）。
  都是**画在图片之上**的叠加层：画面本身不缩放、不平移、不摇晃（没有运镜，
  `cover_rect` 已去掉 zoom/pan 参数，结构上无法移动背景）。只有显式
  `video.effect = "none"` 才得到纯静止帧。真视频**不**参与优先级倾斜
  （混合池里按顺序轮），需要时用 `video.preferMotion = true` 让 mp4 跳过照片。
- **逐屏独立壁纸**（ABI v12 `NV_SET_MEDIA_SLOT`）：每块显示器可以放各自的图片，
  各自的云层开关/漂移速度，各屏队列与轮换时钟互不干扰。`renderer = "image"` 走
  Windows `IDesktopWallpaper`（多屏各自应用，零成本）；引擎媒体模式（静态图 + 云层）
  走引擎槽位——一块共享 DComp 面上逐屏 cover 绘制，引擎进程崩溃/更新后会自动把
  各屏内容推回去。选择器的「应用到指定显示器」与逐屏收藏/记录对两种路径都生效。
  配了 `video.sources` 时每块屏也是各自的一份播放队列（每屏一条交换链 + 一个
  Media Foundation 引擎，共享 DXGI manager），各自按 `video.rotateMin` 换片。
- **桌面格子（organizer，真图标基座 · 2026-11-29 重做后默认）**：扫描桌面文件夹
  按类型分组（文档/图片/视频/音乐/压缩包/安装包/快捷方式/文件夹/其他），把
  **真实桌面图标**（Explorer ListView，永不隐藏）跨进程搬进每块显示器各自的
  格子区域（icons.rs 依赖序搬运 + 半格 lattice + settle 日志），玻璃卡片画在
  图标之下（孔洞穿透点击）。交互因此**全部是 Explorer 原生的**：右键菜单、
  拖放到任意窗口、F2 重命名、Delete、键盘与多选——全部免费。拖图标进另一张
  卡片即永久归组（快照 diff 检测拖放）；拖卡片标题/空白处只移动玻璃（松手后
  重排落位，拖拽不再联动图标）。每个分组可指定目标显示器（`groups[].monitor`，
  默认主显示器）。`organizer.virtual_icons = true` 切回旧的自绘卡片回退路线
  （隐藏真图标、自建交互）。守护：启动时若发现图标层被旧版本隐藏会自动恢复；
  退出/关闭虚拟路线时恢复图标。格子背景由常驻线程的 HWND_BOTTOM 分层窗口绘制
  （仅变化时重绘，空闲零开销），托盘/设置开关。
- **桌面便签**：多行文本便签（`note.text`，设置 UI 可编辑），引擎重启后自动恢复
- **系统监控**：CPU / 内存占用文本 widget（`GetSystemTimes` + `GlobalMemoryStatusEx`，
  默认 2s 刷新，仅变化时发送）
- **资源热点 Proctop**：桌面上的 CPU 占用排行（Top-N 进程 + 各自工作集内存）。
  守护进程每秒一次 `NtQuerySystemInformation(SystemProcessInformation)` 枚举全部进程，
  按进程名聚合后对 user+kernel CPU 时间做差分算出百分比，只在文本变化时推给引擎。
  首次采样只建基线（显示「采样中…」），禁用时重置基线。
  默认锚定到**竖屏显示器**——竖着的侧屏天生适合放一张纵向的排行表；
  没有竖屏时退回主屏。显示器选择器会直接列出真实设备（含分辨率与「竖屏/主屏」标记）。
- **更多桌面小组件**（ABI v7，全部本地采集、无需联网）：
  - **日历**：当日年月日 + 星期，或整月网格（今日用 `[ ]` 标出，`value = "month" | "date"`）
  - **网速**：`GetIfTable2` 累计字节差分，实时上/下行速率，自动跳过环回与断开的网卡
  - **磁盘**：`GetDiskFreeSpaceExW` 逐盘占用率与容量（`value = "C:,D:"` 过滤，留空 = 所有固定盘）
  - **运行时长**：`GetTickCount64` 开机时间，`N天 HH:MM:SS`
  - **倒计时**：`value = "YYYY-MM-DD 事件名"`，自动算出还剩/已过多少天
  - **电量**：`GetSystemPowerStatus` 百分比 + 充放电状态与剩余时间（台式机无电池自动隐藏）
  - 六个组件共用引擎通用文字槽（slot 3..8），daemon 仅在文本变化时推送，空闲零开销；
    设置窗「视频」页可逐个开关、设对齐/字号/显示器/刷新间隔
- **桌面组件直接交互**：每个组件按实测文字盒生成一个不可见的输入 overlay
  （`nvdesk_widget_input`，`WS_EX_NOACTIVATE | WS_EX_LAYERED`，不挡周围桌面点击）：
  悬停渐显玻璃提示（`LWA_ALPHA` 1→26→40）、拖拽移动（拖动中 overlay 跟手，
  偏移写入引擎 INI `[widgets] <name>_offset_x/y`，重启后恢复；daemon 重推 upsert 不含偏移，
  位置不会被覆盖）、双击打开设置 UI、右键弹出组件菜单
  （隐藏「xx」/重置位置/打开设置）。引擎窗口为 Per-Monitor V2 DPI aware（见
  ADR 0001：混合 DPI 多屏下必须全物理坐标，否则 overlay 的 hit-test 与视觉区域错开）。
  菜单「隐藏」经 `WM_APP+4` 即时通知托盘事件循环，走既有 HCL 写回 + 热重载路径，
  引擎侧同时清屏即时反馈，不再需要等 daemon 轮询
- **桌面股票行情**：东方财富 push2 行情（免 API key）→ 通用文字 widget（ABI v7
  `NV_WIDGET_STOCKS`，slot 9）。自选列表写在 `stocks.value`（`1.000001,600519,hk00700,usAAPL`，
  沪深/港/美代码自动识别），daemon 每 `refresh_sec` 秒拉一次并格式化
  「上证指数 3533.79 ▼1.23%」，引擎只渲染字符串；联网失败自动退避重试
- **接管桌面右键菜单**：10ms 轮询线程识别落在桌面（Progman / SHELLDLL_DefView / WorkerW /
  引擎窗口）上的右键，关掉 Explorer 的原生菜单后弹出 nvdesk 菜单：下一张壁纸 / 打开设置 /
  桌面组件（时钟·歌词·天气·便签·系统监控·日历·网速·磁盘·运行时长·倒计时·电量·股票，
  每项带勾选） / 桌面格子开关 / 重新整理格子 / 图标整理 / 恢复图标位置 / 退出。
  勾选状态用真实配置解析器读出，改动直接写回 `~/.config/nvdesk.hcl` 并热重载，
  菜单、组件服务与引擎渲染始终一致；图标上的右键仍留给 Explorer
- **图标显隐**：托盘一键（`WM_COMMAND 0x7402` + FolderView 兜底）
- **图标网格整理**：托盘一键吸附回 Explorer 原生网格（自动推导格点原点，幂等），
  整理前自动快照原布局，可一键恢复
- **nvdesk 原有能力全保留**：image 模式（`IDesktopWallpaper`）、shader 模式（wgpu）、
  wallhaven/bing/pixabay/RSS/目录图源、缓存/预取、收藏/屏蔽、Squirrel 安装
- **有主题的动态场景**（shader 模式，`scenes/*.scene.json` = 核心动效 + 调色层，
  每个都能一眼说出是什么，拒绝“为了动而动”的抽象噪声）：
  **黑洞**（Black Hole：专用核心——事件视界暗影 + 光子环 + 多普勒增亮的
  吸积盘 + 引力透镜星场）、**极光夜 / 极光玻璃**（Aurora Night / Glass）、**月下海浪**（Moon Tide）、
  **深海**（Deep Ocean）、**落日潮汐**（Sunset Tide）、**雨夜窗**（Storm Night）/
  **雨滴玻璃**（Rain Glass）、**萤火黄昏 / 琥珀萤林**（Firefly Dusk / Amber Grove）、
  **昼夜天空循环**（Sky Cycle）、**黎明天空**（Dawn Sky）、**洞穴辉光**（Cave Glow）、
  **星场漂流**（Star Drift）、**星巢**（Star Nest）、**深空**（Deep Space）。
  场景 = `scene-cores/*.glsl` 核心 + 渐变/胶片颗粒/暗角调色层，新增主题只需一个 JSON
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
- `target\release\nvdesk.exe` + `nvdesk-ui.exe`（同目录含 `wallpaper-engine.exe` 副本）

## 🚀 使用

```powershell
# 1) 引擎单独冒烟（验证挂载）：桌面出现动态渐变，图标仍可点击
build\Release\wallpaper-engine.exe --demo
scripts\verify-desktop.ps1           # PrintWindow 截图 + 管道 NvStats

# 2) daemon：编辑 ~/.config/nvdesk.hcl
#      renderer = "video"
#      video = { path = "C:/wallpapers/loop.mp4", muted = true }
#      lyrics = { enabled = true, offset_ms = 0 }
#      clock = { enabled = true, align = "top_right" }
target\release\nvdesk.exe
```

模式互斥：`video` 时引擎持有桌面窗口；切回 `image`/`shader` 时引擎自动解挂保持常驻，
nvdesk 接管。托盘菜单新增「桌面图标」「歌词」两个即时开关。

## 📝 配置（nvdesk.hcl 新增段）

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

# 本地数据小组件（全部可选，value 为组件专属参数）
calendar  = { enabled = true, align = "top_left",    monitor = 0, value = "month" }
network   = { enabled = true, align = "top_right",   monitor = 0, refresh_sec = 2 }
disk      = { enabled = true, align = "top_left",    monitor = 0, refresh_sec = 60, value = "C:,D:" }
uptime    = { enabled = true, align = "bottom_left", monitor = 0, refresh_sec = 60 }
countdown = { enabled = true, align = "top_center",  monitor = 0, value = "2027-01-01 元旦" }
battery   = { enabled = true, align = "top_right",   monitor = 0, refresh_sec = 30 }

# 股票行情 widget：东方财富 push2（免 API key），value 为自选代码列表
# 代码前缀：sh/sz/hk/us（"sh600519"），或直接写交易所.代码（"1.000001"）
stocks    = { enabled = true, align = "top_right",   monitor = 0, refresh_sec = 60,
             value = "1.000001,0.399001,600519,usAAPL" }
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
crates/         nvdesk-core（融合）· nvdesk（daemon，含 VideoRenderer）·
                nvdesk-ui（融合）· nvdesk-bridge（abi/engine_client/lyrics/icons）
shaders/ assets/ packaging/   nvdesk 原有资产（build.rs 路径依赖，原样保留）
scripts/        build-release / check-imports / verify-desktop
docs/adr/       架构决策记录
```

<small>License: MIT（沿袭 nvdesk；engine 为本项目原创 MIT）</small>
