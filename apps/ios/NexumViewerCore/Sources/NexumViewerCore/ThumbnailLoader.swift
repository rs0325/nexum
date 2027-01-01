import Foundation

public actor ThumbnailLoadCoordinator<Image: Sendable> {
    public struct Key: Hashable, Sendable {
        public let peerID: String
        public let workspaceID: String
        public let sessionID: String?
        public let path: String

        public init(peerID: String, workspaceID: String, sessionID: String?, path: String) {
            self.peerID = peerID
            self.workspaceID = workspaceID
            self.sessionID = sessionID
            self.path = path
        }
    }

    private struct Job {
        let operation: @Sendable () async throws -> Image
        var waiters: [UUID: CheckedContinuation<Image, Error>] = [:]
        var task: Task<Void, Never>?
    }

    private var jobs: [Key: Job] = [:]
    private var queue: [Key] = []
    private var running: Set<Key> = []

    public init() {}

    /// 同じキーの取得を共有し、最大 3 件を実行する。結果は保持しない。
    /// 呼び出し元のキャンセルはその待機だけを解除し、最後の待機者が離れた場合に取得も止める。
    public func load(_ key: Key, operation: @escaping @Sendable () async throws -> Image) async throws -> Image {
        let id = UUID()
        let image: Image = try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation(isolation: self) { continuation in
                guard !Task.isCancelled else {
                    continuation.resume(throwing: CancellationError())
                    return
                }
                if jobs[key] == nil {
                    jobs[key] = Job(operation: operation)
                    queue.append(key)
                }
                jobs[key]?.waiters[id] = continuation
                startNext()
            }
        } onCancel: {
            Task { await self.cancel(key, id: id) }
        }
        try Task.checkCancellation()
        return image
    }

    var waitingRequestCount: Int { jobs.values.reduce(0) { $0 + $1.waiters.count } }

    private func startNext() {
        while running.count < 3, let index = queue.firstIndex(where: { !running.contains($0) }) {
            let key = queue.remove(at: index)
            guard let operation = jobs[key]?.operation else { continue }
            running.insert(key)
            jobs[key]?.task = Task {
                let result: Result<Image, Error>
                do {
                    try Task.checkCancellation()
                    result = .success(try await operation())
                } catch {
                    result = .failure(error)
                }
                finish(key, result: result)
            }
        }
    }

    private func finish(_ key: Key, result: Result<Image, Error>) {
        running.remove(key)
        // キャンセルした取得の後に同じキーが再登録されても、古い結果を渡さない。
        if jobs[key]?.task != nil, let job = jobs.removeValue(forKey: key) {
            for waiter in job.waiters.values { waiter.resume(with: result) }
        }
        startNext()
    }

    private func cancel(_ key: Key, id: UUID) {
        guard let waiter = jobs[key]?.waiters.removeValue(forKey: id) else { return }
        if jobs[key]?.waiters.isEmpty == true, let job = jobs.removeValue(forKey: key) {
            if let task = job.task {
                task.cancel()
            } else {
                queue.removeAll { $0 == key }
            }
        }
        waiter.resume(throwing: CancellationError())
    }
}
