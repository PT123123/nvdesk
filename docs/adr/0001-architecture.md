# ADR 0001 — nvdesk 架构：C++ 引擎 + nvdesk（Rust）壳的混合方案

日期：2026-11-21
状态：已采纳（v0.1）
来源：`Windows 11 桌面自定义原生无运行时方案技术选型研究报告`（路线B）

## 背景

nvdesk 的目标：动态壁纸压在图标之下 + 桌面歌词/时钟组件 + 图标显隐，硬指标是
"无运行时"（无 CLR/浏览器内核/解释器/JIT/GC）与"内存与 CPU 第一"。

本地已有的 `nvdesk`（hmerritt/nvdesk，Rust）提供了 image 模式（`IDesktopWallpaper`）、
shader 模式（wgpu + WorkerW 挂载）、六个图源、托盘与 Slint 设置窗，但缺视频壁纸、
Win11 24H2+ raised-desktop 分层挂载、Explorer 自愈、歌词/时钟与图标显隐。

## 决策

**路线B：C++20 引擎 + Rust 壳，两进程，命名管道定长协议。**

1. `wallpaper-engine.exe`（C++20，MSVC `/MT /O2 /GL /LTCG`，无运行时）
   * 双拓扑挂载：`WS_EX_NOREDIRECTIONBITMAP` 探测 Progman → 24H2+ 分层子窗
     （`WS_EX_LAYERED` + `LWA_ALPHA 0xFF` + DComp 压到 `SHELLDLL_DefView` 之下）
     / Classic `0x052C` + WorkerW。**禁止把 0x052C 返回值当成功判据**，
     挂载成功以 `GetAncestor()` 校验 + `PrintWindow(Progman)` 验收。
   * 渲染：单 D3D11 设备（BGRA|VIDEO）→ 单 `IDCompositionDevice` → 单 vblank 节拍；
     视频 = `IMFMediaEngine` 帧服务器（`OnVideoStreamTick` → `TransferVideoFrame`
     直写交换链后台缓冲，零拷贝）；图片/GIF = WIC 解码 → D2D 画 `IDCompositionSurface`；
     歌词/时钟 = DWrite/D2D 文字层，**只在内容变化时重绘**。
   * 暂停策略：全屏（前台窗口矩形覆盖 + 白名单）/锁屏（WTS）/熄屏/电池/远程/手动，
     暂停后 30s 释放交换链（对照 FeatherWall 暂停反例）。
   * IPC：`\\.\pipe\nvdesk-engine`，560B `NvCmd` / 176B `NvStats` 定长消息。
2. `crates/nvdesk-bridge`（Rust）：ABI 镜像（编译期尺寸断言）、管道客户端、
   SMTC→LRCLIB 歌词服务（QPC 校准逐行下发，非每帧）、图标显隐（0x7402 + FolderView）。
3. nvdesk daemon 融合：`renderer = "image" | "shader" | "video"`。**模式互斥仲裁**：
   任何时刻只有一个进程持有桌面窗口；video→其它模式时发 `NV_SET_MEDIA("")`
   引擎解挂但保持常驻，daemon 退出时发 `NV_EXIT`。

## 引擎的宿主关系：桌面组件跟着托盘走

引擎画的两样东西都在用户桌面上：壁纸条带 + 桌面组件卡片（资源热点 / 时钟 /
天气…）。它们只有托盘图标这一个控制入口，所以生命周期必须跟着托盘：

* **托盘是总闸**：没有托盘图标（`--no-tray`）就不启动引擎，桌面上一件
  nvdesk 的东西都不出现。
* **引擎不能比 daemon 活得久**：`EngineClient` 藏在 `Arc` 里（歌词 / 天气 /
  行情服务也持有引用），daemon 退出时 `Drop` 往往跑不到，`NV_EXIT` 发不出去，
  引擎就成了孤儿——继续挂着桌面条带、继续画组件卡。退出路径因此显式调用
  `EngineClient::shutdown()`：发 `NV_EXIT` → 等引擎真的消失（自己 spawn 的
  可以按 PID 杀，接管的只能等管道实例消失）→ 再退。
* **孤儿看门狗（引擎侧兜底）**：daemon 被强杀 / 崩溃时没人能说再见，引擎
  在管道上连续 10s 没有客户端就自己退出（`--demo` 独立冒烟模式豁免）。

规则一句话：**托盘图标不在，桌面组件就不在。**

## 为什么不是其它方案

* fork Lively/FeatherWall：.NET/WebView2，违反硬指标，排除（仅作数据对照）。
* 全 Rust（路线C）：MF 的 COM 样板需手写，工期 +5~8 人日，且窗口外壳已有
  大量成熟 Rust 代码（nvdesk），C++ 只补引擎缺口是最小改动路径。
* 单进程（路线A）：歌词/图库/下载等"字符串与网络重活"全压进 C++，长期可维护性差。

## AURA 信息架构的取舍

本地 nvdesk 与报告点名评审的 C# AURA 无关；其**图源适配层 + 虚拟化列表 + 轮换状态机**
原本就是本项目复用的资产，无需"借鉴迁移"。MVVM 层不引入任何新依赖。

## 规避项（写进 CI）

* `scripts/check-imports.ps1`：导入表白名单，出现 `webview2/coreclr/python*/node/cef`
  即构建失败。
* 禁每组件一个 HWND + `SetTimer` 轮询：所有组件挂同一 DComp Commit 节拍。
* 禁轮询 `SysListView32` 快于 500ms（本轮未做编排，仅显隐切换，无轮询）。
* 禁把 0x052C 当唯一挂载路径；禁在 DllMain 里挂载。

## 已知偏离（记录在案）

* 多屏：v0.1 用单窗覆盖虚拟桌面（与 nvdesk shader 的 `desktop_scope = virtual` 同
  语义），报告要求的"逐屏独立交换链/逐屏冻结"留到 v0.7。
* UPX：报告禁用，本项目遵循（体积 205KB 已足够小）。
* 歌词跨进程带宽：逐行（约每次切行 1KB）而非每帧，满足 <1KB/s 上限。

## 测试资产

* 引擎 `--demo` 渐变 + `scripts/verify-desktop.ps1`（PrintWindow + NvStats）。
* `cargo test -p nvdesk-bridge`（ABI 尺寸、LRC 解析、截断、描述格式）。
* nvdesk 原有测试套件保持绿色（TestServer 类测试偶发端口竞争为上游已知问题）。

## 增量决策（v0.2，2026-11-21）

**ABI v3 → v4**：新增 `NV_WIDGET_TEXT`(kind=2) 与 `NV_TEXT_FEED`(cmd=12)。
天气/RSS 等"字符串小组件"由 daemon 唯一联网获取，引擎只渲染 UTF-16 文本
（`\n` 换行）——维持"引擎哑渲染器"边界（当时结构体为 560/176）。

**ABI 扩展（proctop 详细面板）**：`NvCmd.path` 从 260 扩到 2048 个 `wchar_t`
（命令 560 → 4136 字节），`NvStats` 仍为 176 字节。此前 259 字符上限会把多行
进程表截断成 2~3 行；扩大后一次可送完整 Taskinformer 风格表格。

**ABI 扩展（proctop 图表）**：新增 `NV_GRAPH_FEED`(cmd=18)，`a[0]` = 序列
（0 = CPU、1 = 内存、2 = GPU、3 = 磁盘 I/O），`a[1]` = 点数，`a[2]` = 严重度
（0 正常 / 1 警戒 / 2 危险，由 daemon 按阈值判定），`path[]` 直接复用为
0..1000 的高度数组（每千分之一满量程）。引擎把各序列画成卡片底部的矢量
面积图（D2D 路径 + 折线 + 顶部/基线参考线），并按严重度把折线、标签换成
琥珀/红色；空序列表示该指标不可用（例如没有 WDDM GPU 计数器），卡片高度
随有效序列数收缩。阈值只在 daemon 一处定义，文字层的 `!` / `!!` 标记与
图线颜色因此天然一致。GPU 占用走 PDH `\GPU Engine(*)\Utilization Percentage`，
按（适配器, 引擎）分组求和后取最大值，接近任务管理器的口径。
两个坑：（1）**不能用 `▁▂▃▄▅▆▇█` 等块字符画图**——DWrite 对 U+2581..U+2588
走字体回退，回退字体的 advance 约为等宽字符的 1.5 倍，整行宽度随之变化，
居中的表格列会整体漂移；进程条因此改用 ASCII `#`。（2）文本与图形共用
同一个 DComp 文本层，所以 proctop 的卡片绘制器同时负责画卡片、画图、画字，
文字段落改为顶部对齐并预留图表带，卡片高度 = 行数 × 行高 + 图表带，避免
文字压到图上。

**ABI v4 → v5（桌面整理组件）**：
- `NV_WIDGET_SYSMON`(kind=3)/`NV_WIDGET_NOTE`(kind=4)：通用文本 widget 槽位化
  （引擎 `text_slots[3]`），`NV_TEXT_FEED` 用 `a[0]` 携带槽位 kind；便签/系统监控
  由 daemon 服务线程周期 re-assert（引擎重启后自恢复）。
- `NV_BOX_BEGIN/META/ITEM/COMMIT/HOVER`(cmd=13..17)：**已封存**。最初实现是
  "引擎渲染影子桌面"（图标隐藏、引擎画副本、轮询模拟点击）——违背 v0.5 路线图
  的 Lattice 式真图标编排，且寄生在实验性 video 顶带上。协议保留但 daemon 不再
  下发。真图标路线见下。
- **daemon 进程改为 PerMonitorV2 DPI aware**（main 入口
  `SetProcessDpiAwarenessContext`）：无此声明时 EnumDisplayMonitors/GetCursorPos
  被系统 DPI 虚拟化，与引擎（PerMonitorV2，物理坐标）错位——真机实测格子整体
  偏移一个列宽。图标整理（跨进程 ListView 消息）不受影响，仍是物理坐标。
- 引擎新增调试开关 `NVDESK_CAPTURE_VISIBLE=1`（daemon 环境变量继承）：跳过
  `WDA_EXCLUDEFROMCAPTURE`，让 CopyFromScreen 能验证引擎像素；正常运行保持排除。

**organizer v0.5 真图标路线（Lattice 式编排的首个闭环）**：
- **25H2 壁纸层探针（examples/wallpaper_probe.rs）三条结论**：①顶层
  HWND_BOTTOM 普通 GDI 窗口在分层 Progman 下正常合成（壁纸之上、图标之下、
  一切普通窗口之下）——格子背景的渲染槽位；②WS_EX_LAYERED 常量 alpha 生效；
  ③0x052C WorkerW 路线死亡（不再生成第二个 WorkerW）。
- **25H2 桌面是标签感知的流式布局**：LVM_GETITEMSPACING 实测 (75,103)（旧值
  150x244 的半格），绝对目标位置被流式引擎近似修正（±一个标签宽），多遍重试
  也不收敛——绝对格子排布在 25H2 上做不到。对策：**移动 → 实测落点 → 按各类别
  图标实际位置的外接矩形画面板**（"移动-测量-描绘"），面板永远贴住真实图标。
- **LVM_GETITEMSPACING 双候选**：wParam 0/1 分别返回小/正常图标间距，当前生效
  网格取"最能解释现有图标位置"的那档（derive_lattice 命中数比较）。
- **格子背景窗口（boxbg）**：常驻工作线程 + 命令通道；线程退出会销毁它拥有的
  所有窗口（实测：窗口创建在临时 arrange 线程上，线程结束即消失）。绘制走
  WM_PAINT（静态状态 + BeginPaint）+ 30ms PeekMessage 泵——纯手工 GetDC 绘制
  在 SetWindowRgn 失效重建后会被丢弃。`SetWindowRgn`（圆角面板并集）+
  `LWA_ALPHA 200`，`HWND_BOTTOM` + `SW_SHOWNA`，空闲零开销。
- 图标显隐沿用 iconHider/IconSwitch 路线；`save_restore_point`（icon-positions.txt
  + .prev 备份）在任何移动前落盘，托盘「恢复图标位置」/关闭格子即还原。

**渲染循环虚拟屏几何跟踪**：WM_DISPLAYCHANGE 只重挂窗口、不会 resize DComp 树
（交换链/媒体面/文字层保持旧尺寸）。渲染循环每帧轮询 `SM_CXVIRTUALSCREEN`，
变化时 `resize()` 并强制时钟/歌词/文字层重绘——比消息传递稳，顺带覆盖热插拔/RDP。

**widget 显示器锚定**（`NvCmd.monitor` 启用）：0 = 整个虚拟桌面（兼容旧行为），
1..N = 渲染线程 `EnumDisplayMonitors` 枚举的显示器矩形。时钟/歌词/天气可分屏放置。

**逐屏壁纸槽位**（ABI v12 起，`NV_SET_MEDIA_SLOT = 22`）：一个物理显示器一份
壁纸。命令按同一套 1..N 编号寻址（`monitor` 字段），`path` 是该屏的图片，
`flags` 的 `CLOUDS`/速度按槽位生效；`monitor = 0` + 空 path = 清空全部槽位、
回到整桌单一来源。引擎侧是 `std::map<int, MediaSlot>`（每槽一个 `ImagePlayer`
+ 自己的云层开关/速度），绘制仍是**一块共享 DComp 面**：每槽裁到自己的显示器
矩形内 cover 绘制——没有 N 块交换链，也没有 N 次 commit。daemon 侧每个显示器
一个 `RotationManager`（`crates/nvdesk-core/src/slots.rs`），因此各屏队列与
轮换时钟都独立（`PersistedState.slots` 存游标）。混合路径是有意为之：
`renderer = "image"` 继续用 Windows `IDesktopWallpaper`（零成本、图标可见、
截图正常），只有引擎媒体模式走槽位——因为 25H2 raised 拓扑下引擎的任何不透明
内容都会盖住图标并触发 `WDA_EXCLUDEFROMCAPTURE`（见 desktop_host.cpp 的实测
注释）。

**raised 条带几何看门狗（2026-11-27 真机发现）**：渲染循环对顶层条带的校验
原来**只看原点**，不看尺寸。窗口若被 Explorer 重启之类的路径改成 Progman 客户区
大小（本机 3480x1085，横跨两块带图标的屏），原点会被反复"修好"而尺寸永远短一截，
于是**主显示器一直露在引擎之外**（实测主屏区域静态，另两屏正常动）。现在按虚拟屏
四项（x/y/w/h）全部校验并强制 `SetWindowPos(HWND_BOTTOM, vx, vy, vw, vh)`。

**真机验证方式**：必须 `NVDESK_CAPTURE_VISIBLE=1` 起调试实例，否则 BitBlt/CopyFromScreen
截到的是 shell 静态壁纸（引擎条带被 WDA_EXCLUDEFROMCAPTURE 排除，这是设计行为）。
验证脚本：`tools/mon_layout.ps1`（物理屏布局）、`tools/region_probe.ps1`（逐屏内容指纹 +
帧间变化）、`tools/motion_probe.ps1`（细粒度运动检测）。

**背景图固定，结构上不可移动（2026-11-26）**：`ImagePlayer::cover_rect()` 的
zoom/pan 参数已删除——居中 cover 裁剪是唯一行为，调用点无法再"缓慢推轨"。同
一批修复还包括**跨屏分配顺序**：`switch_pass` 与 `apply_manual_wallpaper` 必须用
backend 自己的枚举序（`monitor_ids()`），而不是用户拖拽后的 chip 序
（`monitor_keys_for`）；本机两种顺序不同，用错会把每屏的图放到隔壁屏上。

**特效是叠加层，不是运镜（2026-11-26 用户要求）**：动效只画在图片之上，画面
本身永不缩放/平移/摇晃。引擎有 `CloudLayer`（云层）与 `ParticleLayer`
（`engine/src/particle_layer.cpp`：rain/snow/dust，粒子位置是「墙钟 + 每颗粒子
种子 hash」的纯函数，无需跨帧状态）。效果 id 走 `NV_SET_MEDIA_SLOT` 的 `rgba`
字段（`NV_EFFECT_NONE/CLOUDS/RAIN/SNOW/DUST`），`a[3]` 仍是速度；云层同时保留
旧的 CLOUDS 标志位兼容旧调用方。效果是全局配置（所有槽同一种），粒子层在首帧
按需构建、逐帧 ~15fps 重绘。

**「默认全动态」的实现方式（2026-11-26）**：动效不属于内容而属于渲染——静图
在引擎里永远带程序化动效（默认云层），因此每块屏默认都在动；只有显式
`video.effect = "none"` 才是纯静止帧。**所有**往槽位发图的路径都必须带上效果标
志（轮换 `push_display_slots`、手动 `apply_manual_wallpaper`、自愈
`heal_engine_slots`、播放列表 `apply_playlist_action`）——后者曾经漏掉，导致
「静图目录 + 云层」配置下每屏都是死图。真视频不参与优先级倾斜：
`video.preferMotion` 默认 false（要开才让混合池里的 mp4 跳过照片），
`VideoCandidate::is_motion()` 按扩展名区分动/静。

逐屏**视频**用同一套命令：每个视频槽是自己的 composition swapchain
（`DCompTree::ensure_slot_layer`，尺寸/偏移对齐该显示器矩形，visual 位于整桌
视频层之上、media surface 之下），自己的 `MediaPlayer` + `EngineNotify`，
全部共享同一个 `IMFDXGIDeviceManager`（多实例共享未实测）。playlist 侧
`video_playlist.rs` 给每块屏一份队列与计时（`PlaylistState.monitors`），新增屏
从不同偏移开始，避免两屏 opening 在同一帧。

**两套显示器编号必须显式翻译**：引擎的槽位序号 = `EnumDisplayMonitors` 序，
daemon 的稳定 key = `IDesktopWallpaper` 序——本机实测两者**不一致**
（前者 [DISPLAY1, 主屏, DISPLAY3]，后者 [DISPLAY1, DISPLAY3, 主屏]）。所以
`WindowsWallpaperBackend::monitor_slots()` 按**虚拟屏矩形配对**（同进程内两
种枚举坐标系一致），而不是按位置；镜像屏共享矩形时用「匹配即消费」保证唯一。
矩形配对的测试必须先置 Per-Monitor-V2（否则 DPI 虚拟化的矩形对不上）。引擎
进程被替换（崩溃/更新）后槽位随之消失，daemon 的 2s tick 会用
`heal_engine_slots()` 依据自己记录的 `last_path` 重推（30s 冷却，判定抽成
`should_heal()` 单测）。视频槽的交换链每帧由 `fit_slot_layer()` 对照当前显示器
矩形校准——分辨率/DPI 变化不会让画面一直拉伸。各屏时钟在武装时按
`interval × index / N` **错峰**，所以「独立轮播」不只是队列独立，切换时机也
不再齐步走。

**图标网格整理**（bridge `icons.rs`）：跨进程 SysListView32 操作
（VirtualAllocEx + LVM_GETITEMPOSITION 读、LVM_SETITEMPOSITION/32 写）。
实测 Win11 25H2 三个关键事实：
1. `FolderView` 在 `SHELLDLL_DefView` 之下（顶层 host 直下找不到）；
2. Explorer 会把移动坐标吸附到自己的标签感知网格，格点目标被原样接受、
   离格目标被不可预测地修正——因此格点原点从图标群取模众数推导；
3. 二次收敛依赖**持久化槽位顺序**（吸附后重排序会永久震荡）。
整理前快照至 `%LOCALAPPDATA%\nvdesk\icon-positions.txt`（保留一代 .prev），
托盘「恢复图标位置」可回滚。残余≤半格容差视为就位。

**验收工具**：PrintWindow(PW_RENDERFULLCONTENT) 在 24H2+ 触不到 DComp 视觉树
（25H2 实测只截到静态壁纸层），verify-desktop.ps1 改为 CopyFromScreen 全屏
合成抓图 + NvStats 暂停位解码；PrintWindow 仅保留为图标层完整性检查。

## 增量决策（v0.3，2026-11-21 深夜——25H2 渲染管线重建）

**Win11 25H2（build 26200）上经典挂载全部失效**（真机逐一测量）：
1. `0x052C` 任何参数变体都不再产生 WorkerW（全行业已知问题，Wallpaper Engine/Lively
   均受影响并发布兼容修复）；
2. `SetParent` 进 Progman 的子窗口（GDI / DComp 目标 / DXGI 交换链三种内容路径）
   一律不合成上屏——25H2 的"抬升桌面"把壁纸+图标画进 DWM 层，盖住一切子窗口；
3. `Progman` 只覆盖带图标的显示器区域（本机 3480x1085 跨两屏，不含主屏），
   子窗口坐标按父客户区裁剪——旧代码用虚拟屏绝对坐标，窗口整体被裁没。

**可用方案（真机验证红屏上屏成功，与 Wallpaper Engine 的 24H2 兼容方案同构）**：
窗口保持 TOP-LEVEL 不挂载 → 覆盖虚拟屏 → `HWND_BOTTOM` → DComp 目标
`CreateTargetForHwnd(hwnd, topmost=TRUE)`。内容合成于 DWM 壁纸层之上、
普通窗口与任务栏之下（mspaint/任务栏均在红墙之上实测）。图标被覆盖，
shell 在壁纸运行期间隐藏桌面图标、停止时恢复（nvdesk-bridge icons 桥）。

**连带修复**：
* `CreateBitmapFromDxgiSurface` 传显式 `D2D1_BITMAP_PROPERTIES1` 时
  `dpiX/dpiY=0` 触发 E_INVALIDARG——**必须传 nullptr** 让 D2D 从表面推断
  （隔离探针测得：32x32 成功 / 6976x2176 失败，与尺寸无关，是 props 的坑）。
* DComp 表面 `BeginDraw` 的局部 update rect 必须落在瓦片边界，探针用全表面。
* `NV_SET_MEDIA` 增加 `flags bit0 = NV_SET_MEDIA_FLAGS_DEMO`：空路径 +
  该标志 = 演示渐变；空路径无标志 = 解挂（模式仲裁语义）。修复了
  daemon 下发空路径导致引擎立刻解挂、demo 模式永远到不了渲染循环的断裂。
* `NvStats` 暂停位解码；`verify-desktop.ps1` 改 CopyFromScreen 全屏合成抓图。

**歌词源**：lrclib.net 在本网络不可达且代理可能宕机——增加 NetEase 音乐
直连备用源（搜索→歌词→标准 LRC，复用同一解析器），proxy 宕机时歌词依然工作
（真机：Rick Astley 57 行加载成功）。

**验证方式教训**：此前会话的"挂载验证"全是程序化检查（GetAncestor/topology），
从未像素级确认。本日起真机验收以 CopyFromScreen 合成抓图为准。

### v0.3 补充（真机第一轮用户反馈后）

1. **DComp 目标必须延迟到挂载完成后创建**：目标在窗口还是隐藏 100x100 存根时
   创建（引擎原流程），topmost 位置不生效——内容绘制、提交成功但永不上屏。
   正确顺序：mount（定位+显示）→ 渲染线程 attach_target(topmost)。
   topmost 标志在 attach 时从 host 读取（mount 前它是 false）。
2. **boot 路径同样要带 NV_SET_MEDIA_FLAGS_DEMO**：--demo 启动时 boot 命令的
   空路径没有标志，被 handle_command 当成解挂——引擎自己把自己藏了。
   （与 daemon 路径同一语义坑，两处都要带标志。）
3. **桌面右键**：壁纸窗口覆盖桌面，右键被吞。wnd_proc 将 WM_CONTEXTMENU
   转发给 SHELLDLL_DefView（跨 Progman/WorkerW 两种宿主查找），桌面菜单照常弹出。
4. **演示渐变更醒目**（橙/青/紫，12s 轨道）——原配色太接近用户深色壁纸。
5. dev 实例托盘 tooltip 标注 "nvdesk 桌面引擎 (dev)"，与正式版 Nvdesk 并存可辨。

### v0.3.1（2026-11-21 用户反馈后——鼠标卡顿根因与产品决策）

**鼠标卡死的真凶是 WH_MOUSE_LL 钩子本身**：LL 钩子在安装线程上下文同步回调，
即使回调体只有一次整数比较（被动钩子），每个鼠标事件也被量化到钩子线程的
调度延迟——实测注入探测 **p50 从 0.3ms 恶化到 50.2ms（170 倍）**，而
CPU/GPU 表显为零（卡在调度等待而非计算）。移除钩子改用普通轮询线程
（10ms GetAsyncKeyState + WindowFromPoint），输入路径零影响（p50=0.3ms
恢复基线）。轮询线程负责：检测桌面右键 → 关闭 Explorer 桌面菜单 → 弹出
nvdesk 同款菜单（覆盖桌面右键行为，用户要求）。

**产品决策：25H2 上 video 模式默认禁用**。实测矩阵（7 种 HWND 方案）中
唯一可见的渲染槽位（topmost 带）代价 = ~50ms 输入量化 + 部分截图工具白屏
（现以 WDA_EXCLUDEFROMCAPTURE 缓解后者：截图工具完全忽略引擎窗口，看到
静态壁纸）。`video.force_raised_render`（默认 false）作为实验开关；
关闭时 daemon 主动拒绝 video 并回退 image 模式（错误信息含解决办法）。

**指标**：nvdesk-bridge::input_probe（SendInput 注入→GetCursorPos 反射
计时），video 运行期间每 5s 采样 10 次并记录 p50/max，>30ms WARN——
用户可从日志直接观察"壁纸运行 vs 停止"的输入延迟因果。探针实现注意：
SendInput 绝对坐标默认映射主屏 + DPI 虚拟化，反射判定用 ±2px 容差。

### v0.4（2026-11-22——股票行情组件与桌面右键接管）

**1. ABI 升到 v7，新增 `NV_WIDGET_STOCKS`（slot 9）**

通用文字槽从 9 个加到 10 个（`NVDESK_TEXT_SLOT_COUNT = 10`），引擎侧新增
`NV_WIDGET_STOCKS = 11`（kind − `NV_WIDGET_TEXT` = slot 9）。

**顺带修掉一个存量 bug**：引擎 `apply_command` / 管道侧的 kind 上界写死成
`NV_WIDGET_NOTE`（slot 2），于是 calendar / network / disk / uptime / countdown /
battery 六种 upsert 全被丢弃——组件配置写对了、daemon 也推了，屏幕上就是不出来。
现在两处统一用 `NV_WIDGET_LAST_GENERIC`（`NV_WIDGET_TEXT + NVDESK_TEXT_SLOT_COUNT - 1`），
并在头文件里写明"上界检查不得再硬编码某个 kind"。Rust 侧
（`crates/nvdesk-bridge/src/abi.rs`）同步镜像并加了
`NV_WIDGET_STOCKS == NV_WIDGET_TEXT + 9` / `NV_WIDGET_LAST_GENERIC == NV_WIDGET_BATTERY + 1`
的编译期断言。

**2. 股票行情：东方财富 push2**

- 端点 `https://push2.eastmoney.com/api/qt/ulist.np/get`，字段
  `f1,f2,f3,f4,f12,f13,f14`，返回 UTF-8 JSON，**无需 API key**。
- 市场号：1 = 沪、0 = 深、116 = 港、105 = NASDAQ、106 = NYSE。
- 价格是定点数：`f1` 是小数位数，`f2 / 10^f1` 才是价格，`f3` 是百分比×100。
- 代码归一化在 `nvdesk-core/src/stocks.rs`：`sh/sz/hk/us` 前缀、6 位裸代码按首位
  猜沪深（6/5/9 → 沪，其余 → 深）、`市场.代码` 直通；美股同时探测 105 与 106，
  先命中者保留（同代码去重）。
- 联网方仍然只有 daemon（与天气/歌词同一条纪律）：引擎只收字符串。
  daemon 侧独立线程 + current-thread runtime 拉取，失败退避 120s，
  文本不变不重推（与天气服务同构）。

**3. 接管桌面右键菜单**

- 沿用 v0.3.1 的 10ms 轮询（**不用 LL 钩子**，钩子会把输入量化到 50ms），
  但把命中类补全为 `Progman / SHELLDLL_DefView / WorkerW / nvdesk_engine_window`：
  引擎持有桌面时，点击落在引擎窗口上，只认 shell 类就永远等不到。
- 流程：右键落下 → 等松开 → 等 140ms 让 Explorer 的 `#32768` 菜单弹出 →
  关闭它 → 用 `WM_DESKTOP_MENU`（带点击坐标）把菜单请求投给托盘 HWND →
  `TrackPopupMenu(TPM_RETURNCMD)`。
- 菜单内容：下一张壁纸 / 打开设置 / **桌面组件子菜单**（12 个组件，带勾选）/
  桌面格子开关 / 重新整理格子 / 图标整理 / 恢复图标位置 / 退出。
- **勾选状态用真实解析器读**（`config::load_from_path_with_warnings`），不再用
  手写行扫描——手写扫描会与 daemon 实际生效的配置漂移，而且配置被注释掉时
  恒读成"关"。
- **开关写回 HCL**：daemon 收到 `TrayEvent::ToggleWidget` 后改写
  `~/.config/nvdesk.hcl` 里对应段的 `enabled`，再走 `ReloadSettings` 热重载，
  菜单勾选 / 组件服务 / 引擎渲染三边始终一致。
  改写器（`set_hcl_section_enabled`）处理三种形态：单行内联对象、多行对象、
  以及配置生成器写下的**注释模板**（就地取消注释并翻转 `enabled`）；
  段完全缺失时追加一段。只翻 `enabled` 那一个布尔 token，段内其它设置不动。

**本端选择**：HCL 是用文本改写而不是走完整设置窗的往返写回——设置窗写回会
重排整个文件、丢注释、覆盖用户在别处的编辑；桌面菜单这种"改一个布尔"的
高频操作要的是最小改动。代价是文本改写要自己处理 HCL 的三种形态，
所以它单独有测试覆盖（含"改完后能被真实解析器读回来"这一条）。

**4. 菜单里的组件开关与托盘开关共用一条路径**：歌词/桌面格子的旧翻版器
（按行替换 `true`/`false`）在"配置里该段是注释"时直接失败，已一并换成
上面的通用改写器。

### v0.5（2026-11-23——Win+D 显示桌面时组件消失）

**现象（真机截图确认）**：按 Win+D 后引擎窗口 `IsWindowVisible=TRUE`、
`IsIconic=FALSE`、`DWMWA_CLOAKED=0`，HWND z 序里仍在 Progman 之上，但整屏
被 shell 的"抬升桌面层"盖住——proctop 与所有引擎组件消失；同一张图里任务栏
仍在最上层可见，**说明 topmost 带位于抬升桌面层之上**。

**否决过的路线**（都真机试过）：
1. `SetParent` 到桌面根窗口 `#32769`（原 WorkerW 宿主）——内容不再上屏；
2. `SetWindowBand(ZBID_DESKTOP)`——user32 有导出，但返回 FALSE /
   `ERROR_ACCESS_DENIED(5)`（需 UIAccess 签名），且普通窗口
   `GetWindowBand` 本来就报 1，无区分度；
3. `Shell.Application.ToggleDesktop`、任务栏 `WM_COMMAND 0x7402`、
   注入 Win+D——在全屏游戏占前台时都不能可靠触发（键被游戏吞掉），
   只适合人工验收。

**采用：跟随"桌面上有没有应用"切层**（`Engine::on_layer_tick`，250ms，
不用 LL 钩子——v0.3.1 的输入量化教训）：
* 巡检所有可见、非最小化、非 `WS_EX_TOOLWINDOW`、未 cloak、≥160×120 的顶层
  窗口，计为"应用窗口"；
* 应用窗口数 = 0 → `SetWindowPos(HWND_TOPMOST)` 后再插到**最低任务栏之下**
  （`SetWindowPos(hwnd, 最低 Shell_TrayWnd/Shell_SecondaryTrayWnd)`），
  既不盖任务栏，又随 topmost 带留在抬升桌面层之上；
* 出现任一应用窗口 → `HWND_NOTOPMOST` + `HWND_BOTTOM` 立即退回壁纸层。

语义上组件就是桌面家具：桌面被应用占着时它属于壁纸（在应用之下），
桌面空出来（含 Win+D 把所有窗口最小化）时它属于桌面（在壁纸之上、任务栏
之下）。实测该层级下组件与任务栏同时可见；Win+D 后 250ms 内自动抬升。
`mount_now()` 与 `set_hidden()` 会把状态复位为 bottom，避免挂载后状态漂移。
前台/最小化结束用 `SetWinEventHook`（越进程、非 LL 钩子）即时触发一次切层，
恢复应用时不必等 250ms 轮询，不会有 topmost 窗口在恢复动画上闪一下。
调试开关 `NVDESK_FORCE_DESKTOP_LAYER=1` 把窗口钉在 topmost 带，方便不看
Win+D 也能检查该层版式（与 `NVDESK_CAPTURE_VISIBLE` 同性质）。

### v0.6（2026-11-23——proctop 表格改为引擎绘制的 taskinformer 排名表）

对照 `C:\Users\user\Desktop\taskinformer` 的「资源热点 / Big Hitters」页
（`SystemInformer/mwpgproc.c`）重做 proctop 的下半部分：

* **数据面**：新增 `NV_PROCTOP_ROW = 19`（ABI 9）。每行一次命令：
  `a[0] = 行号 | 行数<<8`、`a[1] = 类别 | 热行<<8`、`a[2] = CPU‰`、
  `a[3] = 工作集 MB`、`rgba = 磁盘 KB/s`、`reserved = 排序值×10`、
  `path = 进程名`；行数 0 清表。文字 feed 只保留三行（标题/汇总/网络），
  表格与曲线都由引擎画，等宽字体不再是版式约束。
* **列**：进程 · 类别 · 排序值 · CPU影响 · 内存影响 · 磁盘影响（右对齐），
  每列数字下 3px 迷你条，按本表列最大值归一（与 taskinformer 的
  per-column max 口径一致）。条色：排序值琥珀 `(1.0,0.84,0.54)`、
  CPU 蓝 `(0.20,0.56,1.0)`、内存青 `(0.18,0.78,0.66)`、磁盘紫
  `(0.62,0.50,1.0)`，轨道 `(0.26,0.30,0.37)`。热行（排序值第一）用
  橙色 `(0.92,0.45,0.13)` 文字 + 0.16α 底，对应 taskinformer 的
  `BigHittersCellHotColor`。
* **类别**：用户 / 服务 / 桌面 / 内核 / 压缩，映射表照 taskinformer
  （`category_of`，常见镜像硬编码，其余归用户进程）。
* **排序值**：`cpu% + 物理内存占比% + 磁盘 MB/s`（taskinformer 的默认
  加权：CPU 与内存各按 1 分/1%，磁盘 1 分/MB/s）；表按它降序。
* 卡片高度 = 三行表头 + 表格带（22 + 30×行 + 6）+ 曲线带 + 内边距，
  仍随行数与 GPU 可用性自适应。

### v0.7（2026-11-23——proctop 表头去文字化：图标 + 环形仪表）

用户反馈「文字太多，尽量换成图像」。原三行汇总文字整个删掉，改为引擎绘制
的仪表条（新增 `NV_PROCTOP_STAT = 20`，`path` 里按 u16 低半字打包 11 个
u32：进程数、线程数、句柄数、CPU‰、内存已用/总量 MB、GPU‰（0xFFFF
不可用）、磁盘 KB/s、网络进/出 KB/s、三档 severity 打包）：

* 标题行右侧：三个**小图标 + 数字**（叠窗=进程、三竖线=线程、圆环=句柄），
  数字 12.5px 半粗；线程/句柄 ≥1000 时压成 `9.6K`。
* 仪表行：CPU/内存/GPU 三个**环形仪表**（40px 环、顶部起顺时针弧、中心
  % 数），颜色沿用 severity（正常蓝/青/绿，warn 琥珀、crit 红），与曲线
  同色；旁边一个**磁盘胶囊**（紫色磁盘图标 + `982K/s`）与右侧
  **网络 ↑/↓** 两个箭头值。
* 文字 feed 只剩「资源热点」一个标题词，卡片其余部分全是矢量图形。
* 表头高度 `kStatsH = 94`，卡片高度取 `max(标题行, 表头条)`，表格与曲线
  位置不变。

### v0.8（2026-11-24——桌面格子的半格间距修正）

**真机实测（icon_metrics/icons_probe）：桌面图标实际排在 75×122 网格上
（x 差 75、y 差 122），而 `LVM_GETITEMSPACING` 的两个候选是 (150,244) 和
(192,214)——25H2 的标签感知流式布局按"半格"运行，API 不报告这个尺寸。**
旧代码在两个原始候选里按命中数选网格，选中 (150,244)（只有约半数图标落在
其格点上），于是 `compute_panels` 排出的槽位比真实图标密度稀疏一倍：面板
比图标群大、图标被移到离格目标后 Explorer 按 75×122 重新修正落点，玻璃卡
与图标整体错位——这就是"文件夹格子还有问题"的根因。

**修法**：`icons::spacing_candidates()` 在原始候选之外加入各自的半格
（(w/2,h/2)，限合理范围 8..=512），`select_grid_from()` 按"命中现有图标
位置最多"选出真实网格；`snapshot_icons` 与 `tidy_icons` 共用这条选择路径
（tidy 以前只取 wParam 0 的单候选，同样受害）。

**验证**：修复后同一台机器 `spacing=(75,122)`、`lattice=(61,49)`，与实测
图标分布完全吻合；真机跑一次完整 `arrange`（94 图标 / 4 卡片）：93 个移动
被 Explorer **原样接受**（1 个 staging 临时格被拒，最终 unresolved=0），
随后 `restore_icons` 把 94 个图标逐像素还原（diff=0）。单元测试新增
`half_cell_candidate_wins_on_the_real_grid`、`panels_follow_the_measured_half_cell_grid`
（用实测几何断言槽点在格点上、卡片不出屏不重叠）。

**遗留**：`%LOCALAPPDATA%\nvdesk\card-offsets.txt` 里还有一条历史残留
（`文件夹 1 267`， unsigned 鼠标坐标 bug 时代的越界值）；`parse_offsets`
已按 ±40 格上限丢弃它，文件本身留档未删。

### v0.9（2026-11-24）——混合 DPI 三屏下的窗口几何错位修复 + 组件交互落地

**现象**：这台开发机是三屏三种 DPI（125% / 200% / 100%，物理虚拟屏 6960x2169）。
在此机器上： widget input overlay 的 hit-test 区域（USER32 矩形）与视觉区域
（DWM bounds）相差约 1300px（clock 的 hit 区在 (-2992,63)、显示在 (-422,50)）；
右键菜单的 DWM bounds 落在屏幕外（y 1849 > 屏幕底），点击盲区才能选中。
组件区域点击无效、菜单不可见。

**根因**：`engine.manifest` 同时写了 SMI-2005 `<dpiAware>true/pm</dpiAware>` 与
SMI-2016 `<dpiAwareness>PerMonitorV2</dpiAwareness>` 两个标签。这台机器的 SMI
解析器丢弃了整个 `windowsSettings` 块 → 进程退化为 DPI_UNAWARE（
`GetAwarenessFromDpiAwarenessContext` 实测 0，`GetDpiForWindow` 96）；后续改用
代码兜底 `SetProcessDpiAwarenessContext(PMv2)` 也无效——它只改进程默认上下文，
**主线程的上下文在进程启动时已固定**，主线程创建的窗口全部 unaware。
unaware 窗口的坐标被系统按各屏 DPI 虚拟化：USER32 存逻辑值、DWM 按
窗口所跨屏段的 scale 拼接映射显示，两者在混合 DPI 下必然错开。

**修法**：manifest 只留 2016 标签 `PerMonitorV2,permonitor,fallback`（旧 2005
标签永久移除并注释原因），保留代码兜底并在失败时打 WARN（正常路径：manifest
已生效，API 返回 FALSE 属预期）。修复后 PMv2 探针实测引擎窗口与全部 overlay 的
USER32 矩形 == DWM bounds == 物理坐标（match=True）。

**测量教训**：排查期间两次被探针自身的假象误导——(1) ctypes 调 Windows API
不设 argtypes 时 RECT 结构体按值传参，GetWindowRect 读回 (0,0,0,0)，必须设
argtypes + byref；(2) `SetProcessDPIAware`（SYSTEM_AWARE）探针读到的“物理”
metrics 本身是虚拟化值，跨 DPI 屏的探针必须 `SetProcessDpiAwarenessContext(PMv2)`，
真实物理布局要用 DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS) 交叉验证。

**组件交互落地的配套事实**：每组件一个 `nvdesk_widget_input` overlay（
WS_EX_NOACTIVATE|WS_EX_LAYERED，命中盒 = measure_text 实测文字盒）；
TrackPopupMenu 前必须 `SetForegroundWindow(owner)`（overlay 是 NOACTIVATE，
否则菜单开即关，#32768 窗口 rect 恒为 0）；隐藏链路走
`WM_APP+4 → aura_tray_window → TrayEvent::WidgetHideFromDesktop → set_hcl_section_enabled`
，实测日历隐藏后 overlay 销毁 + HCL 写回 `enabled = false`；拖拽偏移存引擎 INI
`[widgets] <name>_offset_x/y`，实测拖拽位移与 INI 写入、重启恢复三者一致。

**截图假象备注**：引擎窗口挂 `WDA_EXCLUDEFROMCAPTURE`（ADR 上文），普通截图
永远看不到引擎窗口内容（穿透显示下层壁纸），组件文字在真实屏幕上的可见性
不能靠 BitBlt 判断；调试需 `NVDESK_CAPTURE_VISIBLE=1` 重启引擎。本轮发现：
即使 CAPTURABLE 模式，DComp surface 内容（文字层）在截图中仍不出现，而
media surface（壁纸）可见；真机用户从未报告过组件不可见，判定为
“WDA 截图排除 + DComp surface 对捕获管线不可见”的组合假象，真实可见性
以待真机人工确认为准。

### v0.10（2026-11-24）——交互增强三件套 + 全屏退让的正面验证

**打开设置直达组件页**：引擎 `launch_settings_ui(kind)` 给 nvdesk-ui 传
`--widget <ini-key>`，UI 解析后把初始 tab 切到组件页（tab 3「视频」）。
双击组件与右键菜单「打开设置」都带 kind；plain 打开（托盘/开始菜单）不受影响。

**拖拽边界约束**：`clamp_widget_offset()` 保证拖动后 hit rect 至少保留
40px 在虚拟屏内（PMv2 物理坐标计算），防止组件被拖到不可达区域。

**悬停玻璃平滑渐变**：alpha 从三档跳变（1/26/40）改为每 overlay 一个 30ms
WM_TIMER 动画（步进 6/帧，约 150ms 过渡），状态存在 EngineCore 的
`widget_alpha_now_/_target_[32]`；overlay 创建时初始化并启动定时器。

**验证**：两条均编译通过；因真机当时正在运行全屏游戏（VALORANT），
`foreground_app_is_fullscreen()` 正确退让——widget overlay 全部隐藏、
proctop overlay 隐藏、引擎 mount 正常、daemon upsert 推送正常
（新增的 `widget upsert kind=%u enabled=%d` 日志证实 clock/calendar/network
均送达引擎）。交互回归脚本 tools/interaction_test.py + tools/hover_test.py
留待退出全屏后复测。

### v0.11（2026-11-24）——场景体系主题化：每个预设都要能一眼说出是什么

**动机**：用户标准——“动态壁纸要有意义的，不要为了动态而动态；黑洞、风景这些
是有意义的”。`scenes/` 里堆了 100 个 `ir_thermal_001..100`（同一 moon_ocean 底
换配色，标题即编号），正是“不知道是干啥”的反例。

**动作**：
1. 删除全部 100 个 ir_thermal 变体；新增主题场景（black_hole / deep_ocean /
   sunset_tide / storm_night / dawn（alpine_dawn）/ amber_grove），全部用
   现有 8 个 scene-cores 组合，不新增 GLSL。
2. **黑洞升级为专用核心**：验证发现 base=starfield_warp 的调色版主体仍是
   放射星流（PrintWindow 抓 daemon 渲染窗口确认），黑洞辨识度不足；改写
   `shaders/scene-cores/black_hole.glsl`（纯程序化）：事件视界暗影 + 光子环 +
   多普勒增亮吸积盘（差速旋转两层 fbm 近似）+ 引力透镜星场（外推采样）+
   上拱远景，实测渲染结构清晰。
3. **nebula_veil 撤回**：与 star_nest 同核心（star_next）近似重复，
   违反主题标准；alpine_dawn 标题改 “Dawn Sky”（视觉是黎明天空，无山）。
4. 防丢失锚：`precompiled.rs` 的 `REQUIRED_SCENES` 数组扩到 18 项，
   config.rs 示例注释同步；build.rs 对重复 preset / 未知 base 依旧 panic。

**验证**：`cargo test -p nvdesk-core` 全绿（bing/rss mock 端口竞争的
偶发失败隔离重跑即过，与本轮无关）；黑洞核心 PrintWindow 实拍确认
（视界 + 光子环 + 橙色吸积盘 + 星场）。

**运维教训**：磁盘满（C: 0 free）会让 build.rs 写 spv panic，而 daemon
拿旧二进制继续跑（shader 预设列表是旧嵌入），故障表现为“配置了新场景却
fallback 到 image 模式”——先查 `cargo build` 是否真的成功、二进制时间戳
是否新于场景文件，再查场景名。`target/debug` 曾积累 122.8GB
（incremental 占 50GB），已清。
