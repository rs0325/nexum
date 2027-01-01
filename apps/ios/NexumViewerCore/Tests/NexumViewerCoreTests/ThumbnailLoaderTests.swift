import XCTest
@testable import NexumViewerCore

final class ThumbnailLoaderTests: XCTestCase {
    private typealias Loader = ThumbnailLoadCoordinator<Int>

    func testConcurrentRequestsForSameKeyShareOneLoad() async throws {
        let loader = Loader()
        let gate = LoadGate()
        let requests = (0..<3).map { _ in request(0, loader: loader, gate: gate) }

        let registered = await waitForRequests(3, loader: loader)
        XCTAssertTrue(registered)
        await gate.open()
        for request in requests {
            let result = try await request.value
            XCTAssertEqual(result, 0)
        }
        let started = await gate.started
        XCTAssertEqual(started, [0])
    }

    func testSixDifferentKeysRunAtMostThreeLoadsAtOnce() async throws {
        let loader = Loader()
        let gate = LoadGate()
        let requests = (0..<6).map { request($0, loader: loader, gate: gate) }

        let registered = await waitForRequests(6, loader: loader)
        let threeStarted = await waitUntil { await gate.started.count >= 3 }
        XCTAssertTrue(registered)
        XCTAssertTrue(threeStarted)
        let beforeRelease = await gate.started
        XCTAssertEqual(beforeRelease.count, 3)

        await gate.open()
        for (index, request) in requests.enumerated() {
            let result = try await request.value
            XCTAssertEqual(result, index)
        }
        let peak = await gate.peak
        XCTAssertEqual(peak, 3)
    }

    func testCancellingQueuedRequestReleasesItWithoutStartingItsLoad() async throws {
        let loader = Loader()
        let gate = LoadGate()
        let running = (0..<3).map { request($0, loader: loader, gate: gate) }
        let threeStarted = await waitUntil { await gate.started.count >= 3 }
        XCTAssertTrue(threeStarted)

        let cancelled = request(3, loader: loader, gate: gate)
        let next = request(4, loader: loader, gate: gate)
        let registered = await waitForRequests(5, loader: loader)
        XCTAssertTrue(registered)
        cancelled.cancel()
        let released = await waitForRequests(4, loader: loader)
        XCTAssertTrue(released)
        await gate.open()

        do {
            _ = try await cancelled.value
            XCTFail("取り消した要求が成功しました")
        } catch is CancellationError {}
        for request in running { _ = try await request.value }
        let result = try await next.value
        XCTAssertEqual(result, 4)
        let started = await gate.started
        XCTAssertEqual(Set(started), Set([0, 1, 2, 4]))
    }

    func testCancellingOneWaiterKeepsSharedLoadAlive() async throws {
        let loader = Loader()
        let gate = LoadGate()
        let cancelled = request(0, loader: loader, gate: gate)
        let remaining = request(0, loader: loader, gate: gate)
        let registered = await waitForRequests(2, loader: loader)
        XCTAssertTrue(registered)

        cancelled.cancel()
        let released = await waitForRequests(1, loader: loader)
        XCTAssertTrue(released)
        await gate.open()
        do {
            _ = try await cancelled.value
            XCTFail("取り消した要求が成功しました")
        } catch is CancellationError {}
        let result = try await remaining.value
        XCTAssertEqual(result, 0)
        let started = await gate.started
        XCTAssertEqual(started, [0])
    }

    func testCancellingLastWaiterCancelsLoadAndAllowsSameKeyToRetry() async throws {
        let loader = Loader()
        let gate = LoadGate()
        let cancelled = request(0, loader: loader, gate: gate)
        let started = await waitUntil { await gate.started == [0] }
        XCTAssertTrue(started)

        cancelled.cancel()
        let released = await waitForRequests(0, loader: loader)
        XCTAssertTrue(released)
        let next = request(0, loader: loader, gate: gate)
        let registered = await waitForRequests(1, loader: loader)
        XCTAssertTrue(registered)
        await gate.open()

        do {
            _ = try await cancelled.value
            XCTFail("取り消した要求が成功しました")
        } catch is CancellationError {}
        let result = try await next.value
        XCTAssertEqual(result, 0)
        let cancelledLoads = await gate.cancelled
        let peak = await gate.peak
        XCTAssertEqual(cancelledLoads, 1)
        XCTAssertEqual(peak, 1)
    }

    func testLoadCanBeRetriedAfterFailure() async throws {
        enum LoadError: Error { case failed }
        let loader = Loader()
        let key = Loader.Key(peerID: "peer", workspaceID: "workspace", sessionID: nil, path: "image.png")

        do {
            _ = try await loader.load(key) { throw LoadError.failed }
            XCTFail("取得エラーが返りませんでした")
        } catch LoadError.failed {}

        let result = try await loader.load(key) { 42 }
        XCTAssertEqual(result, 42)
    }

    private func request(_ index: Int, loader: Loader, gate: LoadGate) -> Task<Int, Error> {
        let key = Loader.Key(peerID: "peer", workspaceID: "workspace", sessionID: "session",
                             path: "image-\(index).png")
        return Task { try await loader.load(key) { try await gate.load(index) } }
    }

    private func waitForRequests(_ count: Int, loader: Loader) async -> Bool {
        await waitUntil { await loader.waitingRequestCount == count }
    }

    private func waitUntil(_ condition: () async -> Bool) async -> Bool {
        let clock = ContinuousClock()
        let deadline = clock.now + .seconds(3)
        while clock.now < deadline {
            if await condition() { return true }
            try? await Task.sleep(for: .milliseconds(1))
        }
        return false
    }
}

private actor LoadGate {
    private(set) var started: [Int] = []
    private(set) var peak = 0
    private(set) var cancelled = 0
    private var running = 0
    private var isOpen = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    func load(_ index: Int) async throws -> Int {
        started.append(index)
        running += 1
        peak = max(peak, running)
        defer { running -= 1 }

        if !isOpen {
            await withCheckedContinuation(isolation: self) { waiters.append($0) }
        }
        if Task.isCancelled {
            cancelled += 1
            throw CancellationError()
        }
        return index
    }

    func open() {
        isOpen = true
        for waiter in waiters { waiter.resume() }
        waiters.removeAll()
    }
}
