# nvdesk 资源占用优化与部署交接机制（2026-11-25）

状态：已实施并部署（v1.3.5：两轮优化 + 托盘图标更换）
测试机：Windows 11 25H2 (10.0.26200) · Intel Core Ultra 9 185H（Intel Arc iGPU，无 NVIDIA）· 32 GB · **三联屏虚拟桌面 6960×2169**

## 1. 背景

用户实测三个痛点：内存 300 MB、CPU 偏高、GPU 20%。排查发现当时运行的是
**debug 构建**（`target\debug`，前一晚为验证 GPU 遥测启动的）——debug 无
优化、带断言、未 strip，本身就贡献了一大块占用；剩下的部分逐一归因如下。

测量口径：任务管理器"内存" ≈ private working set；GPU 用
`\GPU Engine(*)\Utilization Percentage` 按 pid 汇总（本机该计数器可用，
显存类计数器不可用，见 §3.4）。

## 2. 优化手段与原因

### 2.1 GPU：空闲自适应降帧（主优化）

* **现状**：shader 场景（aurora_night）以 `target_fps = 60` 持续渲染，
  daemon GPU 19.9% + DWM 15.3%（壁纸每变一帧 DWM 就要合成一次）。
* **原因**：壁纸只需要在"有人看"的时候生动。屏幕上没人操作时，60fps 的
  极光是纯浪费——这是动态壁纸和游戏最大的区别。
* **改动**（`crates/nvdesk-core/src/renderer/engine.rs`）：帧调度处用
  `GetLastInputInfo` 检测空闲，**无输入 ≥60s → 降到 `idle_fps`（默认 15）**，
  任意输入立即恢复 `target_fps`。与既有的"前台全屏游戏自动暂停渲染"同一模式。
* **配置**：`shader.idle_fps`，0-240，0 = 禁用（永远全速）。
  校验与默认模板同步更新（`crates/nvdesk-core/src/config.rs`）。
* **实测**：空闲态 daemon GPU 18.9% → **5.4-5.8%**，DWM 15.3% → **3.5-6%**。

### 2.2 内存：release 构建为前提

debug → release（opt-level=3, lto=true, strip=true）。daemon 私有内存
356 MB → **291 MB**。剩余大头是**结构性成本**（§4.2），不属于本轮可修。

### 2.3 部署交接机制（"旧版优雅退出、被新版覆盖"）

单实例仲裁本来就有（互斥锁 + 命名共享段广播版本号 + `WM_APP+2` 请求退出），
但部署脚本只打印"请手动从托盘退出"。本轮补齐为全自动，并在实测中修掉三个坑：

1. **引擎孤儿**：旧实例退出时 `EngineClient::shutdown` 只发 `NV_EXIT` 就
   把子进程忘了——引擎可能错过消息变成孤儿，还持有桌面层和命名管道，新版会
   **静默收编**旧引擎（实测 1.3.1 交接时新版接管了旧 debug 引擎）。
   修复：`shutdown()` 现在等 3s 验证子进程真退出，不退则 `TerminateProcess`
   （`crates/nvdesk-bridge/src/engine_client.rs`）。
2. **脚本健壮性**（`tools/deploy_workshop.py`）：
   * `[package]` 段正则容忍 `\r`——本机 `autocrlf=true`，检出全是 CRLF，
     原正则在 CRLF 下永远匹配不到版本号；
   * `wait_pids_gone` 参数化进程名，否则等引擎 pid 时查的是 nvdesk 表，
     交集恒空、清理分支永远不触发（实测踩中）；
   * `launch_detached` 给子进程补齐 `APPDATA/LOCALAPPDATA/TEMP`——部署可能
     从精简 shell（CI/计划任务）里跑，缺环境变量曾让歌词缓存落到 exe 旁边。
3. **歌词缓存回退**：`lyrics_cache_dir()` 在 `LOCALAPPDATA` 缺失时回退
   `USERPROFILE\AppData\Local` 而不是当前目录
   （`crates/nvdesk-bridge/src/lyrics.rs`）。

### 2.4 GPU 显存遥测（同批提交）

proctop 面板的显存图表在本机从不显示（PDH Dedicated 计数器恒 0 + 无 NVIDIA）。
三级来源链：

1. **NVML**（nvml.dll 动态加载，NVIDIA 专属）：total + per-PID；
2. **PDH Dedicated + Shared 之和**：全系统数字。Intel Arc 上 Dedicated 恒 0
   但 Shared 携带真实桌面流量（~2.5 GB），求和后才活着；NVIDIA 机器上
   Dedicated 主导，求和与"VRAM"读数一致；
3. `IDXGIAdapter3::QueryVideoMemoryInfo` 被评估后**否决**：它报告的是
   **调用进程自身**的占用（实测：全系统 2.5 GB 时探针进程拿 0），且签名以
   `NodeIndex` 开头（4 参数），手写 vtable 极易漏参。windows-sys 不含 DXGI
   模块，槽位已用 SDK 10.0.26100 头文件 + 运行时行为探针双验证
   （`tools/dxgi_slot_probe*.py`：EnumAdapters1=槽 12、QueryVideoMemoryInfo=槽 14）。

图例同步改语义：引擎侧 `VRAM` → `GPU MEM`（dedicated + shared）。

### 2.5 托盘图标更换

`assets/tray.png` 仍是改名前的"照片堆叠"图。更换为 nvdesk 品牌图标
（夜空 + 极光带 + 星点圆角方块），`build.rs` 自动生成 16-256 七档 ico
（资源 101），托盘与 exe 图标同源。

### 2.6 GPU：长空闲完全冻结渲染（第二轮）

降帧只把空闲态从 60fps 压到 15fps；再进一步——**无输入 ≥5 分钟（
`SHADER_PAUSE_AFTER_SECS = 300`）就停止呈现**：不再 `request_redraw`，
最后一帧留在屏幕上由 DWM 继续合成，渲染器每 1s 醒来复查一次输入时钟，
任意按键/鼠标 ≤1s 内恢复动画。`idle_fps = 0` 时整套空闲节能（含冻结）
一起禁用。

* **实测（冻结态）**：daemon GPU 从计数器中消失（≈0%），DWM 0.3%，
  daemon CPU ≈0%——壁纸静止时几乎零成本。
* **恢复延迟**：≤1s（1s 轮询），实测输入即动。
* 位置：`crates/nvdesk-core/src/renderer/engine.rs` 的
  `presentation_frozen()` + `about_to_wait()` 调度分支。

### 2.7 GPU：`target_fps` 默认 60 → 30（第二轮）

极光类慢速动画 30fps 与 60fps 肉眼无差，但活跃态 GPU 减半。三处同步：
`DEFAULT_SHADER_TARGET_FPS`、默认模板注释、用户配置
（`~/.config/nvdesk.hcl`，改完热重载立即生效）。

### 2.8 内存/CPU 小项（第二轮）

* tokio 运行时从默认（=逻辑核数 22 个 worker）限到 **4 个**
  （`#[tokio::main(flavor = "multi_thread", worker_threads = 4)]`）——
  守护进程的异步任务大多是等待型，22 个调度线程纯属浪费；
* wgpu 30 已无 `MemoryHints`，设备层无进一步旋钮；
* 实测 daemon 私有 291.5 → 280.9 MB（小幅）；大头仍是 §4.1 的
  swapchain 结构成本。

## 3. 结果对比

| 指标 | 前（debug 1.3.0，60fps） | 第一轮后（1.3.3，空闲 15fps） | 第二轮后（1.3.5） |
| --- | --- | --- | --- |
| nvdesk 守护 GPU | 19.9% | 5.4-5.8%（空闲降帧） | **≈0%（空闲冻结）** |
| DWM 合成 GPU | 15.3% | 3.5-6.0% | **0.3%（空闲冻结）** |
| 活跃态守护 GPU | 19.9%（60fps） | 19.9% | **≈10%（30fps，待用户回桌实测）** |
| 守护私有内存 | 356 MB | 291.5 MB | 280.9 MB |
| 守护 CPU（冻结态） | ~1.5% | ~1.5% | **≈0%** |
| 交接 | 手动托盘退出 | 自动优雅退出+接管 | 同左，无孤儿（引擎随主关闭） |

## 4. 还能优化什么（按收益排序，均为后续候选）

### 4.1 内存结构性优化（降 <150 MB 的唯一路径，最大剩余项）

daemon 私有 ~281 MB 的构成：**全分辨率 swapchain ~115 MB**（6960×2169×4B×2
缓冲，日志可见 `estimated_swapchain_mb=115`、`memory_target_mb=80` 仅告警不
生效）+ D3D12/wgpu 运行时 ~100 MB + 应用栈。要显著下降需要：
* 把呈现移到引擎侧（daemon 只计算帧数据，swapchain 归引擎）；
* 或 CPU 拷贝路径（daemon 渲染到小纹理，引擎放大合成）；
* 或让 `memory_target_mb` 真正生效：超目标时自动降 `resolution`。

### 4.2 proctop 采样

`OpenProcess` × Top-N 的 image_path 解析是 32 ms/次的主要构成；5s 周期下
≈0.6% 单核，可按需解析（只对热行）或延长周期到 10s。

### 4.3 交接机制残余

旧实例退出时若引擎忽略 `NV_EXIT`，现在靠"等 3s + 强杀"兜底；根治需要引擎
侧排查为何错过退出消息（低优先级，1.3.4/1.3.5 两次交接引擎均已随主退出）。

## 5. 运维速查

```bash
just deploy-workshop   # bump → release 构建（Rust+引擎）→ 部署 → 自动交接 → 快捷方式
```

* 交接日志以 `[takeover]` 标记；旧实例 25s 内未退出则中止启动新版（避免双实例）。
* 回滚：直接运行 `C:\workshop\nvdesk-<旧版本>\nvdesk.exe`（更旧版本不会替换
  新版，会自动让位；需要替换回去时先从托盘退出新版）。
* 引擎孤儿残留的兜底：部署脚本与 daemon 双侧都会清理。
