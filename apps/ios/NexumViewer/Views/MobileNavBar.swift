import SwiftUI

enum WorkbenchPage {
    case dock, inbox
}

struct TopBar<Actions: View>: View {
    let title: String
    var subtitle: String?
    let openDrawer: () -> Void
    var onTitleTap: (() -> Void)? = nil
    @ViewBuilder let actions: () -> Actions

    private var titleLabel: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 4) {
                Text(title).font(.subheadline.bold())
                if onTitleTap != nil {
                    Image(systemName: "chevron.down")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(AppTheme.textMuted)
                        .accessibilityHidden(true)
                }
            }
            if let subtitle { Text(subtitle).font(.caption2).foregroundStyle(AppTheme.textMuted) }
        }
        .lineLimit(1)
    }

    var body: some View {
        HStack(spacing: 10) {
            Button("ワークスペース", systemImage: "sidebar.left", action: openDrawer)
                .frame(width: 36, height: 40)
            if let onTitleTap {
                Button(action: onTitleTap) { titleLabel }
                    .buttonStyle(.plain)
                    .accessibilityHint("セッションメニューを開く")
            } else {
                titleLabel
            }
            Spacer(minLength: 0)
            actions()
        }
        .labelStyle(.iconOnly)
        .padding(.horizontal, 10)
        .frame(height: 40)
        .background(AppTheme.surface)
        .overlay(alignment: .bottom) { AppTheme.border.frame(height: 1) }
        .contentShape(Rectangle())
        .onTapGesture { KeyboardDismiss.close() }
    }
}

struct MobileNavBar: View {
    let canEdit: Bool
    let count: Int
    @Binding var page: WorkbenchPage
    let openDrawer: () -> Void
    let openGroup: () -> Void

    var body: some View {
        HStack(spacing: 0) {
            if canEdit {
                item("Inbox", "tray", selected: page == .inbox, badge: count) { page = .inbox }
            }
            item("チャット", "bubble.left.and.bubble.right", selected: page == .dock) { page = .dock }
            item("ワークスペース", "folder", action: openDrawer)
            item("グループ", "person.2", action: openGroup)
        }
        .frame(height: 56)
        .background(AppTheme.surface)
        .overlay(alignment: .top) { AppTheme.border.frame(height: 1) }
    }

    private func item(_ title: String, _ symbol: String, selected: Bool = false, badge: Int = 0,
                      action: @escaping () -> Void) -> some View {
        Button(action: action) {
            VStack(spacing: 4) {
                Image(systemName: symbol)
                    .overlay(alignment: .topTrailing) {
                        if badge > 0 {
                            Text("\(badge)").font(.caption2.bold()).fixedSize()
                                .padding(.horizontal, 4).foregroundStyle(.black)
                                .background(AppTheme.attention, in: Capsule()).offset(x: 12, y: -5)
                        }
                    }
                Text(title).font(.caption2).lineLimit(1).minimumScaleFactor(0.8)
            }
            .foregroundStyle(selected ? AppTheme.accent : AppTheme.textMuted)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .contentShape(Rectangle())
        }
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}
