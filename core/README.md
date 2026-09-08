# trace-core

Trace 的 Rust 核心库。业务重活全在这里，Swift 只做 UI（见根目录 [AGENTS.md](../AGENTS.md)、[docs/](../docs)）。

## 目录

```text
src/
├── lib.rs            # 库入口 + M0 冒烟函数 health_number()
├── ffi/              # swift-bridge 桥接层（唯一跨语言边界）
├── memory/           # 内存分析（M2）
├── disk/             # 磁盘分析（M1，性能最吃紧）
├── process/          # 进程分析（M2）
├── cleaner/          # 清理引擎（M3）
├── rules/            # 风险规则 safe/review/dangerous（M3，安全底线）
└── snapshot/         # 历史快照 SQLite（M4）
build.rs              # swift-bridge 代码生成 → generated/
generated/            # 生成的 Swift/C 胶水（BridgingHeader.h 手写、其余自动生成）
```

## 构建

```bash
cargo build --release  # 编译 UI 使用的优化版 core + 触发 swift-bridge 代码生成
```

产物：`target/release/libtrace_core.a`（staticlib，供 Xcode/SwiftUI 链接）。
磁盘扫描是性能敏感紧循环，App 不链接未优化的 debug staticlib。

## M0 冒烟（验证 swift-bridge 打通，不依赖 Xcode）

```bash
bash scripts/smoke.sh  # cargo build → swiftc 链接 staticlib → 运行 → 校验返回 42
```

预期输出：

```text
health_number() = 42
OK: swift-bridge Rust<->Swift 打通
```

## 现状（M0 完成，M1 进行中）

- ✅ Rust workspace + 目录骨架就位。
- ✅ swift-bridge 打通：`health_number() -> 42` 端到端验证通过。
- ✅ **M1 磁盘扫描核心**：streaming scan + bounded channel 背压 + `(dev,inode)` 去重 + 目录级聚合树（[disk/](src/disk)）。
  - 单测 10 项通过（体积/计数、hardlink 去重、树排序、深度控制、并行正确性、下钻导航、大文件、重复文件×2、index diff）。
  - **可复用并行遍历** [walk.rs](src/disk/walk.rs)：N worker 并行 `read_dir`+`stat`，scan/large_files/duplicates 共用。
  - **精确占用**：体积用 `blocks*512`（实际磁盘占用），比逻辑 len 更准（稀疏/压缩/clone）。
  - **large_files**：有界 top-N 最小堆，内存只与 N 相关。
  - **duplicates**：size 分组 → 内容哈希 → **逐字节校验**（喂删除零误判）；hardlink 不算重复。
  - **index**：`path->size` 索引 + diff（增长/缩小/新增/删除），为快照「增长归因」打基础。
  - 内存验收（扫 ~220GB / 108 万文件）：14 线程 **~15s / 峰值 76MB**，内存与文件数解耦。
- ✅ 已通过 swift-bridge 暴露：`disk_scan`（+ `node_*` 下钻导航）、`disk_large_files`、`disk_duplicates`。
  更深层按需扫描 = UI 对子路径再调 `disk_scan(childPath, depth)`。
- ✅ **M2 内存分析**（[memory/](src/memory)）：Mach `host_statistics64` + `sysctl`（`sys.rs` 隔离 unsafe），
  维度 total/used/free/wired/compressed/app/cached + swap + 内存压力（对齐活动监视器口径）。走原生 API，不解析 vm_stat 文本。
- ✅ **M2 进程分析**（[process/](src/process)）：libproc（`proc_listpids`/`proc_pidinfo`/`proc_pidpath`）建进程树，
  分类识别 Gradle/Kotlin Daemon、Simulator、adb 等，按类别聚合内存，长存活 daemon 判"疑似空闲"。单测 6 项。
- ✅ M2 已暴露 FFI：`memory_overview() -> MemorySummary`、`process_snapshot()`（按下标读进程 + 类别聚合）。
- ✅ **M3 风险规则**（[rules/](src/rules)）：数据表驱动的来源注册表（Xcode/Gradle/npm/pnpm/yarn/cargo/cocoapods/homebrew…），
  每条含 id/展示名/风险分级(safe/review/dangerous)/是否可再生成/解释文案/路径。单测 6 项（不变量：dangerous 必确认、不可再生成绝不 Safe）。
- ✅ **M3 清理引擎**（[cleaner/](src/cleaner)）：`preview()` 发现本机存在的来源并估算可回收体积；
  `execute(source_id, confirm)` **路径由 rules 解析、不接受任意路径**（越权保护），dangerous 必须 confirm。单测 5 项（含确认门槛、越权拒绝）。
  实测预览：本机识别 9 个来源、合计 ~93GB 可回收（Gradle 63G/CocoaPods 25G，Android AVD 正确标 dangerous）。
- ✅ M3 已暴露 FFI：`clean_preview() -> CleanPreview`（逐候选读 id/name/risk/explanation/bytes）、`clean_execute(source_id, confirm) -> 码`。
- ✅ **M4 历史快照**（[snapshot/](src/snapshot)，SQLite/rusqlite bundled）：
  历史点位 + 磁盘浏览器最近完整列表缓存；只存元数据，不存文件内容。
  `record()` 对 rules 来源采集体积（复用 disk::scan）+ 保留策略（48h 前降采样为天级、90d 前删）；
  增长归因 `growth_since`（窗口两端差）与 `growth_recent_live`（实时重扫 vs 最接近点位，短窗更准）。
- ✅ **定时采集决策**（决策收敛在 Rust）：`tick(reason)` 读"距上次采集时间 + 内存压力 + 触发来源"决定是否采集；
  纯函数 `decide` 规则——间隔未到→跳过（手动豁免）、内存压力紧急→跳过（手动/启动豁免）、否则采集。间隔按来源选取（突发 10min / 其余 1h）。Swift 侧只负责"何时敲一下"。
  单测 18 项（内存/临时库 + 调度决策矩阵穷举 + 突发短间隔）。
- ✅ **清理提速**：`preview_cached(max_age)` 体积优先取快照缓存，缺失/过期才实扫。
  实测：实扫预览 **26.9s → 缓存 0.002s**（约 1.3 万倍），大缓存（63GB Gradle）不再每次遍历。
- ✅ M4 已暴露 FFI：`snapshot_record()`、`snapshot_tick(reason) -> TickResult`（did_record/recorded/skip_reason，reason 含 4=突发）、`snapshot_watch_paths()`（关注目录路径，供 FSEvents 订阅）、`snapshot_growth(window)`、`snapshot_growth_recent(window)`、`clean_preview_cached(max_age)`（候选带 `from_cache` 标记）。
- ✅ **SwiftUI 菜单栏 App**（[ui/](../ui)）：`MenuBarExtra(.window)` + `LSUIElement`，常驻状态栏、点图标弹面板、无 Dock 图标。
  面板含三数字概览（内存/压力）+ **增长归因"谁占的"**（时间窗 1h/24h/7d，1h 用实时重扫）+ 清理卡片（风险色标 + 解释 + 可回收体积，走快照缓存秒出），dangerous 弹二次确认。
  拆分：[TraceApp](../ui/TraceApp.swift)（入口）/ [FFIBridge](../ui/FFIBridge.swift)（FFI 门面）/ [PanelView](../ui/PanelView.swift)（面板+状态）/ [GrowthView](../ui/GrowthView.swift)（增长归因）/ [CleanupView](../ui/CleanupView.swift)（清理卡片）。
- ✅ **定时采集调度**（[ui/SnapshotScheduler.swift](../ui/SnapshotScheduler.swift)）：`NSBackgroundActivityScheduler`（省电·可合并·`.background` QoS）跑心跳 + `NSWorkspace.didWakeNotification` 唤醒补采 + App 启动补采 + FSEvents 突发补采；只触发，不决策（决策在 Rust `tick`）。
- ✅ **FSEvents 突发补采**（[ui/BurstWatcher.swift](../ui/BurstWatcher.swift)）：`FSEventStreamCreate` 挂后台 dispatch 队列，只订阅 `snapshot_watch_paths()` 那批目录；去抖后敲 `tick(.burst)`，突发用 10min 短间隔（vs 基线 1h）。三重护栏（FSEvents latency + 去抖 + Rust 节流）防"边构建边猛扫"。
- ✅ **立即采集入口**（[ui/GrowthView.swift](../ui/GrowthView.swift) 内"谁占的"区）：手动敲 `tick(.manual)`（不受节流），采后重算增长并展示最近一次采集状态（`statusMessage`：已采集 N 个目录 / 距上次不足间隔 / 内存压力已跳过）。
- ⏭️ 下一步：待定（M4 历史快照全链路已闭环：采集调度 + 增长归因 + 手动采集 + 状态可视化）。

## Xcode 工程

工程文件不入库，由 [../ui/project.yml](../ui/project.yml) 生成：

```bash
cd ../ui
xcodegen generate     # 生成 Trace.xcodeproj
open Trace.xcodeproj  # 或 xcodebuild -scheme Trace build
```

构建时会自动 `cargo build --release`（预构建脚本），链接优化版
`libtrace_core.a` 并编入生成的 Swift 胶水。

扫描性能与目录复用：见 [disk/README.md](src/disk/README.md)，包含批量元数据读取、时间驱动进度、FSEvents 缓存失效与性能验收命令。

清理方式与批量执行：见 [cleaner/README.md](src/cleaner/README.md)，包含直接删除、原生废纸篓与安全确认约束。
