import SwiftUI

// 增长归因区：回答"最近 1 小时/24 小时/7 天，磁盘被谁占用最多"。
// 首屏只读 SQLite 历史快照；后台补采完成后由通知触发缓存重查。

struct GrowthSection: View {
    @ObservedObject var model: PanelModel
    /// 点击某条归因时回调：把对应路径交给上层跳转到磁盘浏览器。
    var onOpenPath: (String) -> Void = { _ in }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text("谁占的").font(.headline)
                Spacer()
                if model.analyzingGrowth || model.collecting {
                    ProgressView().controlSize(.small)
                } else if !model.growth.isEmpty {
                    Text("净增长 +\(humanBytes(UInt64(max(model.totalGrowth, 0))))")
                        .font(.caption).foregroundStyle(.secondary)
                }
                // 立即采集：手动敲一次快照（决策仍在 Rust，手动不受节流）。
                Button {
                    model.collectNow()
                } label: {
                    Image(systemName: "camera.aperture")
                }
                .buttonStyle(.borderless)
                .disabled(model.collecting)
                .help("立即采集一次当前快照")
            }

            // 时间窗切换（主视角）。
            Picker("时间窗", selection: $model.growthWindow) {
                ForEach(GrowthWindow.allCases) { w in
                    Text(w.rawValue).tag(w)
                }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .onChange(of: model.growthWindow) { _, _ in
                model.analyzeGrowth()
            }

            // 自定义窗口：调节小时数（仅 .custom 显示）。
            if model.growthWindow == .custom {
                HStack(spacing: 8) {
                    Text("窗口")
                        .font(.caption).foregroundStyle(.secondary)
                    Slider(value: $model.customWindowHours, in: 1...168, step: 1)
                        .onChange(of: model.customWindowHours) { _, _ in
                            model.analyzeGrowth()
                        }
                    Text(customWindowLabel)
                        .font(.caption.weight(.medium)).monospacedDigit()
                        .frame(width: 52, alignment: .trailing)
                }
            }

            content
        }
    }

    // 列表上方的轻量工具条：排序方式 + 短窗精确重扫。仅在有数据时出现，
    // 避免空状态下堆一排看不懂用途的控件。
    private var listToolbar: some View {
        HStack(spacing: 10) {
            Menu {
                ForEach(GrowthSort.allCases) { s in
                    Button {
                        model.growthSort = s
                    } label: {
                        if model.growthSort == s {
                            Label(s.rawValue, systemImage: "checkmark")
                        } else {
                            Text(s.rawValue)
                        }
                    }
                }
            } label: {
                Label("按\(model.growthSort.rawValue)", systemImage: "arrow.up.arrow.down")
                    .font(.caption)
            }
            .menuStyle(.borderlessButton)
            .fixedSize()

            Spacer()

            // 短窗才提供实时重扫（长窗重扫代价大且意义有限）。
            if model.growthWindow.isShort {
                Button {
                    model.rescanRecent()
                } label: {
                    if model.rescanning {
                        ProgressView().controlSize(.mini)
                    } else {
                        Label("精确重扫", systemImage: "arrow.triangle.2.circlepath")
                            .font(.caption)
                    }
                }
                .buttonStyle(.borderless)
                .disabled(model.rescanning || model.collecting)
                .help("对关注目录实时重扫，消除整点相减的相位误差（更准，稍慢）")
            }
        }
    }

    @ViewBuilder
    private var content: some View {
        if model.analyzingGrowth && model.growth.isEmpty {
            Text("正在读取历史快照…")
                .font(.caption).foregroundStyle(.secondary)
                .frame(maxWidth: .infinity, alignment: .center)
                .padding(.vertical, 10)
        } else if model.growth.isEmpty {
            // 无数据：多因缺历史基线（快照刚建立），提示怎么获得归因。
            VStack(spacing: 6) {
                Image(systemName: "clock.arrow.circlepath")
                    .font(.title3).foregroundStyle(.tertiary)
                Text("暂无增长数据")
                    .font(.caption).foregroundStyle(.secondary)
                Text("需要一段历史快照后才能归因。先采集当前快照，稍后再回来看谁在涨。")
                    .font(.caption2).foregroundStyle(.tertiary)
                    .multilineTextAlignment(.center)
                Button {
                    model.collectNow()
                } label: {
                    Label("采集当前快照", systemImage: "camera.aperture")
                }
                .controlSize(.small)
                .disabled(model.collecting)
                .padding(.top, 2)

                // 最近一次采集反馈（首次采集只有一个点位，还算不出增长，给个确认）。
                if let tick = model.lastTick, !model.collecting {
                    Text(tick.statusMessage)
                        .font(.caption2)
                        .foregroundStyle(tick.didRecord ? Color.secondary : Color.orange)
                }
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 14)
        } else {
            listToolbar
            ForEach(rankedTop) { item in
                Button {
                    onOpenPath(item.path)
                } label: {
                    GrowthRow(item: item, maxValue: maxValue, sort: model.growthSort)
                }
                .buttonStyle(.plain)
                .help("在磁盘浏览器中打开 \(item.path)")
            }
        }
    }

    // 取当前排序维度的 TOP（面板紧凑，最多 6 条）。
    private var rankedTop: [GrowthItem] {
        Array(model.sortedGrowth.prefix(6))
    }
    // 占比条的分母：增长量维度用最大增长，占用维度用最大占用。
    private var maxValue: Int64 {
        switch model.growthSort {
        case .delta:
            return model.sortedGrowth.first?.delta ?? 1
        case .occupancy:
            return Int64(model.sortedGrowth.first?.newSize ?? 1)
        }
    }

    // 自定义窗口时长的紧凑标签（小于 48h 用小时，否则用天）。
    private var customWindowLabel: String {
        let h = Int(model.customWindowHours)
        if h < 48 { return "\(h) 小时" }
        return "\(h / 24) 天"
    }
}

/// 单行增长条目：名称 + 增长量/当前占用 + 相对占比条。
struct GrowthRow: View {
    let item: GrowthItem
    let maxValue: Int64
    let sort: GrowthSort

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack {
                Text(item.name.isEmpty ? item.path : item.name)
                    .font(.subheadline)
                    .lineLimit(1).truncationMode(.middle)
                Spacer()
                // 占用维度显示当前占用（并附带增长量小字），增长维度突出 +增长量。
                if sort == .occupancy {
                    Text(humanBytes(item.newSize))
                        .font(.system(.subheadline, design: .rounded).weight(.semibold))
                        .monospacedDigit()
                    Text("+\(humanBytes(UInt64(item.delta)))")
                        .font(.caption2).foregroundStyle(.orange).monospacedDigit()
                } else {
                    Text("+\(humanBytes(UInt64(item.delta)))")
                        .font(.system(.subheadline, design: .rounded).weight(.semibold))
                        .foregroundStyle(.orange)
                        .monospacedDigit()
                }
                Image(systemName: "chevron.right")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
            }
            // 相对最大值的占比条，直观看出谁最突出。
            GeometryReader { geo in
                ZStack(alignment: .leading) {
                    Capsule().fill(.quaternary).frame(height: 4)
                    Capsule().fill(sort == .occupancy ? Color.blue : Color.orange)
                        .frame(width: geo.size.width * ratio, height: 4)
                }
            }
            .frame(height: 4)
            Text(item.path)
                .font(.caption2).foregroundStyle(.tertiary)
                .lineLimit(1).truncationMode(.middle)
        }
        .padding(.vertical, 2)
        .contentShape(Rectangle())
    }

    private var ratio: CGFloat {
        guard maxValue > 0 else { return 0 }
        let v = sort == .occupancy ? Int64(item.newSize) : item.delta
        return CGFloat(v) / CGFloat(maxValue)
    }
}
