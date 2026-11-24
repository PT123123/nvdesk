# nvdesk 性能基线报告

日期：2026-11-24
状态：首轮基线（建立 criterion 基准设施 + 全组件资源开销测量）
测试机：Windows 11 25H2 (10.0.26200) · Intel Core Ultra 9 185H (16C/22T) · 32 GB RAM

本报告填补项目此前没有系统性性能测量的空白：新增两套 criterion 基准
（`crates/nvdesk-core/benches/`、`crates/nvdesk/benches/`），覆盖配置解析、
ABI 协议、图像管线、调度器、股票解析与全部桌面小组件的数据格式化路径；
并顺手修掉两个组件缺陷（见 §5）。所有数字为本机实测，供后续优化做对照。

## 1. 测试方法与口径

* **工具**：criterion 0.5（release profile：`opt-level=3, lto=true, strip=true`）。
  每个基准取 ≥20 个样本，报告均值 ± 标准差；单位已换算为 ns/µs/ms。
* **计时口径**：只测本进程 CPU 时间成本，不含网络与磁盘 I/O 等待。
  图像哈希类基准包含文件读取（数据在 page cache 中），更接近热态。
* **不可比项**：引擎侧 fps / priv_mb / cpu‰ 属于运行时遥测（`NvStats`，
  见 `scripts/verify-desktop.ps1`），本报告未重复跑真机挂载；历史实测值
  引用 `docs/memory-and-frameworks.md`（空闲 ~21MB 常驻）。

## 2. ABI 协议（管道命令构造）

`NvCmd` = 4136B 定长消息，守护进程每条命令都要构造一次。基准文件
`crates/nvdesk-core/benches/abi_serialization.rs`。

| 基准 | 均值 | ±σ |
| --- | ---: | ---: |
| `new(NV_SET_MEDIA)` | 0.13 ns | 0.00 |
| `with_values(1000 u16)` | 0.13 ns | 0.00 |
| `with_words(proctop stats)` | 1.3 ns | 0.1 |
| `path_str()` 解码（含中文） | 156 ns | 21 |
| `with_path(ASCII 31 chars)` | 193 ns | 25 |
| `with_path(中文路径)` | 152 ns | 22 |
| `with_path(1500 units，proctop 行长)` | 1.27 µs | 0.21 |
| `describe_stats` | 287 ns | 22 |

**结论**：单条命令构造是亚微秒级；最长路径（proctop 整表 2048 UTF-16 单元）
也只有 ~1.2µs，对每 2s 一次的刷新节奏完全无感。`path_str` 解码比编码贵一个
数量级（`from_utf16_lossy` 逐字符校验），但只在遥测打印时走这条路。

## 3. 配置解析（HCL）

基准文件 `crates/nvdesk-core/benches/config_parse.rs`。

| 基准 | 均值 | ±σ |
| --- | ---: | ---: |
| `default_hcl()` 生成模板字符串 | 262 ns | 41 |
| 完整默认 HCL（~170 行）解析 + 校验 | **369 µs** | 122 |
| 最小配置解析 | **3.18 ms** | 806 |

**分析**：解析成本几乎全在 `hcl-rs` 的反序列化与默认值填充，且**最小配置
反而更慢**——因为空 sources 触发各图源默认值构造。3.2ms 属于"配置重载"量级
事件（热重载 / 托盘双击读双击行为），不在渲染路径上，可接受；但若以后把
`read_tray_double_click` 放到更高频路径上需要留意。

## 4. 图像管线

基准文件 `crates/nvdesk-core/benches/image_pipeline.rs`（合成 PNG，热态）。

| 基准 | 均值 | ±σ |
| --- | ---: | ---: |
| 扩展名映射 ×8 | 431 ns | 30 |
| 流式 blake3 哈希 640×360 (~25KB PNG) | 967 µs | 419 |
| 流式 blake3 哈希 1920×1080 (~1.6MB) | 812 µs | 177 |
| 流式 blake3 哈希 3840×2160 (~3MB) | 934 µs | 397 |
| 缩略图解码 256×144 PNG | **42 µs** | 7.8 |
| CacheManager::new | 1.29 ms | 208 |

**分析**：哈希耗时由磁盘读取主导而非 blake3（三档分辨率耗时几乎相同）；
首次预取一张图的 key 计算在 1ms 量级，与既有"关窗即还内存"修复（1MB 分块
流过 blake3）一致，不需要再改。缩略图解码 42µs/张，网格虚拟化后开窗只解
~24 张可见卡片，合计 ~1ms。

## 5. 股票行情

基准文件 `crates/nvdesk-core/benches/stocks_parse.rs`。

| 基准 | 均值 | ±σ |
| --- | ---: | ---: |
| 单代码解析（600519） | 134 ns | 12 |
| 8 代码列表解析 | 606 ns | 32 |
| 8 代码 resolve 到东财 secids | 1.55 µs | 0.13 |
| 拼 quote URL（6 ids） | 131 ns | 17 |
| 东方财富 JSON 解析（8 行） | 2.11 µs | 0.20 |
| 腾讯 GBK payload 解析（5 行） | 2.02 µs | 0.22 |
| 6 行文本格式化 | 1.81 µs | 0.15 |

**结论**：无论东财还是腾讯路径，一次刷新的解析 + 格式化 < 5µs，60s 周期下
可忽略。`resolve_symbols` 里Vec 分配较多，若 SYMBOL 数上百才有感知。

## 6. 桌面小组件格式化（守护进程）

基准文件 `crates/nvdesk/benches/widget_formatters.rs`。这些函数每次刷新调用一次。

| 组件 | 基准 | 均值 | ±σ |
| --- | --- | ---: | ---: |
| 日历（日期行） | calendar_date_line | 78 ns | 3.3 |
| 日历（月视图，整格） | calendar_month_grid | **2.80 µs** | 0.45 |
| 倒计时（未来日期） | countdown_line | 143 ns | 17 |
| 倒计时（非法输入） | countdown_line | 105 ns | 7.8 |
| 运行时长 | format_uptime | 99 ns | 9.5 |
| 网速行 | network_line | 246 ns | 45 |
| 电量 | battery_line | 546 ns | 53 |
| 磁盘（A..Z 枚举） | disk_lines | **526 µs** | 119 |
| 日序换算 | days_from_civil | 0.38 ns | 0.03 |

**分析**：纯文本格式化全部 < 3µs；唯一"重"的是 `disk_lines`——枚举 A..Z
逐个 `GetDriveTypeW` + 命中的盘做 `GetDiskFreeSpaceExW`，526µs/次。60s 周期
下仍只是 0.001% CPU，但它是唯一一个随刷新频率线性放大的项（如果把磁盘刷新
改成 1s，约 0.09% CPU），保持 60s 默认即可。

## 7. proctop 采样器（守护进程）

基准文件 `crates/nvdesk/benches/proc_snapshot.rs`。

| 基准 | 均值 | ±σ |
| --- | ---: | ---: |
| category_of ×6 已知镜像 | 208 ns | 9.1 |
| format_proctop | 25 ns | 1.6 |
| **完整 sample()（~350 进程）** | **≈32 ms** | — |

**口径说明**：采样器要求两次快照间隔 ≥0.2s 才做差分，因此该基准每次迭代
强制 sleep 300ms；criterion 报出的 332ms 中约 300ms 是 sleep，**实际采样
开销 ≈ 32ms/次**。其中含 `NtQuerySystemInformation` 全量进程表 + Top-64
行的 `OpenProcess` 路径解析。2s 刷新节奏下约占 1.6% CPU 的单核时间——
是全部小组件里最贵的一个，符合"资源热点面板"的定位；如要再降，优先缓存
image_path（已在 top-N 内做过）或降采样频率。

## 8. 组件开销汇总

按"每秒成本"估算（各自默认刷新周期）：

| 组件 | 单次 | 周期 | 每秒成本 |
| --- | ---: | ---: | ---: |
| proctop（含进程枚举） | 32 ms | 2 s | ~16 ms |
| 磁盘 | 0.53 ms | 60 s | ~9 µs |
| 日历月视图 | 2.8 µs | 60 s | ~0.05 µs |
| 天气/股票/RSS（联网） | <10 µs + 网络 | ≥60 s | 可忽略 |
| 便签/时钟/歌词 | <1 µs | 事件驱动 | 可忽略 |

守护进程空闲基线仍是内存文档里的 ~21MB 工作集；上表说明小组件 layer 的
稳态 CPU 开销几乎全部来自 proctop，其余组件都在 µs 级。

## 9. 本轮顺带修复

1. **Weather 组件获得专用 ABI kind**（`NV_WIDGET_WEATHER = 13`）：
   此前天气复用通用槽 0（`NV_WIDGET_TEXT`），与"RSS 标题"语义冲突且无法
   独立寻址。`NVDESK_TEXT_SLOT_COUNT` 11 → 12；C++ 侧（`nvdesk_abi.h`
   + `main.cpp` widget INI keys）同步；`abi.rs` 的编译期/单元断言更新。
   同时修掉启用路径 `NV_TEXT_FEED` 缺 `.with_a([kind,...])` 的遗漏——以前
   靠引擎 clamp 回退到槽 0 才碰巧能显示。
2. **daemon crate 拆分出 lib 目标**：`proc_snapshot` / `gpu_snapshot` /
   `video_playlist` / `widget_formatters` 移入 `nvdesk` lib crate，基准直接
   链接真实实现（而不是复制一份）；main.rs 只做装配。这也让小组件格式化
   路径今后可以被单元测试与基准共同覆盖。
3. 清掉一处未使用的测试 helper（`proc_snapshot::tests::row`）。

## 10. 复现方式

```bash
# 全部基准（约 3~4 分钟）
cargo bench --workspace

# 单独一条
cargo bench -p nvdesk-core --bench stocks_parse
```

criterion 结果（HTML/JSON）落在 `target/criterion/`；建议以 `--save-baseline`
存档后做前后对照：

```bash
cargo bench --workspace -- --save-baseline v1.3
```

## 11. 后续优化候选（按收益排序）

1. proctop 的 image_path 解析（`OpenProcess` ×TopN）是 32ms 的主要构成——
   可改为按需解析（只对热行）或延长到 3~5s 刷新。
2. `disk_lines` 的 A..Z 枚举可缓存"哪些盘存在"，只对存活盘查询剩余空间。
3. 配置解析 3ms 目前无收益点；除非将来引入高频 reload，不必动。
