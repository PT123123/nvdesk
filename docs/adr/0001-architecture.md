# ADR 0001 — nvdesk 架构：C++ 引擎 + aura（Rust）壳的混合方案

日期：2026-11-21
状态：已采纳（v0.1）
来源：`Windows 11 桌面自定义原生无运行时方案技术选型研究报告`（路线B）

## 背景

nvdesk 的目标：动态壁纸压在图标之下 + 桌面歌词/时钟组件 + 图标显隐，硬指标是
"无运行时"（无 CLR/浏览器内核/解释器/JIT/GC）与"内存与 CPU 第一"。

本地已有的 `aura`（hmerritt/aura，Rust）提供了 image 模式（`IDesktopWallpaper`）、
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
3. aura daemon 融合：`renderer = "image" | "shader" | "video"`。**模式互斥仲裁**：
   任何时刻只有一个进程持有桌面窗口；video→其它模式时发 `NV_SET_MEDIA("")`
   引擎解挂但保持常驻，daemon 退出时发 `NV_EXIT`。

## 为什么不是其它方案

* fork Lively/FeatherWall：.NET/WebView2，违反硬指标，排除（仅作数据对照）。
* 全 Rust（路线C）：MF 的 COM 样板需手写，工期 +5~8 人日，且窗口外壳已有
  大量成熟 Rust 代码（aura），C++ 只补引擎缺口是最小改动路径。
* 单进程（路线A）：歌词/图库/下载等"字符串与网络重活"全压进 C++，长期可维护性差。

## AURA 信息架构的取舍

本地 aura 与报告点名评审的 C# AURA 无关；其**图源适配层 + 虚拟化列表 + 轮换状态机**
原本就是本项目复用的资产，无需"借鉴迁移"。MVVM 层不引入任何新依赖。

## 规避项（写进 CI）

* `scripts/check-imports.ps1`：导入表白名单，出现 `webview2/coreclr/python*/node/cef`
  即构建失败。
* 禁每组件一个 HWND + `SetTimer` 轮询：所有组件挂同一 DComp Commit 节拍。
* 禁轮询 `SysListView32` 快于 500ms（本轮未做编排，仅显隐切换，无轮询）。
* 禁把 0x052C 当唯一挂载路径；禁在 DllMain 里挂载。

## 已知偏离（记录在案）

* 多屏：v0.1 用单窗覆盖虚拟桌面（与 aura shader 的 `desktop_scope = virtual` 同
  语义），报告要求的"逐屏独立交换链/逐屏冻结"留到 v0.7。
* UPX：报告禁用，本项目遵循（体积 205KB 已足够小）。
* 歌词跨进程带宽：逐行（约每次切行 1KB）而非每帧，满足 <1KB/s 上限。

## 测试资产

* 引擎 `--demo` 渐变 + `scripts/verify-desktop.ps1`（PrintWindow + NvStats）。
* `cargo test -p nvdesk-bridge`（ABI 尺寸、LRC 解析、截断、描述格式）。
* aura 原有测试套件保持绿色（TestServer 类测试偶发端口竞争为上游已知问题）。

## 增量决策（v0.2，2026-11-21）

**ABI v3 → v4**：新增 `NV_WIDGET_TEXT`(kind=2) 与 `NV_TEXT_FEED`(cmd=12)。
天气/RSS 等"字符串小组件"由 daemon 唯一联网获取，引擎只渲染 UTF-16 文本
（`\n` 换行）——维持"引擎哑渲染器"边界，结构体尺寸不变（编译期断言仍 560/176）。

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
逐屏**异源媒体**（逐屏独立交换链/独立 MediaPlayer）仍是 v0.7。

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
5. dev 实例托盘 tooltip 标注 "nvdesk 桌面引擎 (dev)"，与正式版 Aura 并存可辨。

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
- 代码归一化在 `aura-core/src/stocks.rs`：`sh/sz/hk/us` 前缀、6 位裸代码按首位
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
  `~/.config/aura.hcl` 里对应段的 `enabled`，再走 `ReloadSettings` 热重载，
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
