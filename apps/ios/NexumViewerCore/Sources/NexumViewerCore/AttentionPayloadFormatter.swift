import Foundation

public struct AttentionPayloadFormatter {
    public struct Question {
        public let text: String
        public let options: [String]
        public let optionDescriptions: [Int: String]
        public let multi: Bool
    }

    public let command: String?
    public let path: String?
    public let sql: String?
    public let dangerous: Bool
    public let requiresLocalAnswer: Bool
    public let questions: [Question]

    struct DraftChoices: Equatable {
        let optionIDs: Set<String>
        let questions: [QuestionChoiceSignature]
    }

    public func usesQuestionFields(_ item: AttentionItem) -> Bool {
        item.kind == .clarificationQuestion &&
            (questions.count > 1 || questions.first?.multi == true || item.options.isEmpty)
    }

    func draftChoices(_ item: AttentionItem) -> DraftChoices? {
        guard item.status == .pending, item.kind != .secretInput, !requiresLocalAnswer else { return nil }
        if usesQuestionFields(item) {
            return DraftChoices(optionIDs: [], questions: questions.map {
                QuestionChoiceSignature(prompt: $0.text, options: $0.options)
            })
        }
        let signatures = if item.kind == .clarificationQuestion || item.kind == .agentTask {
            [QuestionChoiceSignature(prompt: questions.first?.text ?? item.title,
                                     options: item.options.compactMap(Self.optionLabel))]
        } else {
            [QuestionChoiceSignature]()
        }
        return DraftChoices(optionIDs: Set(item.options.map(\.optionID)), questions: signatures)
    }

    public static func displayText(_ value: String?) -> String? {
        guard let text = value?.trimmingCharacters(in: .whitespacesAndNewlines),
              !text.isEmpty, !text.hasPrefix("{"),
              !text.hasPrefix("[") || text.prefixMatch(of: /^\[[^\]\n]+\]\([^)\n]+\)/) != nil else { return nil }
        return text
    }

    /// 確認操作の既定ラベルを日本語に統一し、独自の表示文言は維持する。
    public static func optionLabel(_ option: AttentionOption) -> String? {
        let label = displayText(option.label)
        if option.optionID == "acknowledge", label == nil || label == "Acknowledge" || label == "確認済み" {
            return "確認済み"
        }
        return label
    }

    /// 現在も有効な選択肢を優先し、許可された自由回答も空なら nil を返す。
    public static func optionDecision(selectedOptionID: String?, options: [AttentionOption],
                                      freeText: String, allowsFreeText: Bool) -> AttentionDecision? {
        if let selectedOptionID, options.contains(where: { $0.optionID == selectedOptionID }) {
            return .selectOption(selectedOptionID)
        }
        guard allowsFreeText else { return nil }
        let trimmed = freeText.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : .textResponse(trimmed)
    }

    public init(_ item: AttentionItem) {
        typealias Object = [String: Any]
        let data = Data((item.payloadJSON ?? "").utf8)
        let root = (try? JSONSerialization.jsonObject(with: data)) as? Object ?? [:]
        let args = (root["input"] ?? root["arguments"] ?? root["rawInput"]) as? Object ?? [:]
        func text(_ value: Any?) -> String? { Self.displayText(value as? String) }
        command = text(root["command"]) ?? text(args["command"]) ?? text(args["cmd"])
        let paths = (root["locations"] as? [Any] ?? []).compactMap { location -> String? in
            guard let field = location as? Object, let path = text(field["path"]) else { return text(location) }
            return path + ((field["line"] as? Int).map { ":\($0)" } ?? "")
        }
        path = text(root["grant_root"]) ?? text(args["file_path"]) ?? text(args["path"])
            ?? text(root["path"]) ?? text(paths.joined(separator: "\n"))
        sql = text(root["sql"])
        dangerous = root["is_dangerous"] as? Bool == true || root["dangerous"] as? Bool == true

        let nested = root["question"] as? Object
        let raw = root["questions"] as? [Object] ?? [nested ?? root]
        // clarification_question にはデーモンが SecretResponse を受け付けない。
        requiresLocalAnswer = item.kind == .clarificationQuestion && ([root] + raw).contains {
            $0["is_secret"] as? Bool == true || $0["isSecret"] as? Bool == true
        }
        guard item.kind == .clarificationQuestion, !requiresLocalAnswer else { questions = []; return }
        questions = raw.compactMap { field in
            guard let prompt = text(field["question"]) ?? (raw.count == 1 ? text(item.title) : nil) else { return nil }
            var options: [String] = []
            var descriptions: [Int: String] = [:]
            func append(_ label: Any?, _ description: Any?) {
                guard let label = text(label) else { return }
                descriptions[options.count] = text(description)
                options.append(label)
            }
            for value in field["options"] as? [Any] ?? [] {
                let option = value as? Object
                append(option?["label"] ?? value, option?["description"])
            }
            if raw.count == 1 && options.isEmpty {
                for option in item.options { append(option.label, option.description) }
            }
            return Question(text: prompt, options: options, optionDescriptions: descriptions,
                            multi: field["is_multi_select"] as? Bool == true || field["multiSelect"] as? Bool == true
                                || root["is_multi_select"] as? Bool == true)
        }
    }

    /// Web 版と同じ順序・区切りで TextResponse を組み立てる。
    public func response(selected: [Int: [Int]], other: [Int: String]) -> String? {
        var lines: [String] = []
        for (i, question) in questions.enumerated() {
            let indices = selected[i] ?? []
            guard indices.allSatisfy(question.options.indices.contains) else { return nil }
            var values = indices.map {
                question.options[$0].replacingOccurrences(of: #"[\r\n]+"#, with: " ", options: .regularExpression)
            }
            if let text = other[i]?.trimmingCharacters(in: .whitespacesAndNewlines), !text.isEmpty { values.append(text) }
            guard !values.isEmpty else { return nil }
            if questions.count == 1 { return values.joined(separator: "\n") }
            lines.append("\(i + 1). \(question.text)\n回答: \(values.joined(separator: ", "))")
        }
        return lines.isEmpty ? nil : lines.joined(separator: "\n")
    }
}

public struct SecretDraft {
    public var value = ""
    public init() {}

    /// 送信処理へ渡す時点で入力欄から取り除く。
    public mutating func take() -> AttentionDecision {
        defer { value = "" }
        return .secretResponse(value)
    }
}
