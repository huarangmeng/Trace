# AGENTS.md — Trace 项目总指引

> 本文件是**总入口指引**，目标是让任何人（或 Agent）能在 5 分钟内理解 Trace 是什么、代码怎么分布、如何开发和排查问题。
> 这里**只做导航和原则约定，不写具体实现细节**。细节请进入对应模块的 README / 代码。

> 📚 **完整方案文档**见 [`docs/`](./docs/README.md)：[产品方案](./docs/product-design.md) · [技术方案](./docs/technical-design.md)。本文件是导航层，`docs/` 是细节层。

---

## 1. 项目是什么

**Trace = macOS Resource Inspector（资源诊断器），不只是一个 Cleaner。**

核心回答两个问题，而不是简单罗列"谁最大"：

- **为什么内存满了？** → 谁占的、能立即释放多少、原因是什么。
- **为什么磁盘满了？** → 谁在增长、过去 N 天增长了多少、能安全清理多少。

面向**开发者场景**：具备"开发环境感知"，能识别 Xcode / Gradle / Android / npm / Docker / Simulator 等来源，并给出**风险分级 + 解释 + 用户确认**后再清理，而不是"找到即删"。

### 第一优先级（不可妥协）

> **工具自身常驻内存必须极低（目标几十 MB 级），扫描 1TB 磁盘时自身仍只占二三十 MB。**

这条决定了所有技术选型和算法设计。凡是与之冲突的方案（如引入 WebView/Electron 常驻层）一律不采纳。

---

## 2. 技术栈（已锁定，不再评估其他方案）

```text
Rust Core  +  SwiftUI UI  +  SQLite
             ↑ swift-bridge          ↑ 轻量历史快照库
不引入 Electron / Tauri / WebView 常驻层
```

- **Rust Core**：所有重活（文件遍历、并行统计、系统 API 调用、清理引擎、后台 watcher）都在这里。
- **SwiftUI**：仅做 UI 展示与交互，通过 **swift-bridge** 调用 Rust Core。UI 层不写业务逻辑。
- **SQLite**：轻量历史快照 + 磁盘浏览器最近完整列表缓存；**只存路径映射、
  体积、mtime、类型、时间戳等元数据，不记录文件内容**。

> 技术栈为最终决策：**Rust + SwiftUI + swift-bridge + SQLite**，不再对比或引入替代方案。

---

## 3. 代码结构导航

```text
Trace/
├── core/                 # Rust Core（业务核心，先看这里）
│   ├── memory/           # 内存分析：Mach host_statistics64 + sysctl
│   ├── disk/             # 磁盘分析：walk / browser_session / directory_cache / duplicates / large_files
│   ├── process/          # 进程分析：libproc 进程树 + 分类
│   ├── cleaner/          # 清理引擎：preview + execute（路径由 rules 解析）
│   ├── rules/            # 风险规则：来源注册表 + safe/review/dangerous（★ 最关键）
│   ├── snapshot/         # 历史快照 SQLite + 定时采集决策（tick/decide 在 Rust 侧）
│   └── ffi/              # swift-bridge 桥接层（每个 opaque 类型独立 extern 块）
├── ui/                   # SwiftUI 菜单栏 App（MenuBarExtra + LSUIElement，只展示）
│   ├── TraceApp.swift    #   入口（菜单栏图标 + 面板 + 装配采集调度器）
│   ├── FFIBridge.swift   #   FFI 门面（取数 + 类型转换）
│   ├── PanelView.swift   #   弹出面板 + 共享状态（三数字概览）
│   ├── DiskExplorerView.swift # 磁盘浏览器（订阅共享扫描 + 历史对照 + 下钻/筛选/选择）
│   ├── GrowthView.swift  #   增长归因"谁占的"（时间窗 1h/24h/7d）
│   ├── CleanupView.swift #   清理卡片（风险色标 + 解释 + 确认）
│   ├── SnapshotScheduler.swift #   采集调度触发器（心跳/启动/唤醒/突发，只敲不决策）
│   ├── DiskCacheWatcher.swift # 目录缓存 FSEvents 事件转发（有效性与复用决策在 Rust）
│   ├── BurstWatcher.swift #   FSEvents 突发监听（去抖后敲 tick(burst)，是否采集由 Rust 决策）
│   └── project.yml       #   XcodeGen 工程定义（不入库 .xcodeproj）
└── AGENTS.md             # 本文件
```

> 结构随开发演进，若与实际不符**以代码为准并回来更新本文件**。

### 模块职责速查

| 模块 | 干什么 | 依赖的系统能力 |
|------|--------|----------------|
| `memory` | 分析物理/Wired/Compressed/App/Cached/Swap，进程内存维度 | Mach: `task_info` / `host_statistics64` |
| `disk` | 从 `/` 逐层 drill down，识别开发者缓存目录 | 文件系统遍历 / APFS |
| `process` | 构建进程树、统计、分类（如识别 Gradle/Kotlin Daemon） | `libproc` / `sysctl` |
| `cleaner` | 各来源专用清理器，计算"可安全清理"体积 | 依赖 `rules` 判定 |
| `rules` | 来源识别 → 是否可再生成 → 风险分级 → 解释文案 | 纯逻辑，无副作用 |

---

## 4. 两条核心业务链路（理解项目的钥匙）

### 清理链路（永远不能是"找到即删"）

```text
文件 → 识别来源 → 识别是否可再生成 → 风险分类 → 解释 → 用户确认 → 删除
```

任何清理动作都必须经过 `rules` 分级（safe / review / dangerous）并向用户展示**类型 / 风险 / 影响 / 预计释放**，确认后才执行。

### 历史快照链路（"为什么满"比"谁最大"更有价值）

```text
定时（每天/每几小时）→ 记录目录 size snapshot → 存 SQLite（path hash + size + timestamp）
→ 可回答："过去 7 天 ~/.gradle/caches 增长了 67GB"
```

---

## 5. 关键工程约束（提 PR / 写代码前必读）

1. **低内存是硬指标**：扫描必须是 **streaming scan**，用 **bounded channel** 控制背压，目录任务队列也必须有界，禁止把整棵目录树一次性读进内存。目录索引使用有界缓冲分批写 SQLite；详见 [扫描模块说明](core/src/disk/README.md)。
2. **系统数据走原生 API，不靠解析文本**：优先 Mach / `libproc` / `sysctl`，**不要** `ps`/`top`/`vm_stat` 再正则解析。
3. **APFS 语义要处理**：**inode 去重**、hardlink / clone 不能重复计数，否则体积统计失真。
4. **rules 是安全底线**：清理器不得绕过 `rules` 直接删除；`dangerous` 级别必须显式二次确认。
5. **UI 层零业务逻辑**：判断、统计、分级全在 Rust Core；Swift 只负责渲染和转发用户操作。
6. **FFI 边界保持窄而清晰**：跨语言只传结构化结果，避免把内部状态泄露到 UI。

---

## 6. 快速上手 / 开发流程

构建与冒烟（M0 已就位）：

```bash
cd core
cargo build --release  # UI 使用优化版 Rust core；同时触发 swift-bridge 生成 generated/
bash scripts/smoke.sh  # 端到端验证 swift-bridge 打通（应输出 health_number() = 42）
```

UI 链接 `core/target/release/libtrace_core.a`；磁盘遍历不得链接未优化的 debug
staticlib（实测明显变慢）。细节见 [core/README.md](./core/README.md)。

建议阅读路径：

1. **先读 `core/rules/`**：理解风险分级模型，这是整个产品价值的核心。
2. **再读一条完整链路**：挑 `disk/scanner` → `cleaner/gradle` → `rules`，走通"扫描→分级→清理"。
3. **最后看 FFI 和 UI**：理解结果如何呈现给用户。

开发新"清理来源"（如新增某工具缓存识别）的标准姿势：

```text
在 cleaner/ 下新增来源模块
  → 在 rules/ 注册来源识别 + 风险分级 + 解释文案
  → 补充"可安全清理"体积计算
  → 通过 FFI 暴露给 UI
```

---

## 7. 排查问题的方向

| 现象 | 先看哪里 |
|------|----------|
| 扫描时自身内存飙高 | `disk/scanner` 的 streaming / bounded channel 是否被破坏；是否一次性收集了全部条目 |
| 磁盘体积统计不对 | `disk` 的 inode 去重 / APFS hardlink·clone 处理 |
| 内存数据和活动监视器对不上 | `memory` 是否只看了 RSS；是否漏了 Compressed / Wired / Cached |
| 进程树不准 / Daemon 识别错 | `process/tree` 与 `process/classification` |
| 清理误删或提示不清 | `rules` 的分级与解释文案，以及 `cleaner` 是否绕过了 rules |
| "过去 N 天增长"数据缺失 | SQLite 快照写入任务是否在跑，快照粒度是否够 |
| 快照没在定时采集 / 采太频繁 | 决策在 `snapshot::tick`/`decide`（间隔·压力·来源），触发在 `ui/SnapshotScheduler`（心跳/唤醒/启动）+ `ui/BurstWatcher`（FSEvents 突发）；别把决策搬去 Swift |
| 突发补采不触发 / 边构建边狂扫 | `BurstWatcher` 是否拿到 `snapshot_watch_paths()`（FSEvents 需完全磁盘访问权限）；节流看 `BURST_MIN_INTERVAL_SECS`(10min) + 去抖窗口 |

**排查原则（与本项目一致）**：坚持深度根因分析（RCA），逻辑收敛在 Rust Core 侧，不在 UI 或调用处打临时补丁绕过问题。

---

## 8. 维护本文件

- 本文件是**导航**，不是设计文档。发现与实际代码不符时，**以代码为准并回来更新**。
- 新增模块 / 改变结构 / 调整核心原则时，务必同步更新第 3、5 节。
- 具体实现细节写在各模块自己的 README 或代码注释里，**不要**堆到这里。
