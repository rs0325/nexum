import Foundation

public struct DrawerOpenSwipeTracker {
    public private(set) var rejected = false
    public private(set) var active = false
    private var startX: CGFloat?

    public init() {}

    public mutating func update(startX: CGFloat, width: CGFloat, height: CGFloat,
                                drawer: Bool, inspector: Bool, group: Bool, composing: Bool,
                                inHorizontalScrollRegion: Bool) {
        if self.startX == nil {
            self.startX = startX
            rejected = startX > 24 || drawer || inspector || group || composing || inHorizontalScrollRegion
        }
        guard !rejected, !active else { return }
        if width < -6 || (abs(height) > abs(width) && abs(height) > 12) {
            rejected = true
        } else if width > 20, width > abs(height) * 1.8 {
            active = true
        }
    }

    /// 開く条件を判定し、このドラッグの状態を破棄する。
    public mutating func finish(width: CGFloat, height: CGFloat) -> Bool {
        defer { self = .init() }
        return !rejected && active && startX.map { $0 <= 24 } == true &&
            width > 64 && width > abs(height) * 1.4
    }
}
