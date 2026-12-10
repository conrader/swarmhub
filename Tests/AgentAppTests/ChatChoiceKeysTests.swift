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

    @Test func textInputsRetainNumberArrowReturnAndEscape() {
        for (character, code): (String?, UInt16) in [("1", 18), (nil, 125), (nil, 36), (nil, 53)] {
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
}
