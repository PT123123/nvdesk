# ADR 0002：桌面格子图标层基底——真图标路线的上限与虚拟层原型（2026-11-25）

状态：**路线 A 已上线为默认**（v1.3.12 起 `organizer.virtual_icons = true`；
真图标路线保留为回退路径，`= false` 可切回）。原型即 icon_layer_probe
（crates/nvdesk-bridge/examples/icon_layer_probe.rs），卡片实现见 boxbg.rs
虚拟分支与 organizer.rs `arrange_virtual`。
测试机：Windows 11 25H2 (10.0.26200) · 三联屏虚拟桌面 6960×2169

## 1. 背景

桌面格子（organizer）当前走**真图标路线**：真实桌面图标经跨进程 ListView
消息搬进格子区域，玻璃卡片是图标层之下的分层窗口 + 抠洞让点击穿透。经
1.3.7→1.3.11 五轮优化（平滑玻璃、后台跟随线程、批量 POST、同步批、去拖帧
抠洞），用户实测仍是"挺卡"，并判断**基底从一开始就不该复用桌面原生图标层**。

## 2. 真图标路线的结构性瓶颈（实测依据）

1. **图标渲染与落位归 Explorer**。每次移动是一次跨进程消息；Explorer 按
   自己的节奏应用，并吸附它自己的网格原点——icons.rs `half_cell` 实测：
   桌面实际 75×122，API 报告 150×244/75×103，半格错位即"panels drift
   from icons"bug；converge pass（951981d）就是为对抗这种漂移而生。
2. **拖拽只能整格跳**。逐像素跟手需要对 Explorer 高频刷消息（1.3.9 之前
   卡顿的根源）；批量/合并只是减伤，不是不打。
3. **层序与绘制时机不归我们**。框选虚线、拖拽幽灵、选择高亮全在 Explorer
   的图标层；玻璃卡片只能垫底 + 抠洞，永远控制不了它们的绘制时机。
4. **25H2 脆弱性**。桌面 listview 位于 Progman/抬升拓扑的考古区
   （ADR 0001），Explorer 更新随时可能动它。

**结论**：已完成的所有调优之后，剩余的卡顿感来自基底。真图标路线的天花板
= 整格跟手 + 借来的层序，不可能更高。

## 3. 备选路线

| 路线 | 上限 | 代价 | 交互保真度 |
| --- | --- | --- | --- |
| **A. 全自绘虚拟图标层**：卡片是自己的窗口，图标用 shell API 自绘，交互自实现 | 最高：动画、悬停、层序、DPI 全归我们；彻底摆脱 Explorer 内部结构 | 最大；拖放互操作（DoDragDrop/IDropTarget）是长尾 | 需重建 |
| **B. Shell portal**：每卡片内嵌该组文件夹的 IShellView | 中高 | 中；同源文件夹与桌面图标重复、玻璃化样式受限、宿主分层窗口复杂 | 最高 |
| **C. 留在真图标路线** | 整格跟手（现状） | 零 | 原生 |

## 4. 决策

先给 **A 做最小可点原型**（`crates/nvdesk-bridge/examples/icon_layer_probe.rs`），
真机手感评估后再决定是否作为 v0.5 主线投入。

原型范围：单卡片悬浮窗、真桌面条目（用户桌面 + Public Desktop）、
`SHGetFileInfoW` 真图标、悬停高亮（60ms 轮询光标）、单击选中、双击
`ShellExecuteW` 打开、标题可拖动、Esc/右键关闭。**不实现**：右键
IContextMenu、拖放互操作、重命名、多卡片、持久化。

## 5. 判定标准（真机手感）

- 悬停/按压响应 < 1 帧（无跨进程等待——对照组是真图标路线的整格跳）；
- 双击打开行为与资源管理器一致；
- 视觉风格可与现有玻璃卡片叠加（同族圆角/暗色玻璃）；
- 之后再评估长尾成本：IContextMenu（右键菜单）、DoDragDrop/IDropTarget
  （拖进/拖出 Explorer）、F2 重命名、删除走回收站语义。

## 6. 与现有资产的关系

- 图标显隐已有（organizer 开启即藏真图标）——虚拟层上线后桌面图标常隐，
  卡片成为唯一视图，真图标退化为磁盘上的数据；
- 玻璃分层窗口（boxbg）、输入 overlay hit-test（widget 模式）、引擎合成层
  均可复用；
- 分组语义照搬 organizer 分类器，格子布局沿用 lattice 对齐。

**卡片视觉重设计（2026-11-27，v1.3.24 起，最终架构 v1.3.31）**：旧视觉是
「近白磨砂渐变 + 白色胶囊标题 + 棕色悬停/选中水洗」，在照片壁纸上像奶渍贴贴纸，
被判定为「特别丑」。现在统一为**深石墨玻璃 + 组强调色**：卡身
`#23262C→#16181D` 竖向渐变、顶部按组强调色着色（10 %，悬停 18 %）、1 px 浅描边；
标题从悬浮白胶囊改为**卡内 header 行**（强调色竖条 + 白色半粗组名 + 右对齐弱化
计数 + 1 px 分隔线），`nvdesk_boxtitle` 退化为纯命中层（只负责拖动/双击，
不再绘制）；图标 hover/selected 改为强调色圆角水洗 + 选中描边（去掉硬编码棕/橙）；
标签支持两行居中；默认 `organizer.opacity` 45 %→**70 %**（深色面板需要更高
填充度才不像灰渍）。三层窗口合并为两层（描边并入卡身位图）。

**⚠️ 本机 `UpdateLayeredWindow`（逐像素 alpha）不可用**：v1.3.25–1.3.30 曾把卡身
换成 32bpp DIB + `UpdateLayeredWindow(AC_SRC_ALPHA)` 想做软投影/抗锯齿圆角，
函数返回成功但屏幕上什么都不显示——独立最小复现 probe 同样不可见（v1.3.30 已删）。
25H2 上分层窗口只有 `SetLayeredWindowAttributes`(LWA_ALPHA) + WM_PAINT 这条路可合成，
逐像素 alpha 方案在本机判死。另外测量环境里 MAIN 中部有大片 2B2B2B 面板（非本程序
窗口，杀掉 daemon 仍在），做屏幕像素对比时勿把它当卡片。验证工具：
`tools/win_shot.ps1`（PrintWindow 取窗口自身像素，逐卡 ASCII 图 + 颜色扫描）、
`tools/card_probe.ps1`。

**卡片可视性约束（2026-11-26 实测后修正）**：卡片底、图标、文字画在同一个
分层窗口里，而一个分层窗口只有一个 `LWA_ALPHA`——「卡身通透」和「图标清楚」
是同一个旋钮的两端。默认 `organizer.opacity` 因此定为 **45 %**（上限 90），旧
默认 20 % 会把 32 px 图标冲成水印。图标本身改走 **shell 系统图像列表**
（`SHGetImageList(SHIL_JUMBO)` + `IImageList::GetIcon`，vtable 第 10 槽，索引用
`SHGFI_SYSICONINDEX`；回落 extralarge→32 px），避免把 32 px 拉到 66 px 的发虚；
图标缓存上限随之下调到 96（jumbo 每个约 256 KB）。标签文字改为深 slate
（`LABEL_TEXT_RGB`）。`SHDefExtractIconW` 对文件夹路径返回 `E_FAIL`（只接
PE/ico），那条路不通。

**闪烁与观感（2026-11-27 真机反馈后修）**：`RedrawWindow` 带 `RDW_ERASE`
会先擦背景再画，是拖拽/驻留时"一直闪"的主因；三处已改 `RDW_NOERASE`。空闲
refresh 原来是 400ms 一次且 `force=true`（无条件重建窗口区域），改为 1000ms 且
`force=false`——布局签名没变就只重绘，不拆区域。观感参数随之调整：卡身
`FILL_ALPHA=148`（≈58%）、顶部着色 0.20→0.12、悬停 0.35→0.22、描边
`RIM_ALPHA=170`。同时发现**图标隐藏对静图模式从未生效**：`wait_for_first_frame`
读 `stats.frames`，而该计数只在视频 present 时自增；现静图 commit 也计入，并在
启动时轮询等待 layered 拓扑（原先只查一次，撞上 NONE 就整个跳过 hide 分支）。

**Win+D 根治（2026-11-27 二次修正）**：第一次修完仍复现——真因不在卡片侧，而在
**引擎条带**：`on_layer_tick()` 在「没有普通应用窗口」时把引擎窗口设成
`HWND_TOPMOST`，而卡片三层不是置顶窗口，于是被整块盖住。现在引擎**永不置顶**，
改为每 tick 用 `GetWindow(Progman, GW_HWNDPREV)` 锚定插入到 Progman 正上方：
应用在位时贴在 Progman 上（DWM 壁纸层之上），Win+D 后 Progman 升到顶部、条带
跟着插到它上面且仍是非置顶，卡片继续可见；任务栏本身置顶，自然留在条带之上。
配合卡片的 shell 事件钩子（≤30ms 重摆）与既有三道防线
（拒绝被隐藏 / `IsIconic` 恢复 / 周期 refresh）。

**卡片侧的配套修补**：卡片的槽位是「桌面之上、所有普通窗口之下」的
一条带，`place_above_desktop()` 每次刷新都会把自己插回正确位置。但它原来只靠 1s
轮询驱动——Win+D 之后最长要等一秒才归位，看起来就是"被隐藏了"。现在 worker 线程挂
`SetWinEventHook`（`EVENT_SYSTEM_FOREGROUND/MINIMIZESTART/MINIMIZEEND`，out-of-context），
事件一到就立刻重摆（`force=false`，布局没变就只重绘）；回调靠该线程本来就有的 30ms
消息泵送达。同时保留三条既有防线：`WM_WINDOWPOSCHANGING` 拒绝被 shell 隐藏、
`IsIconic` 自动恢复、周期性 refresh 兜底。

**持续闪烁根因二（2026-11-27 二次反馈后修，v1.3.33）**：稳态下每秒都在重复
`SetLayeredWindowAttributes` + `ShowWindow` + `SetWindowPos` 重摆位，分层窗口表面
被反复重建，肉眼即「一直在闪」。修复：alpha 仅在变化时设置（`RenderState.chrome`
记忆上次的 (fill, title) alpha 对）、`ShowWindow` 仅在 iconic/不可见时才发、
`place_above_desktop` 在 z 序已对且矩形未变时直接返回。修复后 18s 稳态只有启动期
1 次 alpha 更新 + 2 次绘制，帧间像素差为 0（工具：env `NVDESK_BOXCOUNT=<path>`
事件计数）。

**移动鼠标闪烁根因三（2026-11-27 三次反馈后修，v1.3.37–1.3.39）**：悬停态变化
（每跨过一格图标）触发整窗重绘，而整窗 GDI 重绘实测 **25–45 ms**（~90 个 jumbo
图标 DrawIconEx 约 19 ms），移动路径上连续全屏表面重建 = 「动一下就闪」。修复：
静态层缓存——渐变/描边/header/图标/普通标签只按布局重绘进离屏位图（`FillSurface`
+ `SURFACE_DIRTY`），每帧 BitBlt + 仅对悬停/选中格画强调色水洗覆盖层（水洗挖掉
图标方块保持图标清晰）；卡片级 hover 提亮移除（它曾强制整层重渲染）；标题命中层
不再参与 repaint。单次绘制从 ~28 ms 降到 **~2.6 ms**（p50，env 计数实测）。

**「点一下就出问题」（2026-11-27 五次反馈后修，v1.3.45–1.3.48）**：简单点击卡片
空白处原本也会启动拖拽机制（窗体一次性外扩 + 原点重基 = 整卡瞬移）并在松手时弹
出卡片详情菜单。修复：① worker 只在位移超过 `DRAG_THRESHOLD_PX=10`（按下点算起）
或有 pending hold 时才进入拖拽帧；② 左键松手的菜单弹出删除（右键保留同样的卡片
菜单）；③ 选中框改为贴**卡片**外圆角——旧实现对水洗区域描边会连图标洞一起描出
双重框。验证（env 计数 + PrintWindow 分阶段 diff）：点图标 → 仅该格出现选中态
（bbox = 单格）；点空白 → 恢复原样、零拖拽帧；拖拽 → 仅被拖卡位移，松手布局重建
一次。

**拖拽位移叠加 bug（2026-11-27 五次反馈后修，v1.3.43–1.3.44）**：拖拽帧原来从
「窗口当前安装的绘制数据」（上一帧已平移过的）再叠加**累计**指针 delta——每帧
位置翻倍式外飘，拖一点卡片就飞。修复：新增 `BASE_FILL` thread_local 保存最近一次
布局的未平移 PaintData，拖拽帧一律从它重算（`shifted_paint_data(base, all,
card, delta)`），并加单元测试锁定语义；env `NVDESK_BOXCOUNT` 下每帧记录被拖卡
片矩形（`dragcard l t r b`）供真机校验——实测序列与注入的累计位移逐帧一致
（+10/-3 步进线性，无累积）。

**拖拽顺滑化 + 单卡独立拖动（2026-11-27 四次反馈后重做，v1.3.40–1.3.42）**：
旧拖拽每帧走完整 `show_on_worker(force=true)`——重算签名、重建 SetWindowRgn
（~90 个抠洞）、重绘全部内容，实测每帧 25–45 ms；且偏移按**组**持久化
（`card-offsets.txt` 的 key 是 bare group），拖一块分片卡会把同组其他分片一起
带走。现在：① **逐面板瓦片缓存**（`PanelTile`，面板本地坐标），拖拽帧只做
「BitBlt 各瓦片 + 换平移后的 PaintData」；② **拖拽期间带状窗一次性外扩**
（`RenderState.drag_pad`，约半块面板的边距），指针移动全程**不再 SetWindowPos/
resize**（实测拖拽中窗口矩形变化 0 次），松手后随布局重建收紧；③ 偏移改为按
**面板全标题**（"文件夹 · 12 项 (1/3)"）存取，分片各自独立；④ 字体进 `UI_FONT`
缓存，PaintData 不再持 GDI 句柄可逐帧替换；⑤ 拖拽活跃时 worker 轮询 30ms→16ms。
实测拖拽帧 p50 **~3.4 ms**、min 2.1ms（仅布局变更时一次 ~20–35ms 瓦片重建）。
旧组键偏移条目失效（卡片回归网格一次），属预期。

## 7. 风险

- 拖放互操作是 A 路线最贵的 20%：拖出（DoDragDrop + CF_HDROP）相对可控，
  拖入需要 RegisterDragDrop + IDropTarget，且要与玻璃窗口的区域裁剪协作；
- 大图标通路（jumbo）已打通并实测 256×256，但**非微软文档化的 vtable 槽位**
  （IUnknown 之后第 8 个方法）——未来系统若改动 IImageList 布局需要重新核对
  SDK 的 commoncontrols.idl；
- 与暂停策略/图标显隐/25H2 抬升桌面的组合行为需要专项验证。

## 8. 文件级交互补全（2026-11-28，v1.3.50 第二轮完善）

### 8.1 拖拽文件换卡（Fences 核心动作，此前完全缺失）

按下图标格 → 位移超过 `DRAG_THRESHOLD_PX=10` → 进入文件拖拽（与整卡拖拽互斥，
两套状态独立：`UiState.drag` vs `UiState.item_drag`）→ 松手落在另一卡上 →
`BoxEvent::MoveItem { label, target }` → daemon 写 `group-overrides.txt`
（`organizer::set_override`，与真图标路线共用同一存储）→ 重新 arrange。
classify 的 override 检查本来就是最高优先级，无需改动。

- **落点语义**：另一卡 = 归入该卡；拖回源卡 = 无操作；落到卡片间缝隙/空白桌面
  或「未归类」兜底卡 = **清除显式归类**（回归自然分类）。「未归类」是合成卡
  （无 GroupSpec），daemon 侧仅在用户配置里恰好有同名真实卡时才当作真实目标。
- **右键/失捕获兜底取消**（WM_RBUTTONDOWN / WM_CAPTURECHANGED），纯点击
  （未过阈值）仍是选中，不触发任何拖拽机制。

### 8.2 幽灵必须用独立窗口（真机教训）

第一版把幽灵画进 FILL 窗口的 `paint_dynamic`——boxcount 证明绘制代码执行了
（一次拖拽 24 次 ghost 事件）但**屏幕上不可见**：FILL 窗口的 SetWindowRgn =
卡片圆角矩形并集，光标跨过卡片间缝隙时幽灵被整段裁掉（缝隙占比可观，卡片
并排布局下拖拽路径大部分在缝隙里）。**教训：分层窗口的 region 是绘制硬边界，
任何要跟光标出卡片的东西都不能画在带 region 的窗口里。**

最终形态：`nvdesk_boxghost` 独立小窗（WS_EX_TRANSPARENT+NOACTIVATE+LAYERED，
不抢输入），内容 = 强调色圆角描边 + 深色底板 + 拖拽项图标 + 标签，位置由
worker 循环按 `item_drag.pos`（FILL 窗口本地坐标）+ `state.origin` 换算屏幕
坐标驱动，16ms 节奏。拖拽 engage 时定位/显示/重绘，结束（松手/取消/失捕获）
隐藏并清 `GHOST_CONTENT`。z 序并入 `place_above_desktop`（fill < title <
ghost）。目标卡强调色描边仍画在 FILL 窗口（在卡片区域内部，无裁剪问题）。

### 8.3 槽位顺序稳定（文件增删不再整体洗牌）

`arrange_virtual` 原来每次重扫都按字母全排序：新文件落在字母表前部时，其后
整卡图标全部跳位。现在持久化 `card-item-order.txt`（`卡名<TAB>label`，面板
顺序即槽位顺序）：重扫时按持久化序列排位，**新条目追加到卡末尾**（字母序
只影响新条目之间），消失条目自然落出。真机验证：新增 .txt → 追加为文档卡
第 4 行、其余不动；删除 → 条目移除（94→93 行）。

### 8.4 测试资产（tools/）

- `item_drag_test.ps1`：注入 WM_LBUTTONDOWN/MOUSEMOVE/LBUTTONUP 完整手势，
  对比 `group-overrides.txt` 前后差异；最密 32px 块聚类找图标格（**朴素全图
  质心会落在卡片间缝隙上导致手势完全无效果**——踩过的坑）。
- `ghost_probe.ps1`：SendInput 真实输入版。注意本机桌面常被 Chrome 等
  普通窗口覆盖（WindowFromPoint 返回 Chrome_RenderWidgetHostHWND），真实
  输入会被它们吃掉——PostMessage 注入才是可靠路径。
- `rename_test.ps1`：重命名端到端（全实时坐标：GetWindowRgn 读卡片矩形 →
  卡内像素扫图标 → 注入选中 → 右键卡头 → MN_GETHMENU 枚举菜单 → 真实点击
  「重命名选中项」→ SendInput 完整 Unicode 打新名 → 磁盘 diff → 还原）。

## 9. 重命名 + shell 菜单崩溃隔离（2026-11-28 第三轮）

### 9.1 重命名（此前是个陷阱）

原生菜单的「重命名」动词会在 Explorer **隐藏的图标层**里开编辑框——用户盲打。
方案：卡片菜单新增「重命名选中项(&R)」（仅当该卡有选中项时出现）；
shell_menu 加 vtable slot 5 `GetCommandString` 检测 rename 动词（子进程内），
检出则不调用，回传父进程弹**自建输入框**（`nvdesk_renamebox`：Edit 子类化
拦截 Enter/Esc、词干预选中、Enter → `fs::rename` → 指纹看板 2s 内自动重扫）。
后缀保留行为与 Explorer 一致（词干选中替换、.html 等后缀自动保留）。
非法字符校验 + 同名冲突 + 失败弹窗。真机验证：一个带扩展名的桌面文件 →
新名 + 原扩展名保留，磁盘生效（未记录具体文件名）。

### 9.2 ⚠️ shell 扩展能把 daemon 带崩 → 子进程隔离（P0 修复）

首次真机走通「右键图标 → 原生 IContextMenu」时，**windows.storage.dll 在
nvdesk.exe 进程内 AV（0xC0000005，dump 2026-11-28）**——IContextMenu 会把
shell 扩展加载进我们的进程，扩展崩溃 = daemon 崩溃 = 桌面卡片全消失。
修复：`nvdesk.exe --shell-menu-worker <hwnd> <x> <y> <path>` 一次性子进程
模式——boxbg worker 派生自己 + 读 stdout（invoked/rename/dismissed），
扩展崩溃只带走子进程。重命名对话框仍回父进程执行（纯 Win32 + fs 操作，
无 shell COM）。**daemon 真机验证：崩溃隔离后 daemon 全程存活。**

已知限制（本机测试环境产物，生产用户不受影响）：① 后台进程的
SetForegroundWindow 会被前台锁拒绝——**用户真实点击卡片会授予前台权**，
菜单可正常显示；注入测试（PostMessage）没有这条权利，菜单会落到覆盖窗口
（本机 Chrome）后面收不到输入，TrackPopupMenu 卡住 worker——测试时需
重启 daemon 解卡。② 菜单键盘助记符在后台线程的菜单上不可靠——测试用
MN_GETHMENU+GetMenuItemRect+真实点击代替；生产用户鼠标点击菜单不受影响。

### 9.3 真机注入测试方法学（续）

- `0x0205` 是 WM_RBUTTON**UP**，`0x0204` 才是 RBUTTONDOWN——发错消息
  DefWindowProc 静默吞掉，症状是「一切都好但右键无反应」（浪费了一轮排查）。
- `keybd_event` 扫描码是 byte，中文经 KEYEVENTF_UNICODE 截断（改→'9'）；
  中文输入必须走 SendInput 的 KEYBINPUT（完整 wchar）。
- GetWindowRgn+GetRegionData 可从外部读到卡片并集（活真值），但扫描线矩形
  是切片——被裁剪/堆叠卡的切片 top ≠ 卡顶，盲瞄准会点进卡身。
- bash heredoc 写 PowerShell 脚本会被 CRLF/转义坑截断——用 Write 工具 +
  事后补 BOM（PS5.1 无 BOM 按 GBK 读，中文注释直接弄坏花括号）。
- `py tools/deploy_workshop.py` 的优雅退出依赖 FindWindowW（本机不可靠），
  失败后 exed 被锁 → PermissionError。可靠重启 = taskkill //F daemon +
  engine 后再 --launch。

## 10. 空卡保留 + 释放吸附动画（2026-11-28 第四轮）

**空卡保留**：`compute_panels(keep_empty)`（仅虚拟路线 true）——0 项的启用卡
渲染为 header-only 小卡（「音乐 · 0 项」），占 header+1 格，光标正常推进、
换列规则不变；真图标路线保持跳过空组。配套把 boxbg 的 `is_virtual` 语义从
「items 非空」改为「items 表含该卡键」——否则空卡会被当真图标卡处理（抠洞、
且拖空卡会去移动真实图标）。真机验证：面板从 7 → 12 张（视频/音乐等空卡
出现），拖空卡走 MoveCard 正常、落位精确（1248+288=1536）。

**释放吸附动画**：松手提交 MoveCard 后，玻璃从释放点 ease-out 滑到格位
（160ms，`PendingAnim`，worker 16ms 节奏驱动插值帧），pending 本身保持精确
格位，动画结束帧即权威位置。虚拟模式 daemon 重排快（<100ms），动画常被
权威布局提前接管（只播 1-2 帧）——无碍；真图标模式重排秒级，动画全程播放
（这正是原来「松手跳一下」的场景）。

**ghost 创建即隐藏**：CreateWindowExW 出来的窗口在 worker 首个 hide tick
之前会在 (0,0) 处闪一帧（启动日志有 gpaint）——ensure_window 对 Ghost
立即 SW_HIDE。

boxcount 新增 `panel`/`cell`/`rbtn`/`cardmenu`/`gpaint` 计数（env 门控），
外部测试可从日志拿到真实面板与图标格矩形。

## 11. 全面重做：真图标基座（2026-11-29）

**背景**：第 8–10 轮的修补之后，用户仍判定组件「交互难用、布局乱、不稳定」。
两份代码审计（真路线就绪度 + 虚拟路线耦合图）确认：三类痛点几乎全部来自
虚拟路线的结构——交互全靠自造（自定义拖拽/菜单/重命名）、布局只支持单显示
器且卡片会漂移、稳定性被「图标隐藏状态机」绑架（daemon 崩溃/退出不恢复图
标、菜单焦点、shell 扩展崩溃）。真图标路线的骨架完整但自 1.3.12 起从未作为
默认被认真做完。

**决策（用户授权「全面重做」）**：基座翻转为真图标，虚拟路线保留为
`organizer.virtual_icons = true` 的回退通道（默认 false）。

**关键真机事实（先探测后设计）**：本机三屏只有 **1 个**桌面 ListView
（挂在 200% 的 DISPLAY1 上，client 6960×2169 跨全部屏幕，94 个图标）——
多显示器不是「每屏一个 ListView」，而是**一个 client 空间里的多块显示器
矩形**。因此多显示器布局 = 同一快照、按目标显示器矩形分区布局（比逐 host
设计更简单）。`icons.rs` 新增 `desktop_hosts()` 枚举（Progman + 各 WorkerW
→ DefView → FolderView，带显示器矩形/DPI），`snapshot_list`/`IconMover::
for_list` 参数化（旧签名保留 compat）。

**实现要点**：
- `organizer::arrange_multi(&[(monitor, Vec<GroupSpec>)])`：一次快照、一次
  分类，逐显示器分段（compute_panels/offsets/推挤/blocked/矩形），合并为
  一次依赖序移动 + settle。图标可被任一显示器上的分组认领（跨屏搬运）。
- `DesktopGroupConfig.monitor`（HCL `groups[].monitor`，默认主显示器）；
  设置 UI 加「自绘卡片模式」开关（virtual_icons）。
- boxbg：真路线下玻璃拖拽**不再联动真图标**（旧「拖拽卡」根源）——松手提交
  MoveCard，daemon 重排落位；孔洞穿透对真面板无条件生效。
- harvest 改**快照 diff**：每 watchdog tick 对比位置，移动>8px 且光标附近
  的图标即拖放候选（旧的按键状态机漏检短拖拽）。
- 生命周期：启动守护（发现图标层被旧虚拟安装隐藏且当前非虚拟 → 自动恢复）；
  三条优雅退出路径在虚拟路线激活时恢复图标层；真路线永不隐藏任何东西
  （daemon 死亡桌面零残留）。
- 轻量收敛：排列后重测偏离半格以上的目标重试（settle 既有）。

**验证**：（见下方真机清单，逐项过。）
