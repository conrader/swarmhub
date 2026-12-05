# Third-party notices

SwarmHub includes the following third-party code.

## Sparkle

- Source: https://github.com/sparkle-project/Sparkle/tree/2.10.0
- Version: 2.10.0, via Swift Package Manager (or the checksum-verified official binary distribution for the direct compiler fallback).
- Copyright © Sparkle contributors. Sparkle is distributed under the MIT licence and includes additional third-party notices.
- The full, unmodified Sparkle licence and bundled component notices are included in the installed app at `Contents/Resources/SPARKLE-LICENSE.txt`.

## BotAvatarsKit

- Author: Jakub Antalik (Libraries.dev)
- Source: https://github.com/Jakubantalik/Libraries.dev/tree/a27566557b4def79bcdcedc71858c0fb28020b6d/packages/bot-avatars/ports/ios/BotAvatarsKit
- Pinned commit: a27566557b4def79bcdcedc71858c0fb28020b6d
- Vendored at `Vendor/BotAvatarsKit` with small macOS patches (see `Vendor/BotAvatarsKit/VENDORED.md`). No Pro or Studio content is used.

```text
MIT License

Copyright (c) 2026 Jakub Antalik

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## noVNC

- Source: https://github.com/novnc/noVNC/tree/v1.6.0
- Version: 1.6.0, the browser module `core/rfb.js` bundled with esbuild 0.25.12 (`--bundle --format=esm`); no upstream source files are modified. The same file as `HerdrWorkspace/web/vendor/novnc.js` (SHA-256 `7c22c71c1dbe9166b66e60fd243e3917200a7cd83926dd18ec58cf3d0691a600`).
- Used by the Mac app's Browser Box viewer, bundled at `Contents/Resources/BrowserBox/novnc.js`.
- Copyright (C) 2022 The noVNC authors. The noVNC core is under the Mozilla Public License 2.0; bundled dependencies (including pako) keep their own terms. The full licences and the list of authors are included in the installed app at `Contents/Resources/BrowserBox/novnc/` (`LICENSE.txt`, `LICENSE.MPL-2.0`, `LICENSE.BSD-2-Clause`, `LICENSE.BSD-3-Clause`, `LICENSE.OFL-1.1`, `LICENSE.pako`, `AUTHORS`). The MPL 2.0 source form of the covered files is available at the source link above.

## Playwright MCP Bridge relay

- Source: https://github.com/microsoft/playwright-mcp (`extension/`, and the relay's server side `src/extension/cdpRelay.ts`, read at commit d142f13d8011bb8b11bc90e8d468688a5ee11964), now `packages/playwright/src/mcp/extension/cdpRelay.ts` in https://github.com/microsoft/playwright.
- Copyright (c) Microsoft Corporation. Licensed under the Apache License, Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0).
- Logic ported to `HerdrWorkspace/src/browser_box/chrome/shim.rs` and `Resources/ChromeExtension/`, with changes (several tabs in one tab group instead of one tab, target creation and closing, refusal of browser-level methods it does not emulate). Each ported file carries a header comment naming its source.
- The full licence text, unmodified from the upstream repository at that commit (including its "Portions Copyright (c) Microsoft Corporation. Portions Copyright 2017 Google Inc." lines), is in `LICENSES/playwright-mcp-LICENSE.txt`. The upstream repository has no NOTICE file.
- The same licence text ships with the extension, `Resources/ChromeExtension/LICENSE-playwright-mcp.txt`: in the installed app at `Contents/Resources/ChromeExtension/LICENSE-playwright-mcp.txt`, and in the folder that Install in Chrome copies to `~/Library/Application Support/SwarmHub/ChromeExtension/`.
