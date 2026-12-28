# SwarmHub macOS UI & Information Architecture Specification

> **Status:** Proposed Design Specification (Pending Sign-Off — `#todo-311`)  
> **Scope:** macOS workspace chrome (`Sources/AgentApp/ContentView.swift`, `Sources/AgentApp/AppCommands.swift`, `Sources/AgentApp/Views/`, `Sources/AgentApp/MeetingRecorder/MeetingRecorderViews.swift`)  
> **Purpose:** Canonical spatial contract, control grammar, action ownership map, and review gate for all existing and future SwarmHub macOS UI features.

---

## 1. Executive Summary & Motivation

SwarmHub's macOS interface evolved rapidly as major capabilities landed (Herdr fleet orchestration, helper sessions, live terminals, Browser Box, Meeting Recorder, Quick Voice Memo, Fleet Todos, Second Brain notes). Because features were added locally inside individual views without a central spatial contract, the window chrome accumulated five systemic problems:

1. **Duplicate, ambiguous Terminal triggers:** Up to **3 simultaneous Terminal controls** appear in a single bot chat (bottom-left sidebar footer, top-middle chat header—plus an adjacent `eye` terminal-preview button—and bottom-right inspector footer), and **2 identical group terminal buttons** appear side-by-side across the split divider in group chats. They reuse the same `terminal` glyph across two different capabilities (interactive PTY vs. read-only preview/fleet browser) with no visual distinction.
2. **Duplicate Audio Recording triggers with mismatched heights:** `MeetingRecorderToolbarButton` is mounted **twice simultaneously** (top-left of the sidebar AND top-middle of `ChatView`), and its `.frame(height: 24)` inside `.buttonStyle(.bordered).controlSize(.small)` renders visibly taller than every neighboring control. Meanwhile, Quick Voice Memo is duplicated inside both the Composer and the Meeting Recorder popover.
3. **Orphaned bottom-right Settings gear:** A `gearshape` icon sits alone in the far bottom-right corner of the window (`InfoPanel` footer). Visually it reads like a stray App Settings trigger, when it actually opens **Bot Settings** (`BotEditorView`)—which is already accessible from the bot's context menu and `⌥⌘,`.
4. **Hard-coded 3-tab Inspector ceiling:** `InfoTabBar` hard-codes `tabs.prefix(3)` and hides the remaining 4–5 tabs (`Model`, `Team`, `Skills`, `Media`, `Desktop`) inside a `20pt` `"More ⌄"` menu—even when the inspector is widened up to `680pt`.
5. **Legacy bezel sprawl and height drift:** Core chrome mixes **4 incompatible button styles** (`.plain`, legacy `.bordered`, `.appleSecondary`, and custom shapes) and **5 different heights** (`20pt`, `22pt`, `24pt`, `32pt`, `~35pt`) within the same horizontal bars.

This document establishes **one durable spatial architecture** so every current and future feature has a single, unambiguous home and consistent macOS craft.

---

## 2. Current-State Chrome Audit

Every persistent chrome control currently rendered in the SwarmHub macOS app was audited directly from source (commit `b06d09c6`).

### 2.1 Complete Chrome Inventory

#### A. Left Sidebar (`Sources/AgentApp/Views/SidebarView.swift`, `SidebarRows.swift`, `WindowChrome.swift`)

| Slot | Control | Source File & Lines | Glyph / Label | Current Size & Style | Action |
|---|---|---|---|---|---|
| Top utility row (`32pt`) | Meeting Recorder | `SidebarView.swift:53` → `MeetingRecorderViews.swift:29-63` | `waveform.circle` / live red timer | `height: 24` inside `.bordered` `.small` (**~27pt** actual) | Toggles `MeetingRecorderPopoverView` |
| Top utility row (`32pt`) | Hide Sidebar | `SidebarView.swift:54` → `WindowChrome.swift:99-106` | `sidebar.left` | `24×24`, `.plain` | Hides sidebar (`⌃⌘S`) |
| Top utility row (`32pt`) | New Menu | `SidebarView.swift:18-29, 55` → `SidebarRows.swift:237-245` | `plus` (`RoundSidebarLabel`) | `32×32` circle fill, `.plain` | Menu: New Bot, New Group, New Section, Import Grok |
| Below top row | Quick Switcher Search | `SidebarView.swift:31-44, 66` | `"Jump to bot or Page…"` + `⌘K` | `height: 28`, custom rounded rect (`r: 6`), `.plain` | Opens `CommandPaletteView` |
| Below search | Needs Attention | `SidebarView.swift:67, 330-358` | `tray` + `"Needs Attention"` + badge | `height: 32`, custom rounded rect (`r: 7`), `.plain` | Switches main canvas to `WorkspaceActivityView(attentionOnly: true)` |
| Conditional banner | Review Updates | `SidebarView.swift:77` → `SoftwareUpdatePane.swift:269-310` | `arrow.down.to.line` / `clock` | Full-width sidebar card | Opens Settings → Software Update |
| Footer status strip | AI Quota + Host/Bot Counts | `SidebarView.swift:121-134` | Quota bars + `"N SSH hosts"` + `"M bots"` | `.caption` metadata strip | Read-only status |
| Footer bar (`56pt`) | App Settings | `SidebarView.swift:165-173` | `[Initial]` circle (`22×22`) + `"Settings"` | `height: 32`, `Capsule` `.glassSurface`, `.plain` | Opens `SettingsView` (`⌘,`) |
| Footer bar (`56pt`) | Live Terminals | `SidebarView.swift:175-180` | `terminal` | `24×32`, `.plain` | Opens detached `WindowGroup("Live terminals")` (`WorkspaceTerminals(docked: false)`) |
| Footer bar (`56pt`) | Fleet Todos | `SidebarView.swift:181, 246-276` | `checklist` + `"Todos"` + badge | `height: 32`, `.plain` | Opens `FleetTodosView` sheet |
| Footer bar (`56pt`) | Workspace Activity | `SidebarView.swift:182-188` | `list.bullet.rectangle` + `"Activity"` | `height: 32`, `.plain` | Opens `WorkspaceActivityView` sheet (`⇧⌘A`) |

#### B. Main Pane Header Bars (`ChatView.swift`, `GroupChatView.swift`, `HerdrHelperViews.swift`, `NativeThreadOutput.swift`, `WorkspaceActivityView.swift`)

| View | Control | Source File & Lines | Glyph / Label | Current Size & Style | Action |
|---|---|---|---|---|---|
| All headers (when sidebar hidden) | Show Sidebar + Compact Updates | `WindowChrome.swift:109-130` | `sidebar.left` + compact `"Updates"` pill | `24×24` `.plain` + `24pt` capsule | Restores sidebar / opens Updates |
| `ChatView` (`54pt`) | Bot Identity | `ChatView.swift:132-145` | `30pt` avatar + name/title + readiness mark | `.plain` | Toggles Right Inspector |
| `ChatView` (`54pt`, wide) | Model Switcher | `ChatView.swift:174` → `ChatModelButton.swift:31-56` | 2-line model + context % + `chevron.down` | Custom `AppColor.card` (`r: 6`), **~34–36pt** tall | Cycles AI template or opens model dropdown |
| `ChatView` (`54pt`, wide) | Mission | `ChatView.swift:176, 316-338` | `flag` / `flag.fill` / `pause.circle.fill` + `"Mission"` | `.bordered` `.small` (~20pt) | Opens `MissionSheet` |
| `ChatView` (`54pt`, wide) | Terminal Preview | `ChatView.swift:178-179` → `WorkspaceTerminals.swift:57-86` | `eye` | `.bordered` `.small` (~20pt) | Docks `WorkspaceTerminals(docked: true)` in Inspector |
| `ChatView` (`54pt`, wide) | Interactive Terminal | `ChatView.swift:180-182` | `terminal` + `"Terminal"` | `.bordered` `.small` (~20pt) | Opens modal `HerdrTerminalSheet` (interactive PTY) |
| `ChatView` (`54pt`, narrow `<590pt`) | Actions Overflow Menu | `ChatView.swift:148-169` | `"Actions"` | Default `Menu` `.small` | Collapses Model, Mission, Preview terminal, Open terminal |
| `ChatView` (`54pt`) | Meeting Recorder | `ChatView.swift:185` → `MeetingRecorderViews.swift:29-63` | `waveform.circle` / red timer | `height: 24` inside `.bordered` `.small` (**~27pt**) | **Exact duplicate** of `SidebarView.swift:53` |
| `ChatView` (`54pt`) | Details Toggle | `ChatView.swift:186` → `WindowChrome.swift:165-185` | `sidebar.right` + `"Details"` | `.bordered` `.small` (~20pt) | Toggles Right Inspector (`⇧⌘I`) |
| `GroupChatView` (`54pt`) | Group Terminals | `GroupChatView.swift:40-42` | `terminal` + `"Terminals"` | Default style `.small` | Docks group `WorkspaceTerminals` in Inspector |
| `GroupChatView` (`54pt`) | Details Toggle | `GroupChatView.swift:44` | `sidebar.right` + `"Details"` | `.bordered` `.small` | Toggles `GroupInfoPanel` |
| `HerdrHelperView` (`54pt`) | Back, Preview, Open Terminal, Details | `HerdrHelperViews.swift:550-580` | `chevron.left`, `eye`, `terminal` `"Open terminal"`, `Details` | Mix of `.plain` (`22×22`) & `.bordered` `.small` | Back to bot, dock preview, open PTY sheet, toggle Details |
| `NativeSessionView` (`54pt`) | Back, Model Badge, Preview, Details | `NativeThreadOutput.swift:339-364` | `chevron.left`, badge, `eye`, `Details` | Mix of `.plain` (`22×22`) & `.bordered` `.small` | Back to bot, dock native thread preview, toggle Details |
| `WorkspaceActivityView` (`attentionOnly: true`) | Title, Details, Undo, Hidden, Clear All, Done | `WorkspaceActivityView.swift:350-389` | `.title2.bold()` + `.appleSecondary` / `.appleProminent` `.small` | `.padding()` (**non-54pt height**, missing `windowDragStrip` & `ShowSidebarItem`!) | Inline attention inbox actions |

#### C. Main Canvas & Composer (`ChatView.swift`, `GroupChatView.swift`, `ComposerView.swift`)

| Zone | Control | Source File & Lines | Glyph / Label | Current Size & Style | Action |
|---|---|---|---|---|---|
| Composer primary row | Attach files | `ComposerView.swift:178-180` | `paperclip` | `28×28` (`ComposerMetrics.control`), `.plain` | Opens file importer |
| Composer primary row | Manage bots (`+`) | `ComposerView.swift:181` | `plus` | `28×28` slot, AppKit menu | Manager bot quick requests |
| Composer primary row | Steer / Send / Stop | `ComposerView.swift:183-197` | `arrow.turn.down.right` / `arrow.up` / `stop.fill` | `28×28` `ComposerRoundButtonStyle` | Steers, sends, or stops turn |
| Composer secondary row | `+ Screenshot`, `/goal`, `Budget…`, `Voice Note`, `Jump` | `ComposerView.swift:199-234` → `MeetingRecorderViews.swift:799-847` | Mixed text + `mic` label | `.bordered` `.small` (legacy bezels) | Screenshot attach, `/goal`, budget popover, Quick Voice Memo (direct bot chats only) |
| Blocked chat inline link | `"View terminal"` | `ChatView.swift:372`, `GroupChatView.swift:185` | Text link | `.buttonStyle(.link)` `.caption` | Opens terminal when agent is blocked |
| Helper card inline | `"Terminal"` | `HerdrHelperViews.swift:421-425` | `terminal` + `"Terminal"` | `.bordered` `.small` | Opens `HerdrTerminalSheet` for helper |

#### D. Right Inspector (`InfoPanel.swift`, `InfoPanelTabs.swift`, `GroupMembersView.swift`, `WorkspaceTerminals.swift`)

| View | Control | Source File & Lines | Glyph / Label | Current Size & Style | Action |
|---|---|---|---|---|---|
| `InfoPanel` header (`54pt`) | Primary Tabs (`Overview`, `Todos`, `Approvals`) | `InfoPanel.swift:34` → `InfoPanelTabs.swift:138-160` | Text-only 3-segment track | Hard-coded `tabs.prefix(3)`, `r: 7` container, ~28pt | Selects one of first 3 tabs |
| `InfoPanel` header (`54pt`) | Overflow Menu (`Model`, `Team`, `Skills`, `Media`, `Desktop`) | `InfoPanelTabs.swift:132, 163-201` | `"More ⌄"` / active tab name | `.appleSecondary` `.controlSize(.mini)` (**20pt**!) | Popover for `tabs.dropFirst(3)` |
| `InfoPanel` header (`54pt`) | Close Details | `InfoPanel.swift:35` → `WindowChrome.swift:132-148` | `xmark` | `.bordered` `.small` (legacy bezel) | Closes Right Inspector |
| `InfoPanel` footer (`34pt`) | Docked Terminal Preview | `InfoPanel.swift:61-82` | `terminal` + `"Terminal"` | `.appleSecondary` `.small` (`24pt`) | **Exact duplicate** of `ChatView.swift:178` (`eye`) |
| `InfoPanel` footer (`34pt`) | Bot Settings Gear | `InfoPanel.swift:84` | `gearshape` | `24×24`, `.plain` | Opens `BotEditorView` (`store.editingBot = bot`) — **orphaned bottom-right gear** |
| `GroupInfoPanel` header (`54pt`) | Group Tabs (`Members`, `Todos`) | `GroupMembersView.swift:51-84` | Custom 2-segment track | Separate implementation (`r: 6`, `vertical: 5`) | Switches between Members and Todos |
| `GroupInfoPanel` header (`54pt`) | Group Terminal Icon | `GroupMembersView.swift:30-34` | `terminal` (icon-only) | Default style `.small` | **Exact duplicate** of `GroupChatView.swift:40` |
| `WorkspaceTerminals` (docked) | Back, Float PiP, Pop Out Window, Close | `WorkspaceTerminals.swift:125-145` | `chevron.left`, `pip.enter`, `macwindow.on.rectangle`, `xmark` | Unstyled default buttons (legacy bezels) | Navigate terminal list, detach window, return to Details |

---

### 2.2 Summary of Audited Defects

| Category | Defect | Exact Evidence |
|---|---|---|
| **Duplicate / Ambiguous** | **6 Terminal triggers** across 4 window corners (3–4 visible simultaneously), mixing interactive PTY and read-only preview under the same `terminal` glyph (and an ambiguous `eye` glyph). | `SidebarView.swift:179`, `ChatView.swift:178`, `ChatView.swift:180`, `GroupChatView.swift:40`, `GroupMembersView.swift:31`, `InfoPanel.swift:78` |
| **Duplicate** | **2 simultaneous Meeting Recorder buttons** in the main window. | `SidebarView.swift:53` + `ChatView.swift:185` |
| **Duplicate** | **2 Quick Voice Memo controls** (composer + inside Meeting Recorder popover), while Group chat composer has none. | `ComposerView.swift:225` + `MeetingRecorderViews.swift:134, 656` (omitted in `GroupChatView.swift:99`) |
| **Orphan / Misleading** | **Bottom-right `gearshape`** opens Bot Settings (not App Settings), visually floating in the window's bottom-right corner and duplicating `SidebarChatMenu.swift:24` & `InfoPanel.swift:132`. | `InfoPanel.swift:84` |
| **Artificial Overflow** | **Hard-coded `tabs.prefix(3)`** hides 4–5 tabs in a `"More"` menu regardless of inspector width (up to `680pt`), with stale help text omitting `Desktop`. | `InfoPanelTabs.swift:132, 140, 179` |
| **Height Mismatches** | Sidebar top row mixes **~27pt** (`MeetingRecorder`), **24pt** (`HideSidebar`), and **32pt** (`+`). Chat header mixes **~35pt** (`ChatModelButton`), **~20pt** (`Mission`, `eye`, `Terminal`, `Details`), and **~27pt** (`MeetingRecorder`). Inspector header mixes **~28pt** (`InfoTabBar`), **20pt** (`More`), and **~20pt** (`Close`). Footer heights disagree (`56pt` left vs `34pt` right). | `SidebarView.swift:51-57`, `ChatView.swift:170-187`, `InfoPanel.swift:33-39, 85`, `MeetingRecorderViews.swift:51-55` |
| **Legacy Bezel Drift** | **31 `.buttonStyle(.bordered)`** and **16 `.buttonStyle(.borderedProminent)`** calls remain in `Sources/AgentApp/Views/` and `MeetingRecorderViews.swift` despite `AppleStyle.swift:752-911` defining SwarmHub's modern 4-tier button system. | `WindowChrome.swift:145, 180`, `ChatView.swift:181, 333`, `ComposerView.swift:234`, `WorkspaceTerminals.swift:82`, `MeetingRecorderViews.swift:54` |
| **Header Inconsistency** | `WorkspaceActivityView(attentionOnly: true)` renders inside the main canvas without a `54pt` `windowDragStrip` or `ShowSidebarItem()` (trapping the user if sidebar is hidden). | `WorkspaceActivityView.swift:350-389` |
| **Duplicated Tab Component** | `GroupInfoPanel` re-implements its own tab strip instead of reusing `InfoTabBar`. | `GroupMembersView.swift:51-84` |

---

## 3. Canonical Spatial Architecture (Six Zones & Hard Ownership Rules)

SwarmHub's macOS interface is partitioned into **six non-overlapping spatial zones**. Every UI surface, control, and future feature MUST declare which single zone owns it.

```text
+---------------------------------------------------------------------------------------------------+
| [● ● ●]            [Rec] [◧] [+] | [Avatar] Bot Name         [Model ⌄] [Mission] [>_ ⌄] [Details] |
|  ZONE 1: LEFT SIDEBAR            |  ZONE 2: ACTIVE CONTEXT HEADER (54pt, windowDragStrip)         |
|  [ Search / Jump…        ⌘K ]    +------------------------------------------+---------------------+
|  [ 📥 Needs Attention     3 ]    |                                          | [Ovw][Todos][Appr]  |
|  ───────────────────────────     |                                          | [Model][Team][...⌄] |
|  Pinned Bots / Groups            |  ZONE 3: MAIN CANVAS                     |  ZONE 4: RIGHT      |
|  Sections & Conversations        |  - Transcript / Inline Review Cards      |  INSPECTOR          |
|    • Bot A                       |  - OR Full-Canvas Workspace View         |  (Adaptive Tab Bar) |
|      └ Helper 1                  |    (Needs Attention, Second Brain, etc.) |  - Overview (+Edit) |
|    • Group B                     |                                          |  - Todos / Routines |
|  ▸ Hidden chats                  |  ┌────────────────────────────────────┐  |  - Approvals        |
|                                  |  │ [📎] [+] Message Bot…          [↑] │  |  - Model / Team     |
|                                  |  │ [+ Screenshot] [/goal] [🎤 Note]   │  |  - Skills / Media   |
|  ───────────────────────────     |  └────────────────────────────────────┘  |  - Desktop (Box)    |
|  Quota · Hosts · Bots            |                                          |  (NO bottom footer) |
|  [K Settings]    [Todos] [Act.]  |  (Zone 5 overlays: Docked Terminal / Floating Windows / Sheets)|
+----------------------------------+------------------------------------------+---------------------+
                                   [ Zone 6: Separate Settings Window (⌘,) & macOS Menu Bar Extra ]
```

### Zone 1 — Left Sidebar (Navigation, Fleet Status & Global Triggers)

* **Owns:**
  * Window-level navigation chrome: traffic-light clearance (`81pt`), global **Meeting Recorder** button (`MeetingRecorderToolbarButton`), **Hide Sidebar** toggle, and **New (`+`)** creation menu.
  * **Quick Switcher / Search** trigger (`⌘K`).
  * **Workspace-wide destinations** (pinned above the chat list): `Needs Attention`, and future cross-fleet workspace views (e.g., `Second Brain` dashboard when promoted to top-level navigation).
  * **Conversation tree:** Pinned chats, collapsible sections, bots, nested active helpers, group chats, hidden chats disclosure.
  * **Fleet status & global footer (`48pt`):** Read-only quota/host/bot summary strip; single **Settings** pill (`⌘,`), **Todos** (`FleetTodosView`), and **Activity** (`WorkspaceActivityView`).
* **Strictly FORBIDDEN:**
  * Per-bot or per-chat actions (model switching, missions, bot editing, per-bot terminal).
  * Fleet Terminal icon in the footer (removed—see §4.1).
  * Inline configuration forms or settings toggles.
  * Duplicate controls that already live in Zone 2 or Zone 4.

### Zone 2 — Active Context Header Bar (Active Identity & Primary Contextual Actions)

* **Owns:**
  * Uniform **`54pt` height** across **every** Zone 3 view (`ChatView`, `GroupChatView`, `HerdrHelperView`, `NativeSessionView`, `WorkspaceActivityView(attentionOnly: true)`, and any future full-canvas view) with `.windowDragStrip(...)`.
  * Leading edge: `ShowSidebarItem()` when sidebar is hidden (plus compact active-recording indicator **only while actively recording** if sidebar is hidden, and compact updates badge when pending).
  * Context identity: Back button (for helper drill-ins), avatar/icon, title + single-line subtitle/status, readiness indicator. In a direct bot chat the title is a button (`ChatHeaderTitle`): it opens `BotEditorView`, with a pill and a pencil on hover. It is identity, not one of the trailing controls below.
  * Trailing actions — **HARD CAP: maximum 4 contextual controls** (all `28pt` uniform height):
    1. **Model** (`ChatModelButton`, direct bots only)
    2. **Mission** (bots supporting missions only)
    3. **Terminal** (single unified contextual Terminal control, §4.1)
    4. **Details** (`ShowDetailsItem`, toggles Zone 4 Inspector)
  * Responsive collapse: below `540pt` header width, non-essential leading actions (Model, Mission) collapse into a single `ellipsis.circle` (`More Actions`) menu while keeping `Terminal` (or collapsing into menu below `420pt`) and `Details` visible.
* **Strictly FORBIDDEN:**
  * Global / app-wide utilities (`MeetingRecorderToolbarButton`, App Settings, Fleet Todos, Search).
  * Two separate terminal buttons (`eye` + `Terminal`).
  * Bot Settings gear (belongs in Zone 4 Overview identity header).
  * Multi-row wrapping or buttons taller than `28pt`.

### Zone 3 — Main Canvas (Conversation Stream, Composer & Full-Canvas Workspace Views)

* **Owns:**
  * **Conversation mode:** Scrollable transcript (`maxWidth: 720pt`), inline review/approval cards, live helper/checklist cards, and the docked **Composer** (`maxWidth: 768pt`).
  * **Composer primary row (`28pt` slots):** Attach (`paperclip`), Manage (`+`, manager bot only), multi-line text input, Steer / Send / Stop circular buttons.
  * **Composer secondary row (`24pt` compact pills):** `+ Screenshot`, `/goal`, `Budget…` (conditional), **Quick Voice Memo** (`Voice Note` mic—available in both direct bot and group composers), `Jump to latest`, and `⌘↵ send` hint.
  * **Full-canvas workspace mode:** Cross-fleet views that need broad reading/interactive space (`Needs Attention`, future `Second Brain Dashboard`) render here with a standard `54pt` Zone 2 header.
* **Strictly FORBIDDEN:**
  * Global navigation, app settings, or persistent inspector tabs.
  * Legacy `.bordered` buttons inside the composer secondary row.

### Zone 4 — Right Inspector (Contextual Tools & Adaptive Tab Bar)

* **Owns:**
  * Uniform **`54pt` header** (`windowDragStrip(probe: "details_header")`) containing ONLY:
    1. Shared **Adaptive `InfoTabBar`** (§6) — shows as many tabs as fit the current width (`256pt–680pt`), overflowing only the remainder into `"More ⌄"`.
    2. **Close Inspector** icon button (`xmark`, `28×28` `.appleIcon`).
  * **Identity Header** (on `Overview` tab): Bot avatar, name, title, description, and an explicit **`Edit…`** button (`pencil`, `24pt` `.appleGhost`) that opens `BotEditorView`.
  * **Scrollable contextual tab body:** `Overview`, `Todos` (including Routines/Schedules), `Approvals`, `Model`, `Team`, `Skills`, `Media` (including bot/project pages & notes), `Desktop` (Browser Box preview & controls for the holder bot). Group chats reuse the exact same `InfoTabBar` with `[Members, Todos]`.
  * **NO bottom footer bar.** `InfoPanel.panelActions` (`34pt` footer holding duplicate `Terminal` and stray `gearshape`) is **deleted completely**.
* **Strictly FORBIDDEN:**
  * Bottom utility/action footer bar.
  * Orphaned `gearshape` icon.
  * Duplicate Terminal buttons (in either `InfoPanel` footer or `GroupInfoPanel` header).
  * App-wide settings or cross-fleet dashboards.

### Zone 5 — Utility Drawers, Sheets & Detached Windows

* **Owns:**
  * **Docked Live Terminal Drawer** (`WorkspaceTerminals(docked: true)`): Temporarily swaps into the Zone 4 right column when previewing a terminal, with a `54pt` header matching Zone 2/4 (`Back to All` / title / `Float PiP` / `Pop Out Window` / `Close to Details`), styled with unified `28×28` `.appleIcon` buttons.
  * **Interactive Terminal Sheet** (`HerdrTerminalSheet` / `AISignInSheet`): Modal interactive PTY session when typing into an agent, resolving `/model`, or completing CLI auth.
  * **Detached Floating Windows:**
    * `BrowserBoxWindow` (`WindowGroup("Browser Box")`) — expanded interactive VNC browser, launched only from Zone 4 `Desktop` tab.
    * `WorkspaceTerminals(docked: false)` (`WindowGroup("Live terminals")`) — fleet-wide live terminal monitor / floating PiP window, launched from Zone 2 Terminal menu (`All Fleet Terminals…`), `⌘K` Quick Switcher, or `View → Live Terminals…` (`⌥⌘T`), or popped out from a docked preview.
  * **Focused Task Sheets:** `BotEditorView`, `NewGroupSheet`, `MissionSheet`, `CommandPaletteView` (`⌘K`), `FleetTodosView`, `WorkspaceActivityView` (`⇧⌘A`), `TemplateImportView`, `GrokImportSheet`, `TeamWorkflowEditor`.
* **Strictly FORBIDDEN:**
  * Duplicating persistent chrome controls already visible in Zones 1–4.
  * Unstyled default AppKit buttons in sheet/drawer headers.

### Zone 6 — Settings Window & macOS Menu Bar Extra

* **Owns:**
  * **`SettingsView` (`⌘,`):** All global, cross-workspace configuration organized into System Settings–style panes (`General`, `Servers`, `Integrations` [future], `Fleet Notes`, `Vault`, `Software Update`, `What's New`, `About`). The pane's name sits in the window's title row, level with the traffic lights; there is no toolbar and no second header, and the sidebar is a fixed `220pt` column that cannot be hidden (`SettingsWindow.swift`).
  * **macOS Main Menu (`AppCommands`):** Authoritative registry of keyboard shortcuts and discoverable global commands (including `View → Live Terminals…` `⌥⌘T` and `File → Record Meeting…`).
  * **macOS Menu Bar Extra (`MenuBarExtraView`):** Background/out-of-window status, quick meeting recording start/stop/options, Needs Attention jump list, Dock icon mode, and `Settings…`.
* **Strictly FORBIDDEN:**
  * Per-bot runtime conversation state (transcripts, active turn steering, live approvals).

### Compact Window Mode (`width < 900pt`)

When `ChromeMetrics.usesCompactPanes(at: width)` is true, Zone 1 (Sidebar) and Zone 4 (Inspector) become mutually exclusive slide-in panes (`store.compactPane`). Compact mode **never invents new chrome buttons**; it reuses the exact same `ShowSidebarItem` / `ShowDetailsItem` controls and adaptive tab bar.

---

## 4. One Canonical Home Per Action (Deduplication Spec)

Every user action has **one primary visual home** in the window (plus optional keyboard shortcut / menu bar / context-menu accelerators that never add extra chrome buttons).

### 4.1 Terminal Unification (6 Scattered Buttons → 1 Canonical Control)

SwarmHub has **two genuinely distinct terminal capabilities** that must never be conflated:

1. **Live Terminal Preview (Read-Only Stream / Monitor):** Watches real-time PTY or native-thread output (`WorkspaceTerminals`, `/terminal-preview`) docked beside the chat or popped out into a floating PiP window.
2. **Interactive Bot Terminal (Live PTY Input):** Attaches an interactive shell (`HerdrTerminalSheet`, `/chat-terminal`) to type commands, answer interactive CLI prompts, or run `/model` / sign-in.

**Target Design:**
* **ONE canonical visual trigger in the window:** A single **`Terminal` split/menu button** (`28pt`, `.appleSecondary` with trailing chevron, `terminal` symbol) in **Zone 2 (Chat / Group / Helper Header)**, immediately left of `Details`.
  * **Primary click (Bot / Helper / Group):** Opens the **docked Live Preview** (`WorkspaceTerminals(docked: true)`) for the active bot, helper, or group inside the right column (safe, read-only, side-by-side with the conversation).
  * **Chevron menu items:**
    * `Preview Live Output` (docks in right column — primary action)
    * `Open Interactive Terminal…` (`HerdrTerminalSheet` — direct bots & live PTY helpers only; clearly labeled `"Interactive"` so the user knows keyboard input goes to the live CLI)
    * `Pop Out Floating Window` (opens detached floating `WorkspaceTerminals` for this target)
    * Divider
    * `All Fleet Terminals…` (`⌥⌘T`, opens server-wide `WorkspaceTerminals` window)
* **Contextual inline exception (not persistent chrome):** When an agent or helper is actively **blocked waiting for terminal input**, its inline warning/prompt card in Zone 3 (`HerdrPromptCard`, `HerdrHelperView` warning `StatusCard`) continues to offer an explicit `"Open Interactive Terminal…"` / `"Answer in Terminal…"` CTA directly on the blocker card.
* **Removed duplicates (4 deletions):**
  1. **DELETE** `SidebarView.swift:175-180` (bottom-left sidebar footer `terminal` icon).
  2. **DELETE** `ChatView.swift:178-179` & `HerdrHelperViews.swift:567` (separate `eye` `ChatTerminalPreviewButton` next to `Terminal`).
  3. **DELETE** `InfoPanel.swift:61-82` (bottom-right inspector footer `Terminal` button).
  4. **DELETE** `GroupMembersView.swift:30-34` (top-right group inspector `terminal` icon).

### 4.2 Audio Recording & Voice Memo Unification

SwarmHub has **two distinct audio workflows** that must live in their natural scopes:

1. **Meeting & Call Recorder (App-Wide / Global):** Records system audio + mic across meetings/calls independent of which chat is selected.
   * **Canonical Home:** **Zone 1 (Left Sidebar top utility row)** (`MeetingRecorderToolbarButton`, normalized to `28pt` height) + macOS Menu Bar Extra (`MenuBarExtraView`).
   * **Sidebar-collapsed safeguard:** When `sidebarHidden` is true AND `recorder.isRecording` is true, render a compact live red-dot timer pill beside `ShowSidebarItem` in Zone 2 so an active recording is always visible and stoppable. When idle with sidebar hidden, do not render it in Zone 2.
   * **DELETE** the unconditional duplicate `MeetingRecorderToolbarButton()` at `ChatView.swift:185`.
2. **Quick Voice Memo / Voice Note (Per-Chat Dictation):** Records a short local `$0` voice note transcribed directly into the active conversation's draft.
   * **Canonical Home:** **Zone 3 (Composer secondary row)** (`QuickVoiceMemoComposerControl`, `24pt` `.appleSecondary` pill), enabled for **both** direct bot chats (`ChatView`) and group chats (`GroupChatView`).
   * **DELETE** `QuickVoiceMemoPopoverSection` from `MeetingRecorderPopoverView` (`MeetingRecorderViews.swift:134, 656-795`) so the Meeting Recorder popover stays focused on meetings/calls and does not duplicate the composer's voice-note button.

### 4.3 Master Action Deduplication Table

| Action | Current Locations (Duplicated / Scattered) | Canonical Visual Home | Secondary Accelerators (Non-Chrome) | Removals |
|---|---|---|---|---|
| **Bot / Group / Helper Terminal** | Sidebar footer, Chat header (`eye` + `Terminal`), Group header, Group Inspector header, Bot Inspector footer | **Zone 2 Header:** Single unified `Terminal` split/menu button (`28pt`) | Inline blocker cards (`HerdrPromptCard`), `⌥⌘T` for Fleet Terminals, `⌘K` | Remove Sidebar footer icon, `eye` button, `InfoPanel` footer button, `GroupInfoPanel` header icon |
| **Fleet Live Terminals** | Sidebar footer `terminal` icon | **Zone 2 Terminal menu → `All Fleet Terminals…`** + `View → Live Terminals…` | `⌥⌘T`, `⌘K` Quick Switcher | Remove Sidebar footer icon |
| **Meeting & Call Recorder** | Sidebar top row + Chat header (`ChatView.swift:185`) + Menu Bar Extra | **Zone 1 Sidebar top row** (`28pt`) + Menu Bar Extra | Active-recording pill beside `ShowSidebarItem` only while recording with sidebar hidden | Remove `ChatView.swift:185` |
| **Quick Voice Memo (`Voice Note`)** | Composer row (direct chat only) + inside Meeting Recorder popover | **Zone 3 Composer secondary row** (`24pt`, both bot & group chats) | — | Remove `QuickVoiceMemoPopoverSection` from `MeetingRecorderPopoverView` |
| **App Settings** | Sidebar footer pill + App menu + Menu Bar Extra | **Zone 1 Sidebar footer** (`Settings` pill, `28pt`) | `⌘,`, App menu, Menu Bar Extra | None (clarify distinction from Bot Settings) |
| **Bot Settings (`BotEditorView`)** | Bottom-right `gearshape` in `InfoPanel` footer + Sidebar right-click `Edit` + `Team` tab button + `⌥⌘,` | **Zone 4 Inspector `Overview` identity header:** explicit `Edit…` button (`pencil`, `24pt` `.appleGhost`) | Clicking the bot name in the chat header, `More actions → Change name or avatar`, sidebar right-click `Edit`, `Chat → Bot Settings…` (`⌥⌘,`), `⌘K` | Remove `InfoPanel.swift:84` bottom-right `gearshape` and entire `InfoPanel.panelActions` footer |
| **New Bot / Group / Section** | Sidebar top-right `+` menu + File menu | **Zone 1 Sidebar top-right `+` menu** (`28×28`) | `⌘N`, `⇧⌘N`, File menu, `⌘K` | None |
| **Search / Quick Switcher** | Sidebar search bar + Navigate menu | **Zone 1 Sidebar search field** (`28pt`) | `⌘K`, Navigate menu | None |
| **Needs Attention** | Sidebar top button | **Zone 1 Sidebar top destination** (`32pt` nav row) → renders in Zone 3 | Menu Bar Extra jump list | Standardize Zone 3 header to `54pt` + `ShowSidebarItem` |
| **Fleet Todos** | Sidebar footer `Todos` | **Zone 1 Sidebar footer** (`28pt`) → opens Zone 5 sheet | `⌘K` | None (per-bot todos stay in Zone 4 `Todos` tab) |
| **Workspace Activity** | Navigate menu `Activity` | **Zone 1 Settings row**, context menu (`28pt`) → opens Zone 5 sheet | `⇧⌘A`, Navigate menu, `⌘K` | None |
| **Toggle Details / Inspector** | Chat/Group/Helper/Attention headers + Inspector `×` | **Zone 2 Header trailing slot** (`Details`, `28pt`) + **Zone 4 Header trailing `×`** (`28×28`) | `⇧⌘I`, View menu | Standardize both to `AppleStyle` (remove `.bordered`) |
| **Browser Box** | Zone 4 `Desktop` tab + Settings → Servers | **Zone 4 Inspector `Desktop` tab** + `"Pop Out"` to Zone 5 `BrowserBoxWindow` | Settings → Servers for host toggle & bot assignment | Never add to Zone 1 or Zone 2 |

---

## 5. Unified Control Grammar (macOS Design Tokens)

All workspace chrome MUST use SwarmHub's unified control system in `AppleStyle.swift` and `ChromeMetrics`. Ad-hoc `.frame(height:)` overrides and legacy AppKit bezels are prohibited.

### 5.1 Standard Height & Spacing Tokens

| Tier | Height | Corner Radius | Typography | SF Symbol Size & Weight | Where Used |
|---|---|---|---|---|---|
| **Chrome Standard (`.regular`)** | **`28pt`** | `7pt` continuous (or `Capsule` / `Circle`) | `12.5pt` `.medium` | `13pt` `.medium` (chevron `9.5pt` `.semibold`) | All Zone 1 top-row buttons (`MeetingRecorder`, `HideSidebar`, `+`), Sidebar search bar, Sidebar footer controls (`Settings`, `Todos`, `Activity`), All Zone 2 header controls (`ShowSidebar`, `Model`, `Mission`, `Terminal`, `Details`), Zone 4 header controls (`InfoTabBar` container, `More` button, `CloseDetails`), Zone 3 composer primary slots (`paperclip`, `+`, `Send`/`Stop`/`Steer`). |
| **Compact Inline (`.small`)** | **`24pt`** | `6pt` continuous (or `Capsule`) | `12pt` `.medium` | `11.5pt` `.medium` | Zone 3 composer secondary row (`+ Screenshot`, `/goal`, `Budget…`, `Voice Note`, `Jump`), Zone 4 inspector body actions (`Edit…`, `New group…`, `Team activity`), inline approval/status card actions. |
| **Status Chips / Badges** | **`20pt`** | `Capsule` | `11pt` `.medium` (digits `.monospacedDigit()`) | `10pt` `.semibold` | `FactChip`, count pills, compact update badge, model run tags. |
| **Modal / Wizard Primary (`.large`)** | **`34pt`** | `9pt` continuous | `13pt` `.semibold` | `13pt` `.semibold` | Setup wizard CTAs, primary confirmation buttons in modal sheets. |

### 5.2 Bar & Container Geometry

| Surface | Canonical Height | Horizontal Padding | Separator |
|---|---|---|---|
| **Sidebar Top Utility Row (Zone 1)** | **`36pt`** (centers `28pt` controls cleanly across macOS `28pt` traffic-light strip) | Leading `ChromeMetrics.lightsClearance` (`81pt`), trailing `12pt`, `spacing: 6` | None (flows into Search) |
| **All Main Pane Headers (Zone 2)** | **`54pt`** (`ChatView`, `GroupChatView`, `HerdrHelperView`, `NativeSessionView`, `WorkspaceActivityView(attentionOnly: true)`) | `20pt` (`ChromeMetrics.headerPadding`), `spacing: 8` between trailing controls | `0.5pt` `AppColor.separator` |
| **Inspector Header (Zone 4 & Docked Terminal)** | **`54pt`** (exact horizontal divider alignment with Zone 2!) | Leading `10pt`, trailing `10pt`, `spacing: 6` | `0.5pt` `AppColor.separator` |
| **Settings Title Row (Zone 6)** | **`28pt`** (`SettingsWindowMetrics.titleBarHeight`, the macOS title zone) | `20pt` (`FrameMetrics.padX`) | `0.5pt` `AppColor.separator` |
| **Sidebar Footer Bar (Zone 1)** | **`48pt`** | `12pt` (`SidebarMetrics.listInset`), `spacing: 6` | `0.5pt` `AppColor.separator.opacity(0.6)` above status strip |
| **Inspector Footer (Zone 4)** | **Removed (`0pt`)** | N/A | N/A |

### 5.3 Button Style Hierarchy (Zero Legacy Bezels)

`AppleStyle.swift:752-911` already defines 4 native styles. Add one dedicated icon-only chrome style (`AppleChromeIconButtonStyle` / `.appleIcon`) and retire all legacy `.bordered` / `.borderedProminent` usage in workspace chrome:

| Style | Visual Treatment | Allowed Usage |
|---|---|---|
| `.appleProminent` | Accent fill (`TintShapeStyle()`), `AppColor.onAccent` label, `0.75pt` white inner highlight, subtle hover lighten / press darken (`0.985` scale). | Single primary CTA per surface (e.g., `Approve`, `Save`, `Done`, `Start Recording`). Never used in persistent chrome bars. |
| `.appleSecondary` | `AppColor.raised` fill, `1pt` `AppColor.outline.opacity(0.65)` border (brightens on hover), hover `primary.opacity(0.055)` overlay. | Zone 2 header pills (`Model`, `Mission`, `Terminal`, `Details`), Zone 4 `More ⌄` overflow button, Zone 3 composer secondary pills (`24pt`), secondary card actions. |
| `.appleGhost` | Transparent at rest, soft `primary.opacity(0.065)` pill on hover, `primary.opacity(0.11)` on press, secondary ink → primary ink on hover. | Low-emphasis labeled buttons in headers/footers (`Todos`, `Activity`, Inspector `Edit…`). |
| `.appleIcon` *(new, `28×28` or `24×24`)* | Square (`r: 7`) or circular icon-only control with identical hover/press pill feedback as `.appleGhost`, centered SF Symbol (`13pt .medium`), optional active tint background (`accent.opacity(0.14)`). | Icon-only chrome controls (`HideSidebar`, `ShowSidebar`, `CloseDetails`, Sidebar `+`, `MeetingRecorder` idle state, Docked Terminal header icons). Replaces bare `.plain` icons that lacked hover feedback and legacy `.bordered` icon buttons. |
| `.appleDestructive` | Soft red tint (`0.11` rest / `0.18` hover / `0.24` press), red ink & border. | `Stop`, `Deny`, `Delete`, active-recording `Stop` button. |
| **BANNED in workspace chrome:** | `.buttonStyle(.bordered)`, `.buttonStyle(.borderedProminent)`, unstyled default `Button` inside bars. | Legacy macOS grey bezels cause visual clutter, ignore SwarmHub's dark/light surface palette, and break height parity with `AppleButtonMetrics`. |

### 5.4 Specific Control Normalizations

* **`ChatModelButton` (`ChatModelButton.swift`):** Currently renders a 2-line `~35pt` custom box that breaks the `28pt` header baseline. Normalize to a **`28pt` single-line split pill** (`ModelName` + optional compact `42%` context badge when space allows, `chevron.down` trailing divider), moving full verbose usage/cost breakdown into the tooltip and `Model` inspector tab.
* **`MeetingRecorderToolbarButton` (`MeetingRecorderViews.swift`):** Remove the inner `.frame(height: 24)` + `.bordered` combination. Render at exact **`28pt` height**: idle state uses `.appleIcon` (`28×28`, `waveform.circle`, with corner count dot/badge if pending uploads > 0); recording state expands smoothly into a `28pt` red-tinted capsule (`● 04:12`) with crisp `1pt` red border.
* **`SidebarMetrics.roundButton`:** Normalize from `32pt` to **`28pt`** so `MeetingRecorder` (`28pt`), `HideSidebar` (`28×28`), `New +` (`28×28`), `Search` (`28pt`), and footer `Settings` / `Todos` / `Activity` (`28pt`) share one exact optical rhythm.
* **Liquid Glass discipline (`AppleStyle.swift:510-515`):** Preserve Apple's layering rule—`.glassSurface` applies only to floating chrome surfaces above scrolling content (Composer, floating cards above composer, Settings capsule), never nested glass-on-glass and never on transcript content or plain list rows. All custom controls must keep crisp fallback strokes when `SWARMHUB_NO_GLASS=1`, Reduce Transparency, or Increased Contrast is active.

---

## 6. Adaptive Inspector Tab Bar Specification

### 6.1 Problem

`InfoTabBar` (`InfoPanelTabs.swift:123-161`) hard-codes `tabs.prefix(3)` (`Overview`, `Todos`, `Approvals`) and pushes `tabs.dropFirst(3)` (`Model`, `Team`, `Skills`, `Media`, `Desktop`) into a `20pt` `.mini` `"More ⌄"` button. Because `InspectorWidth.range` spans `256pt...680pt` (`WindowChrome.swift:191`), widening the inspector leaves up to `400pt+` of empty dead space next to `"More ⌄"` while still hiding 5 tabs behind an extra click.

### 6.2 Adaptive Width-Measurement Algorithm

Replace the hardcoded `prefix(3)` split with a pure, deterministic planner (`AdaptiveTabBarPlanner`) driven by a SwiftUI `Layout` (zero `GeometryReader` feedback loops, zero flicker during split-view drag):

**Inputs:**
* `tabs: [AgentInfoTab]` in canonical priority order: `[.overview, .todos, .approvals, .model, .team, .skills, .media, .desktop]` (filtered by `store.infoTabs(for: bot)`).
* `tabWidths: [CGFloat]` — natural single-line width of each tab segment (`12pt .semibold` max-weight measurement so selecting a tab never shifts widths, `horizontal padding: 8pt`).
* `moreWidth: CGFloat` — width of the overflow button (`"More ⌄"` when active tab is inline; `"<SelectedTab> ⌄"` when active tab is in overflow).
* `availableWidth: CGFloat` — inspector header width minus `CloseDetailsItem` (`28pt`), horizontal paddings (`10 + 10 = 20pt`), and trailing gap (`6pt`).
* `trackPadding: CGFloat = 4` (`2pt` leading + `2pt` trailing inside the segmented pill track), `segmentSpacing: CGFloat = 2`, `moreGap: CGFloat = 6`.

**Algorithm (`AdaptiveTabBarPlanner.plan(...) -> Plan`):**

```text
1. All-Fit Check:
   totalAllTabs = sum(tabWidths) + segmentSpacing * max(0, n - 1) + trackPadding
   IF totalAllTabs <= availableWidth:
       return Plan(visibleTabs: tabs, overflowTabs: [])   // ZERO "More" button!

2. Partial-Fit Greedy Pack:
   budgetForTrack = availableWidth - moreGap - moreWidth - trackPadding
   visible = []
   used = 0
   FOR i in 0..<n:
       needed = tabWidths[i] + (visible.isEmpty ? 0 : segmentSpacing)
       IF used + needed <= budgetForTrack:
           visible.append(tabs[i])
           used += needed
       ELSE:
           BREAK

3. Minimum Fallback (ultra-narrow inspector, e.g. < 240pt where 0–1 tabs fit):
   IF visible.count < 2:
       return Plan(visibleTabs: [], overflowTabs: tabs)   // Single "<SelectedTab> ⌄" dropdown

4. Overflow Partition:
   overflow = Array(tabs.dropFirst(visible.count))
   return Plan(visibleTabs: visible, overflowTabs: overflow)
```

**Expected Behavior Across Inspector Widths (approximate for 8 tabs):**

| Inspector Width | Available Bar Width | Visible Inline Tabs | Overflow (`More ⌄`) |
|---|---|---|---|
| `256pt` (min default) | `~202pt` | `Overview`, `Todos` (2) | `Approvals`, `Model`, `Team`, `Skills`, `Media`, `Desktop` |
| `320pt` | `~266pt` | `Overview`, `Todos`, `Approvals` (3) | `Model`, `Team`, `Skills`, `Media`, `Desktop` |
| `390pt` | `~336pt` | `Overview`, `Todos`, `Approvals`, `Model` (4) | `Team`, `Skills`, `Media`, `Desktop` |
| `460pt` | `~406pt` | `Overview`, `Todos`, `Approvals`, `Model`, `Team`, `Skills` (6) | `Media`, `Desktop` |
| `580pt–680pt` | `~526–626pt` | **All 7–8 tabs visible inline** | **Hidden (0 overflow)** |

### 6.3 Visual & Interaction Rules for `InfoTabBar`

1. **Height parity:** The segmented track container AND the overflow trigger button BOTH have exact height **`28pt`** (matching `CloseDetailsItem` `28×28` right next to them!). Inner active segment is `24pt` tall (`2pt` inset inside the `28pt` track, `cornerRadius: 6` inside `cornerRadius: 8`).
2. **Selected-in-overflow state:** When `selection` is inside `overflowTabs`, the overflow button displays `selection.rawValue + " ⌄"` using an active accented tint surface (matching the active segment's visual emphasis) instead of disappearing into an inactive `"More"` label.
3. **Dynamic tooltip & accessibility:** `help` text lists the actual `overflowTabs.map(\.rawValue).joined(separator: ", ")` rather than a hardcoded string.
4. **Shared component for Groups:** `GroupInfoPanel` (`GroupMembersView.swift`) drops its private `groupTabBar` and uses the exact same `InfoTabBar` styling/component for `[Members, Todos]`.
5. **Keyboard shortcuts preserved:** Existing `⌘1`–`⌘8` bindings in `AppCommands.swift` continue to jump directly to any tab whether currently inline or in overflow.

---

## 7. Feature Placement Decision Tree & Future Feature Blueprints

### 7.1 "Where Does My New Feature Go?"

```mermaid
flowchart TD
    Start["New UI Feature or Control"] --> Q1{"Is it global app config,\nserver setup, or integration\ncredentials?"}
    Q1 -->|Yes| Z6["ZONE 6: Settings Window (⌘,)\n(Add pane or section in SettingsView)"]
    Q1 -->|No| Q2{"Does it span the whole fleet\n(multiple bots, projects,\nor workspace-wide data)?"}
    Q2 -->|Yes| Q3{"Is it a primary workspace view\nwith rich browsing/charts?"}
    Q3 -->|Yes| Z1C["ZONE 1 Sidebar Nav Destination\n→ renders in ZONE 3 Main Canvas\n(with 54pt Zone 2 header)"]
    Q3 -->|No| Q4{"Is it a global live capture\nor ambient status tool?"}
    Q4 -->|Yes| Z1T["ZONE 1 Sidebar Top Row / Footer\n(+ Menu Bar Extra if background)"]
    Q4 -->|No| Z5S["ZONE 5 Focused Sheet / Window\n(via ⌘K, Menu Bar, or Sidebar Footer)"]
    Q2 -->|No| Q5{"Does it compose or augment\na message / active turn?"}
    Q5 -->|Yes| Z3["ZONE 3 Main Canvas / Composer\n(Inline card or 24pt secondary pill)"]
    Q5 -->|No| Q6{"Is it a high-frequency primary\naction for the open chat\nAND within header cap ≤4?"}
    Q6 -->|Yes| Z2["ZONE 2 Chat Header\n(28pt .appleSecondary / .appleIcon)"]
    Q6 -->|No| Q7{"Needs large interactive surface\n(VNC, multi-pane terminal)?"}
    Q7 -->|Yes| Z4P["ZONE 4 Inspector Tab\n+ single 'Pop Out' to ZONE 5 Window"]
    Q7 -->|No| Z4["ZONE 4 Right Inspector\n(Section in existing tab preferred;\nnew tab only if distinct workflow)"]
```

### 7.2 Placement Blueprints for Upcoming & Key Features

| Feature | Canonical Placement | Explicitly Forbidden |
|---|---|---|
| **Second Brain Dashboard** (fleet-wide notes, knowledge graph/stats, cross-project search) | **Zone 1 Sidebar Navigation** (pinned workspace destination below `Needs Attention`) → opens full-width dashboard in **Zone 3 Main Canvas** (using a standard `54pt` Zone 2 header with `ShowSidebarItem`). Bot-scoped/project-scoped notes remain inspectable in **Zone 4 Inspector (`Media` / `Notes` tab)**. | Do NOT cram a full dashboard into the `256pt` Right Inspector or add a separate floating button to the Chat Header. |
| **Integrations** (GitHub, Linear, Slack, Google Calendar, webhooks, OAuth tokens) | **Zone 6: Settings → `Integrations` pane** for connecting accounts, API keys, and global sync rules. Per-bot integration permissions/capabilities live in **Zone 4: Inspector → `Skills` tab** (or `BotEditorView` via `Overview → Edit…`). | Do NOT put integration status icons or connect buttons in the Sidebar top row, Sidebar footer, or Chat Header. |
| **Browser Box** (remote headless/VNC browser held by one bot per server) | **Zone 4: Inspector → `Desktop` tab** (compact live viewport & controls for the holder bot; pointer link on non-holder bots) with a single `"Pop Out"` action opening **Zone 5: `BrowserBoxWindow`**. Host enablement & holder assignment live in **Zone 6: Settings → `Servers`**. | Do NOT add a Browser Box icon to the Chat Header or Sidebar footer. |
| **Bot Configuration / Editing** | **Zone 4: Inspector → `Overview` identity header (`Edit…` button)** + Sidebar right-click `Edit` + `⌥⌘,` → opens **Zone 5: `BotEditorView` sheet**. | Do NOT add a `gearshape` icon to any bottom corner or Chat Header. |

---

## 8. Mandatory PR Review Checklist (UI Governance Gate)

Every PR that adds, moves, or restyles any control in `Sources/AgentApp/Views/` or `Sources/AgentApp/MeetingRecorder/` MUST pass all 8 checks before merge:

- [ ] **Single Canonical Home:** Does this action already exist anywhere else in the window? If yes, link/route to the existing control instead of adding a second button.
- [ ] **Zone Contract Compliance:** Is the control placed in its owning zone (§3) and absent from every zone's "Strictly FORBIDDEN" list?
- [ ] **Chat Header Cap (`≤ 4` trailing controls):** Does the Zone 2 Chat Header still have at most 4 trailing actions (`Model`, `Mission`, `Terminal`, `Details`) and collapse cleanly at narrow widths (`< 540pt`)?
- [ ] **Unified Control Heights:** Does every sibling in the same horizontal bar share the exact same tier height (`28pt` for chrome bars, `24pt` for compact inline rows) with zero ad-hoc `.frame(height:)` overrides?
- [ ] **Zero Legacy Bezels:** Does the PR introduce zero `.buttonStyle(.bordered)` or `.buttonStyle(.borderedProminent)` calls in workspace chrome (using `.appleProminent`, `.appleSecondary`, `.appleDestructive`, `.appleGhost`, or `.appleIcon`)?
- [ ] **Header Continuity:** If adding a new Zone 3 main-canvas view, does it render a `54pt` `windowDragStrip` header with `ShowSidebarItem()` when the sidebar is hidden?
- [ ] **Inspector Discipline:** Does Zone 4 remain free of any bottom footer bar, and does any tab change work seamlessly across `256pt`–`680pt` via `AdaptiveTabBarPlanner`?
- [ ] **Dual-Theme & No-Glass Verification:** Does the change pass contrast and layout checks in both Light and Dark mode, with Liquid Glass enabled AND with `SWARMHUB_NO_GLASS=1`?

---

## 9. Phased Refactor Plan

Implementation is deliberately deferred until Konrad approves this specification. Once approved, execute in three isolated, test-backed PRs:

### Phase 1 — Deduplicate Chrome & Standardize Control Heights (~1–2 days)

1. **Add `.appleIcon` (`AppleChromeIconButtonStyle`)** in `Sources/AgentApp/Views/AppleStyle.swift` (`28×28` standard / `24×24` small, continuous `7pt` hover pill, active tint support).
2. **Deduplicate Audio Recording:**
   * Remove `MeetingRecorderToolbarButton()` from `ChatView.swift:185`.
   * Normalize `MeetingRecorderToolbarButton` (`MeetingRecorderViews.swift:29-63`) to `28pt` height using `.appleIcon` (idle) / `28pt` active red capsule (recording).
   * Add compact active-recording indicator beside `ShowSidebarItem` (`WindowChrome.swift:117-130`) shown **only** when `sidebarHidden && recorder.isRecording`.
   * Remove duplicate `QuickVoiceMemoPopoverSection` from `MeetingRecorderPopoverView` (`MeetingRecorderViews.swift:134, 656-795`); wire `QuickVoiceMemoComposerControl` into `GroupChatView` composer as well.
3. **Unify Terminal Controls:**
   * Create a single `ChatTerminalMenuButton` (`28pt` `.appleSecondary` split/menu button) for `ChatView`, `GroupChatView`, `HerdrHelperView`, and `NativeSessionView` (primary click = docked preview; menu = Preview / Interactive Terminal… / Floating Window / All Fleet Terminals…).
   * Remove `SidebarView.swift:175-180` (bottom-left terminal icon), `ChatTerminalPreviewButton` (`eye`), `GroupMembersView.swift:30-34`, and `InfoPanel.swift:61-82`.
   * Add `AppCommand.liveTerminals` (`⌥⌘T`) in `AppCommands.swift` and wire it into `CommandPaletteView` (`⌘K`) and `View` menu.
4. **Eliminate Orphan Bottom-Right Gear & Inspector Footer:**
   * Delete `InfoPanel.panelActions` (`InfoPanel.swift:52-53, 59-86`).
   * Add explicit `Edit…` (`pencil`, `24pt` `.appleGhost`) button to `InfoPanel.identity` (`InfoPanel.swift:149-166`).
5. **Normalize Bar Heights & Retire Legacy Bezels:**
   * Normalize `SidebarMetrics.roundButton` (`32pt` → `28pt`), `SidebarMetrics.topRow` (`32pt` → `36pt`), `SidebarMetrics.bottomBar` (`56pt` → `48pt`).
   * Normalize `ChatModelButton` to `28pt` single-line pill; migrate `ShowDetailsItem`, `CloseDetailsItem`, `HideSidebarButton`, `ShowSidebarItem`, `missionButton`, `ComposerView` secondary row (`24pt`), and `WorkspaceTerminals` docked header (`54pt`) from `.bordered`/`.plain` to `.appleSecondary` / `.appleIcon`.
   * Give `WorkspaceActivityView(attentionOnly: true)` a standard `54pt` `windowDragStrip` header with `ShowSidebarItem()`.

### Phase 2 — Adaptive Inspector Tab Bar & Unified Group Inspector (~1 day)

1. Implement pure `AdaptiveTabBarPlanner` + SwiftUI `Layout` (`AdaptiveInfoTabBar`) in `Sources/AgentApp/Views/InfoPanelTabs.swift`, replacing `tabs.prefix(3)` and `tabs.dropFirst(3)`.
2. Normalize `InfoTabBar` segmented track and `MoreInfoSections` button to exact `28pt` height (matching `CloseDetailsItem`), with active-tab highlight when the selected tab is inside overflow and dynamic overflow `help` text.
3. Migrate `GroupInfoPanel` (`Sources/AgentApp/Views/GroupMembersView.swift`) to use the shared `InfoTabBar` (`[Members, Todos]`), deleting its custom `groupTabBar`.
4. Add unit tests (`Tests/AgentAppTests/AdaptiveTabBarTests.swift`) verifying tab packing at `256pt`, `320pt`, `390pt`, `460pt`, `580pt`, and `680pt`, plus selected-in-overflow state and minimum fallback.

### Phase 3 — Visual Polish, Chrome Probes & Automated Regression Gates (~1 day)

1. Extend `ChromeProbes` and `Tests/AgentAppTests/ChromeSmokeTests.swift` to assert:
   * **Height parity:** All sibling controls in `sidebar_row`, `chat_header`, and `details_header` match `28pt ± 0.5pt`, and `chat_header.height == details_header.height == 54pt`.
   * **Zero duplicate chrome triggers:** Exactly 1 `meeting.recorder.button`, at most 1 terminal trigger in the main window (`chat.terminal`), and 0 bottom-right `gearshape` buttons.
   * **Inspector tab adaptation:** Widening the inspector from `256pt` to `600pt` increases inline visible tabs and hides `"More"` when all tabs fit.
2. Add a lightweight lint/unit check guarding core chrome files (`WindowChrome.swift`, `SidebarView.swift`, `ChatView.swift`, `GroupChatView.swift`, `ComposerView.swift`, `InfoPanel.swift`, `InfoPanelTabs.swift`) against re-introducing `.buttonStyle(.bordered)` / `.buttonStyle(.borderedProminent)`.
3. Capture before/after light & dark renders via `HeadlessPolishShots` (both Liquid Glass and `SWARMHUB_NO_GLASS=1`) and verify every bar visually before release.

---

## 10. One Frame, Places and Sheets (round 1)

`Sources/AgentApp/Views/AppFrame.swift` holds the shared header, close, back, refresh, search field and the loading, empty and failed states. Whoever presents a view sets `framePresentation` (`place`, `sheet` or `page`); the view itself is the same in all three. This section takes precedence over §3 and §7.2 where they name a sheet for Todos or a Settings pane for Integrations.

**A place** (`WorkspacePlace`) stands in the chat's room beside the chat list: it is browsed, kept open and left by choosing a chat. **A sheet** is one task that is finished or cancelled. **A window** is watched beside the chat.

| Surface | Decision | Why |
|---|---|---|
| Todos, Message board, Integrations | Place (done), each with its own row in the sidebar | Lists that are read and returned to; a sheet blocked the chats they are about |
| Activity | Place (done) | The same rows as the Inbox; opened from the Navigate menu, ⌘K and the context menu of the Settings row |
| New bot, Bot editor, New group, Mission | Sheet, next | One form with Save or Cancel; header from the frame, one footer: Cancel then the main button |
| Import template, Import from Grok Bot | Sheet, next | One task with an end; same header and footer |
| Sign-in to an AI | Sheet (done) | One task with an end; page and code as controls, its terminal behind Show details |
| Quick switcher | Stays as it is | A momentary panel with no header |
| Live terminals, Browser Box | Window | Watched beside the chat; take the frame's header buttons |
| Keyboard Shortcuts | Window, next | Kept open while working; gets the frame's search |
| Settings | Window (done) | A Mac app's own window; every pane has the frame's header; each part of Servers is one subject |
| First run | Window (done) | Uses the frame as `page`: two steps, this Mac and one AI; a server is one link away. What is agreed to is never folded |
