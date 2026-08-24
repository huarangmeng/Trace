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

            // 时间窗切换。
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

            // 最近一次采集状态（手动/自动都会更新）。
            if let tick = model.lastTick, !model.collecting {
                Label(tick.statusMessage, systemImage: tick.didRecord ? "checkmark.circle" : "info.circle")
                    .font(.caption2)
                    .foregroundStyle(tick.didRecord ? Color.secondary : Color.orange)
            }

            content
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
                Text("暂无增长数据")
                    .font(.caption).foregroundStyle(.secondary)
                Text("需要一段历史快照后才能归因。点下方按钮采集当前快照，稍后再看。")
                    .font(.caption2).foregroundStyle(.tertiary)
                    .multilineTextAlignment(.center)
                Button("采集当前快照") { model.collectNow() }
                    .controlSize(.small)
                    .disabled(model.collecting)
            }
            .frame(maxWidth: .infinity)
            .padding(.vertical, 8)
        } else {
            ForEach(rankedTop) { item in
                Button {
                    onOpenPath(item.path)
                } label: {
                    GrowthRow(item: item, maxDelta: maxDelta)
                }
                .buttonStyle(.plain)
                .help("在磁盘浏览器中打开 \(item.path)")
            }
        }
    }

    // 取增长量 TOP（面板紧凑，最多 6 条）。
    private var rankedTop: [GrowthItem] {
        Array(model.growth.prefix(6))
    }
    private var maxDelta: Int64 {
        model.growth.first?.delta ?? 1
    }
}

/// 单行增长条目：名称 + 增长量 + 相对占比条。
struct GrowthRow: View {
    let item: GrowthItem
    let maxDelta: Int64

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack {
                Text(item.name.isEmpty ? item.path : item.name)
                    .font(.subheadline)
                    .lineLimit(1).truncationMode(.middle)
                Spacer()
                Text("+\(humanBytes(UInt64(item.delta)))")
                    .font(.system(.subheadline, design: .rounded).weight(.semibold))
                    .foregroundStyle(.orange)
                    .monospacedDigit()
                Image(systemName: "chevron.right")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
            }
            // 相对最大增长的占比条，直观看出谁涨最多。
            GeometryReader { geo in
                ZStack(alignment: .leading) {
                    Capsule().fill(.quaternary).frame(height: 4)
                    Capsule().fill(.orange)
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
        guard maxDelta > 0 else { return 0 }
        return CGFloat(item.delta) / CGFloat(maxDelta)
    }
}
