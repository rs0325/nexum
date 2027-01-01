import Foundation
import XCTest
@testable import NexumViewerCore

final class DrawerOpenSwipeTrackerTests: XCTestCase {
    func testSwipeAwayFromLeftEdgeIsRejected() {
        var swipe = DrawerOpenSwipeTracker()
        update(&swipe, startX: 60, width: 80, height: 5)
        XCTAssertTrue(swipe.rejected)
        XCTAssertFalse(swipe.finish(width: 80, height: 5))
    }

    func testRightSwipeFromLeftEdgeOpens() {
        var swipe = DrawerOpenSwipeTracker()
        update(&swipe, width: 80, height: 5)
        XCTAssertTrue(swipe.active)
        XCTAssertTrue(swipe.finish(width: 80, height: 5))
        XCTAssertFalse(swipe.active)
    }

    func testInitialLeftOrVerticalMovementStaysRejectedAfterTurningRight() {
        let movements: [(CGFloat, CGFloat)] = [(-10, 0), (5, 20)]
        for (width, height) in movements {
            var swipe = DrawerOpenSwipeTracker()
            update(&swipe, width: width, height: height)
            update(&swipe, width: 90, height: 5)
            XCTAssertTrue(swipe.rejected)
            XCTAssertFalse(swipe.finish(width: 90, height: 5))
            XCTAssertFalse(swipe.rejected)
        }
    }

    func testSwipeIsRejectedWhenDrawerOrOtherInteractionIsActive() {
        for index in 0..<5 {
            var swipe = DrawerOpenSwipeTracker()
            swipe.update(startX: 16, width: 80, height: 5, drawer: index == 0, inspector: index == 1,
                         group: index == 2, composing: index == 3, inHorizontalScrollRegion: index == 4)
            XCTAssertTrue(swipe.rejected)
            XCTAssertFalse(swipe.finish(width: 80, height: 5))
        }
    }

    func testShortSwipeDoesNotOpenAndResetsTracking() {
        var swipe = DrawerOpenSwipeTracker()
        update(&swipe, width: 40, height: 5)
        XCTAssertTrue(swipe.active)
        XCTAssertFalse(swipe.finish(width: 40, height: 5))
        XCTAssertFalse(swipe.active)
        XCTAssertFalse(swipe.rejected)

        update(&swipe, width: 80, height: 5)
        XCTAssertTrue(swipe.finish(width: 80, height: 5))
    }

    func testFinishRequiresActivationAndAcceptsDifferentAngle() {
        var swipe = DrawerOpenSwipeTracker()
        update(&swipe, startX: 24, width: 20, height: 0)
        XCTAssertFalse(swipe.finish(width: 80, height: 5))

        update(&swipe, startX: 24, width: 40, height: 0)
        XCTAssertTrue(swipe.finish(width: 80, height: 50))
    }

    private func update(_ swipe: inout DrawerOpenSwipeTracker, startX: CGFloat = 16,
                        width: CGFloat, height: CGFloat) {
        swipe.update(startX: startX, width: width, height: height, drawer: false, inspector: false,
                     group: false, composing: false, inHorizontalScrollRegion: false)
    }
}
