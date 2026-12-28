import Foundation
import XCTest
@testable import NexumViewerCore

final class AttentionPayloadFormatterTests: XCTestCase {
    private func format(_ payload: String, question: Bool = false) throws -> AttentionPayloadFormatter {
        let item: [String: Any] = [
            "attention_id": "a", "workspace_id": "w", "session_id": "s",
            "kind": question ? "clarification_question" : "tool_approval",
            "status": "pending", "title": "確認", "options": [], "payload_json": payload,
            "created_at_ms": 1, "blocked_downstream_count": 0
        ]
        return AttentionPayloadFormatter(try JSONDecoder().decode(AttentionItem.self, from: JSONSerialization.data(withJSONObject: item)))
    }

    func testLeadingMarkdownLink() {
        let link = "[確認](https://example.org) を開く"
        XCTAssertEqual(AttentionPayloadFormatter.displayText(" " + link), link)
        for hidden in ["[1,2]", "{broken", "[リンク](未完", "[改\n行](url)", "[空]()"] {
            XCTAssertNil(AttentionPayloadFormatter.displayText(hidden))
        }
    }

    func testStructuredFields() throws {
        let tool = try format(#"{"input":{"command":"git status","file_path":"README.md"},"dangerous":true}"#)
        XCTAssertEqual(tool.command, "git status")
        XCTAssertEqual(tool.path, "README.md")
        XCTAssertTrue(tool.dangerous)
        let sql = try format(#"{"kind":"sql_write_approval","sql":"DELETE FROM tasks","is_dangerous":true}"#)
        XCTAssertEqual(sql.sql, "DELETE FROM tasks")
        XCTAssertTrue(sql.dangerous)
        XCTAssertEqual(try format(#"{"locations":["a",{"path":"b","line":7}]}"#).path, "a\nb:7")
    }

    func testUnknownAndBrokenPayloadsStayHidden() throws {
        for raw in [#"{"unknown":"非表示"}"#, "{broken", "[1,2]", #"{"command":"{\"raw\":true}"}"#] {
            let details = try format(raw)
            XCTAssertNil(details.command)
            XCTAssertNil(details.path)
            XCTAssertNil(details.sql)
            XCTAssertTrue(details.questions.isEmpty)
            XCTAssertNil(AttentionPayloadFormatter.displayText(raw))
        }
    }

    func testSecretQuestionNeverUsesTextForm() throws {
        let form = try format(#"{"question":"確認","is_secret":true}"#, question: true)
        XCTAssertTrue(form.requiresLocalAnswer)
        XCTAssertTrue(form.questions.isEmpty)
        XCTAssertNil(form.response(selected: [:], other: [0: "入力"]))
    }

    func testAcknowledgeOptionLabel() {
        for (label, expected) in [("Acknowledge", "確認済み"), ("", "確認済み"),
                                  ("確認済み", "確認済み"), (" 受領しました ", "受領しました")] {
            let option = AttentionOption(optionID: "acknowledge", label: label, description: nil, tone: .neutral)
            XCTAssertEqual(AttentionPayloadFormatter.optionLabel(option), expected)
        }
        let other = AttentionOption(optionID: "other", label: "Acknowledge", description: nil, tone: .neutral)
        XCTAssertEqual(AttentionPayloadFormatter.optionLabel(other), "Acknowledge")
    }

    func testOptionDecisionRequiresValidAnswer() {
        let options = [AttentionOption(optionID: "red", label: "赤", description: nil, tone: .neutral)]
        let decide = AttentionPayloadFormatter.optionDecision
        XCTAssertNil(decide(nil, options, "", true))
        XCTAssertNil(decide(nil, options, " \n\t", true))
        XCTAssertNil(decide("removed", options, "", false))
        XCTAssertNil(decide(nil, options, "緑", false))
        guard case .selectOption("red") = decide("red", options, "", false) else {
            return XCTFail("自由回答が不可でも有効な選択肢は送信できる")
        }
    }

    func testOptionDecisionPrefersValidSelectionOverFreeText() {
        let options = [AttentionOption(optionID: "red", label: "赤", description: nil, tone: .neutral)]
        for id in [nil, "removed"] {
            guard case .textResponse("緑") = AttentionPayloadFormatter.optionDecision(
                selectedOptionID: id, options: options, freeText: " 緑\n", allowsFreeText: true
            ) else { return XCTFail("有効な選択肢がなければ前後の空白を除いた自由回答を使う") }
        }
        guard case .selectOption("red") = AttentionPayloadFormatter.optionDecision(
            selectedOptionID: "red", options: options, freeText: "緑", allowsFreeText: true
        ) else { return XCTFail("有効な選択肢を優先する") }
    }

    func testQuestionResponsesMatchWeb() throws {
        let form = try format(#"{"questions":[{"question":"色","options":["赤",{"label":"青","description":"**寒色**"}],"is_multi_select":true},{"question":"理由"}]}"#, question: true)
        XCTAssertEqual(form.questions.first?.options, ["赤", "青"])
        XCTAssertEqual(form.questions.first?.optionDescriptions, [1: "**寒色**"])
        XCTAssertTrue(try XCTUnwrap(form.questions.first).multi)
        XCTAssertNil(form.response(selected: [0: [1]], other: [:]))
        XCTAssertEqual(form.response(selected: [0: [1, 0]], other: [1: "好み"]), "1. 色\n回答: 青, 赤\n2. 理由\n回答: 好み")
        let single = try format(#"{"question":{"question":"色","multiSelect":true,"options":["赤","青"]}}"#, question: true)
        XCTAssertEqual(single.response(selected: [0: [1]], other: [0: "緑"]), "青\n緑")
    }
}
