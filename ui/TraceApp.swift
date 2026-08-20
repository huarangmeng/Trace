import SwiftUI

// Trace：macOS 菜单栏 App
// 常驻顶部状态栏，点击图标弹出面板，无 Dock 图标、无主窗口（见 project.yml LSUIElement）。
//
// UI 层零业务逻辑（AGENTS.md §5）：所有分析/清理在 Rust core，SwiftUI 只渲染 + 转发。
@main
struct TraceApp: App {
    var body: some Scene {
        MenuBarExtra {
            PanelView()
        } label: {
            // 状态栏图标。用 SF Symbol，随系统深浅色自适应。
            Image(systemName: "gauge.with.dots.needle.33percent")
        }
        .menuBarExtraStyle(.window) // .window 允许放任意 SwiftUI 视图（非菜单项）
    }
}
