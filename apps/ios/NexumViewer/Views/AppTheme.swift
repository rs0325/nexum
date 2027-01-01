import SwiftUI
import NexumViewerCore

enum KeyboardDismiss {
    @MainActor static func close() {
        UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
    }
}

enum AppTheme {
    private static func color(_ dark: Int, _ light: Int, darkAlpha: CGFloat = 1, lightAlpha: CGFloat = 1) -> Color {
        Color(uiColor: UIColor { traits in
            let rgb = traits.userInterfaceStyle == .light ? light : dark
            return UIColor(red: CGFloat(rgb >> 16) / 255, green: CGFloat(rgb >> 8 & 255) / 255,
                           blue: CGFloat(rgb & 255) / 255, alpha: traits.userInterfaceStyle == .light ? lightAlpha : darkAlpha)
        })
    }

    static let bg = color(0x09090B, 0xF4F4F5)
    static let surface = color(0x111113, 0xFFFFFF)
    static let surfaceElevated = color(0x18181B, 0xFAFAFA)
    static let surfaceHover = color(0x222226, 0xE4E4E7)
    static let surfaceSelected = color(0x27272A, 0xE4E4E7)
    static let text = color(0xFAFAFA, 0x09090B)
    static let textMuted = color(0xA1A1AA, 0x71717A)
    static let textInverse = color(0x09090B, 0xFAFAFA)
    static let border = color(0x27272A, 0xE4E4E7)
    static let borderStrong = color(0x3F3F46, 0xD4D4D8)
    static let accent = color(0xFAFAFA, 0x18181B)
    static let accentHover = color(0xE4E4E7, 0x27272A)
    static let accentSoft = accent.opacity(0.08)
    static let userCardBg = color(0x242425, 0xEDEDED)
    static let userCardBorder = color(0x717173, 0x9D9DA0)

    static let link = color(0x60A5FA, 0x2563EB)
    static let running = color(0x3B82F6, 0x2563EB)
    static let done = color(0x22C55E, 0x16A34A)
    static let attention = color(0xF59E0B, 0xD97706)
    static let leaseWait = color(0xA855F7, 0x7C3AED)
    static let error = color(0xEF4444, 0xDC2626)

    static let diffAddSign = color(0x4ADE80, 0x15803D)
    static let diffDelSign = color(0xF87171, 0xB91C1C)
    static let diffAddBg = color(0x22C55E, 0x16A34A, darkAlpha: 0.16, lightAlpha: 0.14)
    static let diffDelBg = color(0xEF4444, 0xDC2626, darkAlpha: 0.16, lightAlpha: 0.13)
    static let diffAddBorder = color(0x22C55E, 0x16A34A, darkAlpha: 0.45, lightAlpha: 0.42)
    static let diffDelBorder = color(0xEF4444, 0xDC2626, darkAlpha: 0.45, lightAlpha: 0.42)
    static let diffAddGutter = color(0x22C55E, 0x16A34A, darkAlpha: 0.24, lightAlpha: 0.22)
    static let diffDelGutter = color(0xEF4444, 0xDC2626, darkAlpha: 0.24, lightAlpha: 0.20)

    static func file(_ kind: FileKind?) -> Color {
        switch kind {
        case .directory: color(0x7DD3FC, 0x075985)
        case .rust: color(0xFB923C, 0x9A3412)
        case .typescript: color(0x60A5FA, 0x1D4ED8)
        case .javascript: color(0xFACC15, 0x854D0E)
        case .python: color(0x4ADE80, 0x166534)
        case .style: color(0xC084FC, 0x7E22CE)
        case .markup: color(0xFB7F91, 0xB4123A)
        case .script: color(0x2DD4BF, 0x115E59)
        case .config: color(0x93C5FD, 0x155E75)
        case .doc: color(0x86EFAC, 0x065F46)
        case .image: color(0xF472B6, 0xA21A6A)
        case nil: text
        }
    }

    enum Syntax {
        static let keyword = color(0xC4B5FD, 0x6D28D9)
        static let string = color(0xA7D7A0, 0x2F6B2A)
        static let comment = color(0x71717A, 0x71717A)
        static let function = color(0x93C5FD, 0x1D4ED8)
        static let number = color(0xFCBF80, 0xB45309)
        static let type = color(0x7DD3C0, 0x0F766E)
        static let op = color(0xD4D4D8, 0x3F3F46)
        static let punctuation = color(0xA1A1AA, 0x52525B)
        static let variable = color(0xF0ABC0, 0xBE185D)
        static let property = color(0xE4C48C, 0x8A5A00)
        static let tag = color(0xF29A9A, 0xB91C1C)
    }

    static func monogram(_ name: String) -> String {
        let words = name.split { $0.isWhitespace || "-_./\\".contains($0) }
        if words.count >= 2 { return (words[0].prefix(1) + words[1].prefix(1)).uppercased() }
        return words.first?.prefix(2).uppercased() ?? ""
    }

    static func workspaceColor(_ id: String) -> Color {
        let palette = [0x6366F1, 0x0EA5E9, 0x10B981, 0xF59E0B, 0xEF4444, 0xEC4899, 0x8B5CF6, 0x14B8A6]
        let hash = id.unicodeScalars.reduce(0) { ($0 * 31 + Int($1.utf16.first!)) % palette.count }
        return color(palette[hash], palette[hash])
    }
}

struct SessionStatusBadge: View {
    let status: String
    var blocking = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var tone: SessionTone { SessionTone(status: status, blocking: blocking) }

    private var color: Color {
        switch tone {
        case .running: AppTheme.running
        case .idle: AppTheme.done
        case .attention: AppTheme.attention
        case .leaseWait: AppTheme.leaseWait
        case .error: AppTheme.error
        case .stopped: AppTheme.textMuted
        }
    }

    var body: some View {
        let label = tone == .attention ? "要対応" : status.capitalized
        HStack(spacing: 5) {
            if tone == .running && !reduceMotion {
                Circle().frame(width: 7, height: 7)
                    .phaseAnimator([false, true]) { dot, dim in dot.opacity(dim ? 0.3 : 1) }
            } else {
                Circle().frame(width: 7, height: 7)
            }
            Text(label).font(.caption2.weight(.medium))
        }
        .foregroundStyle(color)
        .padding(.horizontal, 7)
        .padding(.vertical, 3)
        .background(color.opacity(0.12), in: Capsule())
    }
}
