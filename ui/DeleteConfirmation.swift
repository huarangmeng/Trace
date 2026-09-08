import SwiftUI

// MenuBarExtra 的确认操作留在同一窗口内，避免系统弹窗关闭时收起整个面板。
// 此处只转发明确选择；风险判定与实际删除仍由 Rust 执行。
extension View {
    func deletionConfirmation(
        _ title: String,
        isPresented: Binding<Bool>,
        message: String,
        onChoose: @escaping (DeleteMode) -> Void
    ) -> some View {
        self
            .disabled(isPresented.wrappedValue)
            .accessibilityHidden(isPresented.wrappedValue)
            .overlay {
                if isPresented.wrappedValue {
                    ZStack {
                        Color.black.opacity(0.25)
                            .ignoresSafeArea()
                            .contentShape(Rectangle())
                            .onTapGesture { }
                        VStack(alignment: .leading, spacing: 14) {
                            Text(title).font(.headline)
                            ScrollView {
                                Text(message)
                                    .font(.callout)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                            .frame(maxHeight: 220)
                            Button(DeleteMode.trash.actionTitle) {
                                onChoose(.trash)
                                isPresented.wrappedValue = false
                            }
                            .buttonStyle(.bordered)
                            Button(DeleteMode.permanent.actionTitle, role: .destructive) {
                                onChoose(.permanent)
                                isPresented.wrappedValue = false
                            }
                            .buttonStyle(.borderedProminent)
                            .tint(.red)
                            Button("取消", role: .cancel) { isPresented.wrappedValue = false }
                                .keyboardShortcut(.cancelAction)
                                .buttonStyle(.bordered)
                        }
                        .controlSize(.large)
                        .padding(20)
                        .frame(width: 320)
                        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 16))
                        .shadow(radius: 16, y: 6)
                        .accessibilityAddTraits(.isModal)
                    }
                }
            }
    }
}
