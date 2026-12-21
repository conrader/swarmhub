import AppKit
import Foundation
import SwarmHubCore

// Platform-agnostic H.264 wire protocol, Annex-B converter, X11 keysym constants,
// and WebSocket client live in `SwarmHubCore/BrowserBoxH264Core.swift`.

// MARK: - macOS NSEvent -> X11 Keysym Mapper

/// Pure, unit-testable mapper from macOS `NSEvent` keycodes, characters, and modifier flags to X11 keysyms.
enum X11KeysymMapper {
    // Modifier keysyms
    static let shiftLeft: UInt32 = X11Keysym.shiftLeft
    static let shiftRight: UInt32 = X11Keysym.shiftRight
    static let controlLeft: UInt32 = X11Keysym.controlLeft
    static let controlRight: UInt32 = X11Keysym.controlRight
    static let capsLock: UInt32 = X11Keysym.capsLock
    static let altLeft: UInt32 = X11Keysym.altLeft
    static let altRight: UInt32 = X11Keysym.altRight
    static let superLeft: UInt32 = X11Keysym.superLeft
    static let superRight: UInt32 = X11Keysym.superRight

    // Common control / navigation keysyms
    static let backSpace: UInt32 = X11Keysym.backSpace
    static let tab: UInt32 = X11Keysym.tab
    static let `return`: UInt32 = X11Keysym.return
    static let escape: UInt32 = X11Keysym.escape
    static let home: UInt32 = X11Keysym.home
    static let left: UInt32 = X11Keysym.left
    static let up: UInt32 = X11Keysym.up
    static let right: UInt32 = X11Keysym.right
    static let down: UInt32 = X11Keysym.down
    static let pageUp: UInt32 = X11Keysym.pageUp
    static let pageDown: UInt32 = X11Keysym.pageDown
    static let end: UInt32 = X11Keysym.end
    static let insert: UInt32 = X11Keysym.insert
    static let kpEnter: UInt32 = X11Keysym.kpEnter
    static let delete: UInt32 = X11Keysym.delete

    static func keysym(for event: NSEvent) -> UInt32? {
        keysym(
            keyCode: event.keyCode,
            characters: event.characters,
            charactersIgnoringModifiers: event.charactersIgnoringModifiers,
            modifierFlags: event.modifierFlags
        )
    }

    static func keysym(
        keyCode: UInt16,
        characters: String?,
        charactersIgnoringModifiers: String?,
        modifierFlags: NSEvent.ModifierFlags
    ) -> UInt32? {
        if let special = specialKeysym(forKeyCode: keyCode) {
            return special
        }

        // Control or Command can turn `characters` into ASCII control codes (\x03 for Ctrl+C).
        // Use `charactersIgnoringModifiers` so X11 receives the actual letter keysym.
        let useUnmodified = modifierFlags.contains(.control) || modifierFlags.contains(.command)
        let primary = useUnmodified ? charactersIgnoringModifiers : characters
        let fallback = useUnmodified ? characters : charactersIgnoringModifiers

        if let primary, let sym = keysym(forCharacters: primary) {
            return sym
        }
        if let fallback, let sym = keysym(forCharacters: fallback) {
            return sym
        }
        return nil
    }

    static func specialKeysym(forKeyCode keyCode: UInt16) -> UInt32? {
        switch keyCode {
        case 0x24: return `return`     // Return
        case 0x4C: return kpEnter      // Keypad Enter
        case 0x30: return tab          // Tab
        case 0x33: return backSpace    // Backspace / Delete
        case 0x75: return delete       // Forward Delete
        case 0x35: return escape       // Escape
        case 0x7B: return left         // Left Arrow
        case 0x7E: return up           // Up Arrow
        case 0x7C: return right        // Right Arrow
        case 0x7D: return down         // Down Arrow
        case 0x73: return home         // Home
        case 0x77: return end          // End
        case 0x74: return pageUp       // Page Up
        case 0x79: return pageDown     // Page Down
        case 0x72: return insert       // Help / Insert
        case 0x7A: return 0xFFBE       // F1
        case 0x78: return 0xFFBF       // F2
        case 0x63: return 0xFFC0       // F3
        case 0x76: return 0xFFC1       // F4
        case 0x60: return 0xFFC2       // F5
        case 0x61: return 0xFFC3       // F6
        case 0x62: return 0xFFC4       // F7
        case 0x64: return 0xFFC5       // F8
        case 0x65: return 0xFFC6       // F9
        case 0x6D: return 0xFFC7       // F10
        case 0x67: return 0xFFC8       // F11
        case 0x6F: return 0xFFC9       // F12
        default: return nil
        }
    }

    static func modifierKeysym(forKeyCode keyCode: UInt16) -> UInt32? {
        switch keyCode {
        case 0x38: return shiftLeft
        case 0x3C: return shiftRight
        case 0x3B: return controlLeft
        case 0x3E: return controlRight
        case 0x3A: return altLeft
        case 0x3D: return altRight
        case 0x37: return superLeft
        case 0x36: return superRight
        case 0x39: return capsLock
        default: return nil
        }
    }

    struct ModifierTransition: Equatable, Sendable {
        let keysym: UInt32
        let down: Bool
    }

    static func modifierTransitions(
        previous: NSEvent.ModifierFlags,
        current: NSEvent.ModifierFlags,
        keyCode: UInt16,
        pressedModifiers: Set<UInt32>? = nil
    ) -> [ModifierTransition] {
        let pairs: [(flag: NSEvent.ModifierFlags, leftCode: UInt16, rightCode: UInt16, leftSym: UInt32, rightSym: UInt32)] = [
            (.shift, 0x38, 0x3C, shiftLeft, shiftRight),
            (.control, 0x3B, 0x3E, controlLeft, controlRight),
            (.option, 0x3A, 0x3D, altLeft, altRight),
            (.command, 0x37, 0x36, superLeft, superRight)
        ]
        var transitions: [ModifierTransition] = []
        for pair in pairs {
            let wasDown = previous.contains(pair.flag)
            let isDown = current.contains(pair.flag)
            if wasDown != isDown {
                if isDown {
                    let sym = (keyCode == pair.rightCode) ? pair.rightSym : pair.leftSym
                    transitions.append(ModifierTransition(keysym: sym, down: true))
                } else if let pressedModifiers {
                    let heldForPair = [pair.leftSym, pair.rightSym].filter { pressedModifiers.contains($0) }
                    if !heldForPair.isEmpty {
                        for sym in heldForPair {
                            transitions.append(ModifierTransition(keysym: sym, down: false))
                        }
                    } else {
                        let sym = (keyCode == pair.rightCode) ? pair.rightSym : pair.leftSym
                        transitions.append(ModifierTransition(keysym: sym, down: false))
                    }
                } else {
                    let sym = (keyCode == pair.rightCode) ? pair.rightSym : pair.leftSym
                    transitions.append(ModifierTransition(keysym: sym, down: false))
                }
            }
        }
        return transitions
    }

    static func ctrlShortcutKeysym(forLetter letter: String) -> UInt32? {
        X11Keysym.ctrlShortcutKeysym(forLetter: letter)
    }

    static func keysym(forCharacters text: String) -> UInt32? {
        X11Keysym.keysym(forCharacters: text)
    }

    static func keysym(forScalar scalar: Unicode.Scalar) -> UInt32? {
        X11Keysym.keysym(forScalar: scalar)
    }
}
