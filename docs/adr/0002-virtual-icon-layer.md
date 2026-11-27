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
