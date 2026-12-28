# BotAvatarsKit — vendored copy

- Upstream: https://github.com/Jakubantalik/Libraries.dev (`packages/bot-avatars/ports/ios/BotAvatarsKit`)
- Pin: `a27566557b4def79bcdcedc71858c0fb28020b6d` (main, 2026-10-13). Upstream has no tags and does not build on macOS
  unpatched, so this is a pinned copy, not a SwiftPM dependency.
- Licence: MIT, Jakub Antalik (`LICENSE` beside this file, `packages/bot-avatars/LICENSE` at the pin; repeated in the
  repo's `THIRD-PARTY-NOTICES.md`). No Pro or Studio content is used.
- Built as its own target in Swift 5 language mode (`Package.swift`; `scripts/build.sh` compiles it as a separate
  module on the swiftc path). Torvli itself stays Swift 6. SwarmHub for iPhone uses it through the small
  `Vendor/BotAvatarsKit/Package.swift` (a local package of `Apps/iOS/SwarmHub.xcodeproj`), also in Swift 5 mode.

## Blob SHAs at the pin (`git hash-object`)

| File | Upstream blob | Here |
|------|---------------|------|
| `LICENSE` | `0e9405a2ee75ce720c665c04568fedda3c07906a` | unchanged |
| `BotAvatar.swift` | `c8f70c4fb2d8b2571dcb0736002acc200f69436a` | patched (d), (g), (h), (i), (j), (k), (l) |
| `BotAvatarClock.swift` | `45efd1c37d2f33f78f7fd462cf6af460e2d256f8` | patched (a), (c), (e), (h), (i) |
| `BotAvatarColor.swift` | `864d02443302953928da395c4e578c81b790e3d9` | patched (b) |
| `BotAvatarDraw.swift` | `91feb934bf84e67cc0cc59781916b6826dce3bc6` | patched (f), (h), (j) |
| `BotAvatarEngine.swift` | `2c36ab42cceee37a81c8ea3391486b496369858a` | unchanged |
| `BotAvatarPlastic.swift` | `8816c12be75ee87aa14cc57fc3a5ce3106e34a5b` | patched (h), (j) |
| `BotAvatarShapes.swift` | `bd02cd6f8eb6d100d6b63de241b80f8ad3f86930` | unchanged |
| `BotAvatarStage.swift` | `522f2b093104ea666634e015c696728e853442bc` | patched (g), (h) |
| `BotAvatarTypes.swift` | `475875a4a63fffedc3e6ae12d9b4996b304c0e55` | unchanged |

## Patches (each marked `// TORVLI:`)

- (a) `BotAvatarClock.swift`: `CADisplayLink(target:selector:)` is iOS-only. It stays under `#if canImport(UIKit)`;
  on macOS the clock takes `(NSScreen.main ?? NSScreen.screens.first)?.displayLink(target:selector:)` (macOS 14) with
  `preferredFrameRateRange` 24–60, preferred 30, and does not start when there is no screen. `AppKit` is imported for it.
- (b) `BotAvatarColor.swift`: `BotColor.init(_ color: Color)` used `UIColor`; the AppKit variant resolves
  `NSColor(color).usingColorSpace(.sRGB)`.
- (c) `BotAvatarClock.swift`: `public var isRunning: Bool { link != nil }`.
- (d) `BotAvatar.swift` and the added `BotAvatarGaze.swift`: an optional `gaze` aims the existing pointer-following rig
  at the conversation without a mouse. A changed nonzero `reaction` signal calls the existing `sim.poke()` tap gesture.
  An optional `gazeTarget` is asked on each frame and comes before `gaze`, so that the eyes can follow something
  that moves without a view update. Reduce Motion uses the same gaze's rest pose. The live renderer draws `sim.pose` directly; the engine, motion curves,
  state transitions and renderer are unchanged. Omitting the new props retains upstream behaviour.
- (e) `BotAvatarClock.swift`: on iOS the `CADisplayLink` caps `preferredFrameRateRange` to 20–30 Hz (preferred 30), so
  120 Hz ProMotion iPhones do not promote 40pt list avatars to 60 Hz during scrolling or UI animations.
- (f) `BotAvatarDraw.swift`: compact `.flat` slice path for small avatars (`box <= 56`, covering 40pt iPhone and Mac
  sidebar marks): reduces the slice stack from 17 slices / 12 fills (24 with parts) to 5 slices / 4 fills (8 with parts:
  one 2-slice shadow-back union, mid band, lit edge, and front cap) while keeping full 17-slice fidelity for `box > 56`
  and `.plastic`/`.crisp`/`.smooth`. Also quantizes `eyePaths` at `* 16` (instead of `* 50`) and raises both `eyePaths`
  and `mouthPaths` cache caps from 256 to 2048 (`removeAll(keepingCapacity: true)`) to avoid thrashing when multiple
  bots animate simultaneously.
- (g) `BotAvatar.swift` and `BotAvatarStage.swift`: attach `.background(GeometryReader { ... })` only when
  `stage != nil || (props.interactive && props.gaze == nil)`, attach `.contentShape` / `.onTapGesture` /
  `.simultaneousGesture(DragGesture(...))` only when `props.interactive` is true (avoiding per-row scroll geometry
  updates and gesture arbitration on List rows), and enable `rendersAsynchronously: true` on `BotAvatarCanvas` and
  `StageCanvas`.
- (h) `BotAvatarDraw.swift`, `BotAvatarPlastic.swift`, `BotAvatar.swift`, `BotAvatarStage.swift`, and
  `BotAvatarClock.swift`: `NSLock` synchronization for global caches (`paletteCache`, `Palette` crisp gradients,
  `whirlInkCache`, `eyePaths`, `mouthPaths`, `powLuts`), per-avatar `BotAvatarRenderState` and `BotAvatarModel` draw
  snapshots, `BotAvatarStageModel.members`, and `BotAvatarClock.stats` so asynchronous `Canvas` rasterization is
  thread-safe alongside main-thread ticks and concurrent canvases.
- (i) `BotAvatar.swift` and `BotAvatarClock.swift`: on macOS, isolate animated `BotAvatarCanvas` instances inside a
  sizing-neutral `NSHostingView` (`BotAvatarCanvasHost`, `sizingOptions = []`, `rendersAsynchronously: false`) so 24 Hz
  clock ticks do not invalidate enclosing SwiftUI scroll/split-view layouts or stall RenderBox surface allocations on
  the main thread (while still/paused avatars render directly without reading the clock), cap the macOS display link
  to 15–30 Hz (preferred 24), and add `subscriberCount` / `advanceFrameForTesting` for deterministic testing.

- (j) `BotAvatar.swift`, `BotAvatarDraw.swift`, `BotAvatarPlastic.swift`, and added `BotAvatarCGCanvas.swift`: on macOS,
  replace `BotAvatarCanvasHost`'s child `NSHostingView` with a pure AppKit `NSView` rendering directly via
  `CGContext` (`draw(_:)`), driven by `needsDisplay = true` only when visible (`window.isVisible && !visibleRect.isEmpty`)
  so 24 Hz clock ticks trigger zero `NSHostingView.layout()` / `NSWindow._layoutViewTree` passes.
- (k) `BotAvatar.swift`: the AppKit view of (j) keeps its last picture until the next draw, and an avatar that has left
  asks for none. The view now hides when its avatar disappears or is dismantled, and shows again, with its clock, when
  the avatar appears again. A SwiftUI list that still holds the view of a row that left therefore shows no face there.
- (l) `BotAvatar.swift`: `onDisappear` of (k) comes only when a removal's transition has ended. The environment value
  `botAvatarLeaves`, set by the app's transition, hides the AppKit view when the removal begins. A model also knows the
  one view that draws it, so that a view dismantled late cannot take the callbacks of the view that followed it.

No other patches were needed beyond (a)–(l) above ((a)–(j) verified with `swift build` and Xcode iOS builds).

To re-check: `git hash-object Vendor/BotAvatarsKit/Sources/BotAvatarsKit/*.swift Vendor/BotAvatarsKit/LICENSE`.
