import Testing
@testable import AgentApp

struct ChatChoiceKeysTests {
    @Test func numberKeysSelectZeroBasedOptions() {
        #expect(ChatChoiceKey.route(character: "1", keyCode: 18, optionCount: 9, typing: false) == .option(0))
        #expect(ChatChoiceKey.route(character: "9", keyCode: 25, optionCount: 9, typing: false) == .option(8))
    }

    @Test func ignoresOutOfRangeNumbers() {
        #expect(ChatChoiceKey.route(character: "3", keyCode: 20, optionCount: 2, typing: false) == nil)
        #expect(ChatChoiceKey.route(character: "0", keyCode: 29, optionCount: 2, typing: false) == nil)
    }

    @Test func textInputsRetainNumberArrowSpaceReturnAndEscape() {
        for (character, code): (String?, UInt16) in [("1", 18), (nil, 125), (" ", 49), (nil, 36), (nil, 53)] {
            #expect(ChatChoiceKey.route(character: character, keyCode: code, optionCount: 2, typing: true) == nil)
        }
    }

    @Test func routesNavigationAndWrapsTheCursor() {
        #expect(ChatChoiceKey.route(character: nil, keyCode: 126, optionCount: 2, typing: false) == .move(-1))
        #expect(ChatChoiceKey.route(character: nil, keyCode: 125, optionCount: 2, typing: false) == .move(1))
        #expect(ChatChoiceKey.route(character: nil, keyCode: 36, optionCount: 2, typing: false) == .submit)
        #expect(ChatChoiceKey.route(character: nil, keyCode: 53, optionCount: 2, typing: false) == .clear)
        var cursor = ChatChoiceCursor()
        cursor.move(-1, count: 2)
        #expect(cursor.index == 1)
        cursor.move(1, count: 2)
        #expect(cursor.index == 0)
        let cleared = cursor.clear()
        #expect(cleared)
        #expect(cursor.index == nil)
    }

    @Test func spaceTogglesTenthOptionBeforeReturnSubmits() throws {
        let options = (1...11).map(String.init)
        var selection = ChatMultipleChoiceSelection()
        var submissions: [Set<String>] = []
        func press(_ key: ChatChoiceKey) -> Bool {
            selection.handle(key, options: options, other: "") { submissions.append($0) }
        }

        let first = try #require(ChatChoiceKey.route(character: "1", keyCode: 18, optionCount: options.count, typing: false))
        let down = try #require(ChatChoiceKey.route(character: nil, keyCode: 125, optionCount: options.count, typing: false))
        let space = try #require(ChatChoiceKey.route(character: " ", keyCode: 49, optionCount: options.count, typing: false))
        let enter = try #require(ChatChoiceKey.route(character: nil, keyCode: 36, optionCount: options.count, typing: false))
        #expect(press(first))
        for _ in 0..<10 {
            #expect(press(down))
        }

        #expect(press(space))
        #expect(selection.selected == ["1", "10"])
        #expect(press(space))
        #expect(selection.selected == ["1"])
        #expect(press(space))
        #expect(submissions.isEmpty)
        #expect(press(enter))
        #expect(submissions == [["1", "10"]])
    }

    @Test func shrinkingOptionsRejectStaleHighlightedAndNumberedIndices() {
        var selection = ChatMultipleChoiceSelection()
        selection.cursor.move(-1, count: 10)
        #expect(selection.cursor.index == 9)
        let options = ["Only option"]
        for key in [ChatChoiceKey.toggleHighlighted, .submit, .option(8)] {
            let handled = selection.handle(key, options: options, other: "") { _ in
                Issue.record("An out-of-bounds option should not submit")
            }
            #expect(!handled)
        }
        #expect(selection.selected.isEmpty)
    }
}
