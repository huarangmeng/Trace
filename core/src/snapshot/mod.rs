//! 历史快照（SQLite）。只记录 `path hash + size + timestamp`，不记录文件内容。
//!
//! 采集策略（见 docs/technical-design.md §4.6，已锁定）：
//! 每小时基线 + FSEvents 突发补采 + 唤醒/启动补采 + 手动采集。
//! 采集期铁律：复用 streaming + bounded channel 保持几十 MB 内存上限；
//! 低优先级后台线程 + 低 I/O QoS，不拖慢用户机器；内存压力高时降速或跳过。
//!
//! 查询：过去 N 天增长 = 同 path_hash 时间窗两端 size 差；
//! 最近 1 小时用"实时重扫 vs 最接近的快照"相减，避免整点相位偏差。
//! 保留：近 48h 小时级，更早降采样为天级。
//!
//! M4 起填充。
