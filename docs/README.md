# Trace 设计文档

> 本目录存放 Trace 的**完整方案文档**。AGENTS.md 是导航层（5 分钟理解全局），本目录是细节层（我们要做成什么样、怎么做）。

## 阅读顺序

1. [产品方案 product-design.md](./product-design.md) — 我们要做成什么样：定位、价值、功能、交互、分期。
2. [技术方案 technical-design.md](./technical-design.md) — 怎么做到：架构、模块、算法、数据、FFI、性能、里程碑。

## 一句话定位

> **Trace 是一个 macOS 资源诊断器（Resource Inspector）**，回答"为什么内存/磁盘满了"，具备开发环境感知，用 Rust Core 把自身常驻内存压到几十 MB 级，UI 用 SwiftUI（经 swift-bridge 桥接），历史快照存 SQLite。

## 文档维护约定

- 产品/技术方向发生变化时，先改本目录文档，再改代码，最后回头同步 [AGENTS.md](../AGENTS.md)。
- 具体实现细节（函数级）写在各模块 README / 代码注释，不堆进方案文档。
- 文档与代码冲突时**以代码为准**，并回来订正文档。
