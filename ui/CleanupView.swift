import SwiftUI

// 清理区：列出可清理来源（风险色标 + 解释 + 可回收体积），点清理走安全链路。
// dangerous 级别弹二次确认（对齐 rules 的安全底线）。

struct CleanupSection: View {
    @ObservedObject var model: PanelModel
    @State private var pendingConfirm: CleanSource? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text("可清理").font(.headline)
                Spacer()
                if model.scanningClean {
                    ProgressView().controlSize(.small)
                } else if !model.sources.isEmpty {
                    Text("可回收 \(humanBytes(model.totalReclaimable))")
                        .font(.caption).foregroundStyle(.secondary)
                }
            }

            if let msg = model.lastMessage {
                Text(msg).font(.caption).foregroundStyle(.secondary)
            }

            if model.sources.isEmpty && !model.scanningClean {
                Text("未发现可清理来源")
                    .font(.caption).foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .center)
                    .padding(.vertical, 12)
            } else {
                ForEach(model.sources) { source in
                    CleanCard(source: source) {
                        if source.requiresConfirm {
                            pendingConfirm = source
                        } else {
                            model.clean(source, confirm: false)
                        }
                    }
                }
            }
        }
        // dangerous 二次确认（rules 安全底线：危险来源不可一键删）。
        .confirmationDialog(
            confirmTitle,
            isPresented: Binding(
                get: { pendingConfirm != nil },
                set: { if !$0 { pendingConfirm = nil } }
            ),
            presenting: pendingConfirm
        ) { source in
            Button("清理 \(source.name)（\(humanBytes(source.bytes))）", role: .destructive) {
                model.clean(source, confirm: true)
                pendingConfirm = nil
            }
            Button("取消", role: .cancel) { pendingConfirm = nil }
        } message: { source in
            Text(source.explanation)
        }
    }

    private var confirmTitle: String {
        pendingConfirm.map { "确认清理「\($0.name)」？此操作有风险" } ?? ""
    }
}

/// 单个清理来源卡片：左侧风险色条 + 名称/解释，右侧体积 + 清理按钮。
struct CleanCard: View {
    let source: CleanSource
    let onClean: () -> Void

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            RoundedRectangle(cornerRadius: 2)
                .fill(riskColor)
                .frame(width: 4)

            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text(source.name).font(.subheadline.weight(.medium))
                    RiskBadge(risk: source.risk, label: source.riskLabel, color: riskColor)
                }
                Text(source.explanation)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }

            Spacer(minLength: 4)

            VStack(alignment: .trailing, spacing: 6) {
                Text(humanBytes(source.bytes))
                    .font(.system(.subheadline, design: .rounded).weight(.semibold))
                    .monospacedDigit()
                Button("清理", action: onClean)
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .tint(source.requiresConfirm ? .red : .accentColor)
            }
        }
        .padding(10)
        .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 10))
    }

    private var riskColor: Color {
        switch source.risk {
        case 1: return .green
        case 2: return .orange
        case 3: return .red
        default: return .gray
        }
    }
}

/// 风险徽标。
struct RiskBadge: View {
    let risk: UInt32
    let label: String
    let color: Color

    var body: some View {
        Text(label)
            .font(.caption2.weight(.semibold))
            .padding(.horizontal, 6)
            .padding(.vertical, 1)
            .background(color.opacity(0.18), in: Capsule())
            .foregroundStyle(color)
    }
}
