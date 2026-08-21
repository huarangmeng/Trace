# Trace 技术方案

> 定义"怎么做到"。产品目标见 [product-design.md](./product-design.md)。导航见 [AGENTS.md](../AGENTS.md)。
> 本文是设计层文档；函数级细节写在各模块 README / 代码注释。

---

## 1. 架构总览

```text
┌──────────────────────────────────────────┐
│                 SwiftUI                   │  UI 层：只渲染 + 转发操作，零业务逻辑
│   Memory / Disk / Process / Cleaner 视图   │
└───────────────────┬──────────────────────┘
                    │  swift-bridge（类型安全桥接，只传结构化结果）
┌───────────────────▼──────────────────────┐
│                 Rust Core                 │  业务核心：遍历/统计/系统调用/清理/watcher
│  memory · disk · process · cleaner · rules│
│           + snapshot(SQLite)              │
└───────────────────┬──────────────────────┘
                    │  Mach / libproc / sysctl / APFS / fs
┌───────────────────▼──────────────────────┐
│               macOS System                │
└──────────────────────────────────────────┘
```

**分层铁律**：

- 判断、统计、分级**全在 Rust Core**；Swift 不做业务决策。
- FFI 边界**窄而清晰**：只跨语言传结构化结果（DTO），不泄露内部状态与句柄。
- 系统数据**走原生 API**，不 `ps`/`top`/`vm_stat` 再正则解析文本。

---

## 2. 技术栈（已锁定，不再评估其他方案）

| 层 | 选择 |
|----|------|
| 核心 | **Rust** |
| UI | **SwiftUI** |
| 桥接 | **swift-bridge** |
| 历史 | **SQLite** |

以上为最终决策，不再对比或引入替代方案。

---

## 3. 工程结构与产物

```text
Trace/
├── core/                    # Rust workspace（staticlib + 可选 CLI）
│   ├── Cargo.toml
│   ├── build.rs             # swift-bridge 代码生成
│   ├── src/
│   │   ├── memory/          # system / process / pressure / swap
│   │   ├── disk/            # scanner / index / duplicates / large_files
│   │   ├── process/         # tree / stats / classification
│   │   ├── cleaner/         # xcode / gradle / android / npm / docker / system
│   │   ├── rules/           # safe / review / dangerous（★ 安全底线）
│   │   ├── snapshot/        # SQLite 历史快照
│   │   └── ffi/             # swift-bridge #[swift_bridge::bridge] 桥接定义
│   └── generated/           # swift-bridge 生成的 .swift / 头文件
├── ui/                      # Xcode 工程（SwiftUI），链接 core 的 xcframework
├── docs/                    # 本目录
└── AGENTS.md
```

- **Core 产物**：`staticlib`，打包为 `xcframework` 供 Xcode 链接；可选一个 `trace-cli` 便于无 UI 调试与性能验收。
- **构建流水**（脚手架落地后补全命令）：`cargo build`（触发 swift-bridge 代码生成）→ 打包 xcframework → Xcode 链接。

---

## 4. 模块设计

### 4.1 `disk` — 磁盘分析（性能最吃紧）

职责：从任意根路径 drill down，产出目录/来源维度的体积树；正确处理 APFS。

关键算法（**低内存硬指标的核心**）：

1. **Streaming scan**：遍历产生的条目**流式**经 bounded channel 送给聚合器，**禁止**先收集全量再统计。
2. **Bounded channel 背压**：生产者（walker）与消费者（aggregator）用有界队列解耦，队列满则 walker 阻塞，内存占用被队列容量钳制。
3. **并行遍历**：多线程分派子目录（如 `rayon`/自建线程池 + `jwalk` 思路），但共享聚合状态最小化、避免锁竞争。
4. **inode 去重**：以 `(device_id, inode)` 为键去重，**hardlink / APFS clone 只计一次**，否则体积虚高。
5. **增量索引**：`index` 子模块缓存上次结果，二次扫描只 diff 变化子树。

数据结构原则：聚合树只保留**到某深度的目录级节点**，叶子文件不常驻；深挖时按需二次扫描子树。

> 排查入口：扫描内存飙高 → 先查 streaming/bounded channel 是否被破坏、是否某处 `collect()` 了全量条目。

### 4.2 `memory` — 内存分析

macOS 内存不能只看 RSS。维度：

```text
Physical / Wired / Compressed / App / Cached Files / Swap  + Memory Pressure
```

系统级：`host_statistics64`（`vm_statistics64`）+ `sysctl`。
进程级：`task_info` / `mach_task_basic_info`（拿到 phys_footprint 等），拆分 Heap / Native / mmap / Shared / Other。

### 4.3 `process` — 进程分析

- `tree`：用 `libproc`（`proc_pidinfo` / `proc_listpids`）+ ppid 构建进程树。
- `stats`：每进程内存/CPU/存活时长。
- `classification`：识别 Gradle Daemon / Kotlin Daemon / Simulator / adb 等；结合"存活时长 + 无任务"判定**空闲**，支撑"终止空闲 Daemon"。

### 4.4 `cleaner` — 清理引擎

每种来源一个子模块（xcode/gradle/android/npm/docker/system…）。职责：定位目录、计算**可安全清理体积**、执行删除。

**强约束**：清理器**不得绕过 `rules`**；删除前必须拿到 `rules` 的分级与解释；`dangerous` 需二次确认信号。

### 4.5 `rules` — 风险规则（★ 最关键，纯逻辑无副作用）

清理链路的安全底线：

```text
文件/目录 → 识别来源 → 是否可再生成 → 风险分级(safe/review/dangerous) → 解释文案
```

产出的分级 + 解释直接驱动 UI 卡片。规则以数据/表驱动，便于新增来源。

### 4.6 `snapshot` — 历史快照（SQLite）

只记录元数据，**不记录文件内容**：

```sql
-- 目录快照：path 用 hash 存，降低体积与隐私风险
CREATE TABLE dir_snapshot (
    id          INTEGER PRIMARY KEY,
    path_hash   BLOB    NOT NULL,   -- 目录路径 hash
    size_bytes  INTEGER NOT NULL,
    taken_at    INTEGER NOT NULL    -- unix ts
);
CREATE INDEX idx_snap_path_time ON dir_snapshot(path_hash, taken_at);

-- 可选：path_hash -> 真实路径的本地映射（仅本机、便于展示）
CREATE TABLE path_dict (
    path_hash BLOB PRIMARY KEY,
    path      TEXT NOT NULL
);

-- 磁盘浏览器跨启动首屏：每个父目录只保留最近一次完整结果
CREATE TABLE browser_listing_meta (
    parent_hash BLOB PRIMARY KEY,
    taken_at    INTEGER NOT NULL
);
CREATE TABLE browser_listing_cache (
    parent_hash   BLOB NOT NULL,
    child_hash    BLOB NOT NULL,
    is_dir        INTEGER NOT NULL,
    size_bytes    INTEGER NOT NULL,
    file_count    INTEGER NOT NULL,
    modified_secs INTEGER NOT NULL,
    category      INTEGER NOT NULL,
    PRIMARY KEY(parent_hash, child_hash)
);
```

浏览器缓存只在**完整、未取消的扫描**结束后事务写入；启动/切回目录时按
“内存 LRU → SQLite 最近完整结果 → 首次浅扫”取首屏，同时后台实时校准。最多
保留 32 个父目录，单层超过 4096 项不持久化，避免数据库和首屏读取无界增长。

采集策略（**每小时基线 + 事件补采 + 手动**）：

- **每小时基线**：定时对**关注目录集合**（开发者缓存目录）采样。只扫这批目录 + 走增量索引，成本很低。
- **FSEvents 突发补采**：用 macOS FSEvents 监听关注目录子树，短时间大幅变化时**额外补拍一张**，抓住"14:10 涨 60GB、14:40 又清掉"这类整点采样会漏掉的突发。**已实现**：Swift 侧 `BurstWatcher`（`FSEventStreamCreate` + `FSEventStreamSetDispatchQueue` 挂后台队列，只订阅 `snapshot_watch_paths()` 那批目录）去抖后敲 `tick(4=burst)`；**是否采集仍由 Rust 决策**，突发用更短的最小间隔（`BURST_MIN_INTERVAL_SECS`=10min）而非基线 1h，既灵敏又不会"边构建边猛扫"。三重护栏：FSEvents latency（OS 合并）→ BurstWatcher 去抖 → Rust 10min 节流。
- **唤醒 / 启动补采**：macOS 定时器在系统休眠期间不触发，故在**唤醒和 App 启动时各补一张**，补齐休眠空档。
- **手动采集**：用户可随时"立即采集一次"（如构建前后各拍一张对比）。
- **调度机制**：用 macOS 友好、可合并、省电、能感知休眠的定时机制，**不要**裸线程 `sleep` 轮询（费电且休眠时形同虚设）。**已实现**：Swift 侧 `SnapshotScheduler` 用 `NSBackgroundActivityScheduler`（省电、可被系统合并、`.background` QoS）跑心跳，`NSWorkspace.didWakeNotification` 监听唤醒，`BurstWatcher` 监听 FSEvents 突发，App 启动补采一次；Swift 只负责"何时敲一下"，**"是否真的该采集"的决策全在 Rust `snapshot::tick`**（读距上次采集时间 + 内存压力 + 触发来源），契合"逻辑收敛在工具侧"。心跳唤起频率（约 30min）与"是否到点（约 1h）"解耦：前者是唤起，后者由 Rust 用 `taken_at` 精确判断。
  - **决策规则**（`snapshot::decide`，纯函数、穷举单测）：距上次不足间隔 → 跳过（手动豁免）；内存压力**紧急** → 跳过（手动/启动豁免，用户意图或首采优先）；否则采集。间隔按来源选取（突发 10min / 其余 1h，见 `TickReason::min_interval_secs`）。触发来源：0心跳/1启动/2唤醒/3手动/4突发。

采集期铁律（**采集绝不能拖慢用户机器**）：

- **内存**：采集复用磁盘扫描的 streaming + bounded channel，只累加目录级 size，峰值内存在几十 MB 上限内，与文件数解耦。
- **不卡顿**：采集在**低优先级后台线程 + 低 I/O QoS**（`utility`/`background`）运行；控制并发与 I/O 速率，避免与用户操作抢盘。
- **可让路 / 可跳过**：检测到系统内存压力高或用户正重度使用时，自动降速或跳过本次基线（下次或事件补采会补上）。

查询方式（让"最近 1 小时"真正准）：

- **过去 N 天增长**：同 `path_hash` 在时间窗两端 `size_bytes` 差。
- **最近 1 小时（短窗）**：首屏先查 SQLite 历史点位，绝不阻塞实时重扫；
  启动/心跳补采完整落库后通知 UI 重查。用户显式点“立即采集”可获取当前点，
  在首屏速度与短窗精度之间保持清晰边界。

保留与降采样（契合"自身极轻"）：

- 近 48 小时保留**小时级**；更早**降采样为每天一条**。长期库控制在几百 KB 量级。

---

## 5. 桥接边界设计（swift-bridge）

- **形态**：**swift-bridge**。用 `#[swift_bridge::bridge]` 声明桥接接口，`build.rs` 生成对应 Swift 侧类型与胶水代码，Swift 直接以原生类型调用，无需手写头文件或 C ABI。
- **数据**：跨边界只传**结构化结果**（bridge 声明的 struct / enum / String / Vec）。所有权与释放由 swift-bridge 生成的桥接层管理，避免手工 `malloc/free` 错乱。
- **长任务**：扫描等长任务在 Rust 侧线程运行，通过**进度句柄轮询**或回调把流式结果与进度喂给 UI，支持取消（cancel token）。
- **错误**：Rust 侧返回 `Result` 经 swift-bridge 映射为 Swift 可处理的结果；不 panic 跨边界（`catch_unwind` 兜底）。

已实现（M1 磁盘 + M2 内存/进程）：

```text
// M1 磁盘扫描 + 下钻导航
disk_scan(path, max_depth) -> DiskScanResult   // opaque 句柄，持有扁平化目录树
  .total_bytes() / .files() / .dirs() / .deduped() / .errors()
  // 按节点索引 O(1) 导航（节点 0 = 扫描根）：
  .node_name(node) / .node_path(node) / .node_bytes(node) / .node_file_count(node)
  .node_child_count(node) / .node_child_index(node, i)  // i-th 子目录的节点索引
disk_large_files(path, top_n, min_size) -> LargeFilesResult   // top-N 大文件
disk_duplicates(path, min_size) -> DuplicatesResult           // 重复文件组
disk_list_shallow(path) -> DirListing        // 只 read_dir 一层，首屏毫秒级返回
disk_list_start(path) -> DirScanHandle       // Rust 后台全量扫描，可轮询/取消
  .scan_done() / .scan_cancel()
  .scan_entry_count() / .scan_entry_path(i) / .scan_entry_bytes(i) / ...

// M2 内存
memory_overview() -> MemorySummary   // total/used/free/wired/compressed/app/cached
                                     // + swap_total/used + pressure(0..3)
// M2 进程
process_snapshot() -> ProcessSnapshot  // opaque，按下标读进程 + 按类别聚合
  .proc_count() / .proc_pid(i) / .proc_ppid(i) / .proc_name(i) / .proc_rss(i)
  .proc_uptime(i) / .proc_kind_code(i) / .proc_kind_label(i) / .proc_is_idle(i, thr)
  .kind_group_count() / .kind_group_label(g) / .kind_group_procs(g) / .kind_group_rss(g)

// M3 清理（rules + cleaner）
clean_preview() -> CleanPreview   // opaque，本机存在的可清理来源（按体积降序）
  .cand_count() / .cand_id(i) / .cand_name(i) / .cand_risk(i)  // risk:1安全/2审阅/3危险
  .cand_explanation(i) / .cand_path(i) / .cand_bytes(i) / .cand_from_cache(i) / .total_reclaimable()
clean_preview_cached(max_age_secs) -> CleanPreview  // 体积优先取快照缓存，大缓存秒出
clean_execute(source_id, confirm) -> u32   // 0删除/1未知/2不存在/3需确认/4错误

// M4 历史快照
snapshot_record() -> u32                  // 对 rules 来源采集一次快照（写库）
snapshot_tick(reason) -> TickResult       // 调度心跳：是否采集由 Rust 决策（决策收敛在工具侧）
                                          // reason:0心跳/1启动/2唤醒/3手动/4突发(FSEvents)
                                          // .did_record / .recorded / .skip_reason(0未跳过/1间隔未到/2内存压力)
snapshot_watch_paths() -> WatchPaths      // 关注目录（=采集来源）路径，供 Swift FSEvents 精确订阅
  .watch_count() / .watch_path(i)
snapshot_growth(window_secs) -> GrowthReport        // 窗口两端差
snapshot_growth_recent(window_secs) -> GrowthReport // 实时重扫 vs 最接近点位（短窗更准）
  .entry_count() / .entry_path(i) / .entry_old(i) / .entry_new(i) / .entry_delta(i)
```

- 磁盘浏览器采用**缓存优先的两阶段加载**：命中会话级有界 LRU 时先展示上次完整
  结果；首次进入才用 `disk_list_shallow` 列当前层（目录占用暂未知）。两种情况都
  由 `DirScanHandle` 在 Rust 后台做一次完整流式扫描，完成后原子替换精确合计并
  更新缓存。下钻会取消旧句柄并清空 walker 队列，避免多个扫描重叠抢盘。体积口径
  `blocks*512`，保持跨兄弟目录的全局 `(dev,inode)` 去重。
- 内存/进程走原生 API（Mach `host_statistics64`/`sysctl`、libproc），不解析 vm_stat/ps 文本。
- **清理安全底线**：`clean_execute` 只接受来源 `id`，**路径由 rules 解析、调用方无法传任意路径**；`dangerous` 必须 `confirm=true`。清理器不绕过 rules。
- **快照提速**：有定时快照后 `clean_preview_cached` 用缓存体积秒出（实测 26.9s→0.002s）；快照库 rusqlite bundled，只存元数据。
- swift-bridge 注意：多个 opaque 类型需**各用独立 `extern "Rust"` 块**，否则 `&self` 归属无法推断。

后续里程碑（示意，非最终签名）：

```text
process kill_idle(pid) // 终止空闲 Daemon
snapshot 采样/增长归因（M4）
```

---

## 6. 性能与内存预算（第一优先级的落地）

| 场景 | 目标 |
|------|------|
| 空闲常驻 | 几十 MB 级 |
| 扫描 1TB 磁盘峰值 | 二三十 MB 级（不随文件数线性膨胀） |
| 首屏三数字 | 秒级 |

保障手段：

1. **有界内存**：bounded channel + 聚合树只存目录级节点 → 内存与队列容量/树深相关，**与文件总数解耦**。
2. **零文本解析**：系统数据走原生 API，省去大字符串缓冲与解析开销。
3. **可取消 + 流式**：UI 边扫边显示，避免为"完整结果"驻留大对象。
4. **CI 内存回归**：`trace-cli` 跑基准扫描，测峰值 RSS 并设阈值门禁，防止回归。

---

## 7. 关键风险与对策

| 风险 | 影响 | 对策 |
|------|------|------|
| 全量 `collect` 破坏流式 | 内存飙高，违背硬指标 | code review 红线 + CI 内存门禁 |
| APFS clone/hardlink 重复计数 | 体积统计失真 | `(dev, inode)` 去重，单测覆盖 clone 场景 |
| 只看 RSS | 内存数据与系统对不上 | 用 phys_footprint / vm_statistics64 多维度 |
| 清理误删 | 数据损失 | rules 强制分级 + dangerous 二次确认 + 干跑预览 |
| FFI 内存管理错乱 | 崩溃/泄漏 | 用 swift-bridge 生成的桥接层管理所有权，不手工 malloc/free，`catch_unwind` 兜底 |
| 权限（TCC/全盘访问） | 扫不到部分目录 | 明确请求全盘访问权限，优雅降级并提示 |

---

## 8. 里程碑

| 阶段 | 交付 | 验收 |
|------|------|------|
| M0 脚手架 | Rust workspace + 空 SwiftUI 壳 + swift-bridge 打通（返回一个数字） | Swift 能调 Rust 并显示 |
| M1 磁盘 | `disk` streaming scan + APFS 去重 + drill down | 扫 1TB 峰值内存达标；体积准确 |
| M2 内存/进程 | `memory` 多维度 + `process` 树/分类 | 与活动监视器可对齐；识别 Gradle Daemon |
| M3 清理 | `rules` + `cleaner`(xcode/gradle/npm) + 解释卡片 | 零误删；dangerous 二次确认 |
| M4 历史 | `snapshot` SQLite + "过去 N 天增长" | 能归因某目录某时段增长 |
| M5 增强 | watcher / 重复文件 / 更多来源 | 常驻内存仍达标 |

---

## 9. 待定决策（Open Questions）

- 遍历库：自建线程池 vs `jwalk`/`ignore` —— 以内存峰值基准结果为准。
- 权限模型：是否需要 Helper Tool 处理需提权的清理项。

> 技术栈（Rust / SwiftUI / swift-bridge / SQLite）与快照采样策略（每小时基线 + FSEvents 突发补采 + 唤醒/启动补采 + 手动；近 48h 小时级、更早降采样为天级）已锁定，不在待定之列。
