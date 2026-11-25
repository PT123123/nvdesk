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

## 7. 风险

- 拖放互操作是 A 路线最贵的 20%：拖出（DoDragDrop + CF_HDROP）相对可控，
  拖入需要 RegisterDragDrop + IDropTarget，且要与玻璃窗口的区域裁剪协作；
- 图标位图缓存（大图标 256px 需要 IShellItemImageFactory，COM 手写 vtable）
  ——原型先用 32px `SHGetFileInfoW`，量产前需评估 jumbo 通路；
- 与暂停策略/图标显隐/25H2 抬升桌面的组合行为需要专项验证。
