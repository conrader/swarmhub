# SwarmHub for iPhone

<picture>
  <source media="(max-width: 600px)" srcset="assets/readme-hero-mobile.svg">
  <img src="assets/readme-hero.svg" alt="SwarmHub for iPhone" width="1280">
</picture>

A native SwiftUI app for the same workspace server as SwarmHub for Mac. It shows your bots, lets you read and continue their chats, answer their question cards, see each bot's mission, and allow or deny the tool actions agents are waiting on.

It is a companion to the Mac app, not a replacement: you can create a bot here and change its name, avatar and model, and the rest is configured on the Mac. iOS 18 or later, iPhone and iPad.

## What it does

| Screen | |
| --- | --- |
| **Bots** | The same list as the Mac's sidebar: Pinned, the Mac's sections in its order (folded ones folded; a tap folds or opens one on the phone), then the rest, newest conversation first. Each bot shows its avatar as the Mac draws it, the main-bot star, whether it is working or waiting for you, its last line and when it was, and its unread count. Running helpers, and those that finished in the last five minutes, are listed under their bot; a workspace helper opens its conversation read-only. **+** creates a bot, with an avatar no other bot has. Pins and sections are arranged on the Mac; a server too old to keep them shows the bots newest first. |
| **Chat** | The bot's newest session, each line with its time and a line for each new day: what you wrote and what it answered, with the workspace's own steps (mission cycles, messages passed on from other bots) as short lines between. Earlier pages load on request. A `choices` card in a reply answers with a tap. Type `@` to pick another bot by name, as on the Mac. Sending types the message into the bot's running agent, or starts its agent the way the Mac app does. Your messages carry the bot's color, as on the Mac. Tap the bot's name at the top to change its name or avatar, which the Mac then shows too; **More** also has its model, mission and rules. |
| **Mission** | The bot's lasting direction, its rhythm, numbers and journal. Pause, resume, or run a cycle now. Missions are set on the Mac. |
| **Approvals** | Tool actions an agent is waiting on, with their command or arguments. Allow or Deny. They expire on the server within a minute, so the tab refreshes every few seconds. |
| **Settings** | The server address and version. Disconnect removes the address and token from this iPhone. |

## Install it on your iPhone

The app isn't on the App Store and has no public TestFlight link yet, so you build it from source. You need a Mac with Xcode 26 or later, an iPhone or iPad with iOS 18 or later, and an Apple Account. A free one works.

1. Get the source and open the project:
   ```sh
   git clone https://github.com/conrader/swarmhub.git
   open swarmhub/Apps/iOS/SwarmHub.xcodeproj
   ```
2. In Xcode, select the **SwarmHub** project, then the **SwarmHub** target, and open **Signing & Capabilities**. Choose your own **Team**, and change **Bundle Identifier** to one of your own, such as `com.yourname.swarmhub`: the one in the project belongs to its author's account.
3. Connect the iPhone with a cable, choose it as the run destination, and press **Run** (`⌘R`). The first time, iOS asks for two things: turn on **Settings → Privacy & Security → Developer Mode**, and trust your certificate in **Settings → General → VPN & Device Management**.
4. Connect the app to your server, as below.

An app signed with a free Apple Account stops opening after seven days. Press **Run** again to renew it.

**Without Xcode** there is no supported way to chat with your bots from the iPhone yet. The browser workspace doesn't open over Tailscale: the server refuses browsers there (see [Remote native clients](../../HerdrWorkspace/README.md#remote-native-clients)). You can still get alerts through the ntfy app; see [Alerts to an address](../../HerdrWorkspace/README.md#alerts-to-an-address), or enter the address on the Mac in **Settings → Servers → Alerts when SwarmHub is closed**.

## Connect

The workspace server listens only on its own machine (`127.0.0.1:8787`). The phone reaches it through Tailscale, without making it public. For this Mac or a server connected over SSH, **Settings → Servers → Enable iPhone access** on the Mac does steps 1 and 2 for you.

1. On the server, put the workspace on your tailnet only:
   ```sh
   tailscale serve --bg --https=8444 http://127.0.0.1:8787
   ```
   Use `tailscale serve`, not Funnel: Funnel would make the workspace reachable from the internet with only the token protecting it.
2. Allow that address for native clients, in the workspace service's environment, then restart the service:
   ```sh
   SWARMHUB_REMOTE_HOSTS=yourserver.your-tailnet.ts.net:8444
   ```
   Requests on that address must carry the access token and no browser `Origin`, so a web page can't use it, and the browser workspace itself stays on loopback. See [Remote native clients](../../HerdrWorkspace/README.md#remote-native-clients).
3. On the Mac, open **Settings → Servers → Connect your iPhone → Show QR code**. On the iPhone, turn Tailscale on and scan the code, either in SwarmHub (**Scan the QR code from your Mac**) or with the Camera app, which opens SwarmHub. The code is `swarmhub://connect?v=1&address=…&token=…`; it holds the access key, so the Mac hides it again after two minutes.

   Without the Mac, enter `https://yourserver.your-tailnet.ts.net:8444` and the server's `SWARMHUB_ACCESS_TOKEN` by hand. Either way the token is kept in the iPhone Keychain, on this device only.

## Build and test

Open `SwarmHub.xcodeproj` in Xcode 26 or later. The project uses folder-synchronized groups: a file added to `SwarmHub/` or `SwarmHubTests/` is part of the target without editing the project. The avatars come from the vendored BotAvatarsKit (`Vendor/BotAvatarsKit`, a local package) and the Mac app's mark mapping (`Sources/AgentApp/Avatars/Shared`, a second synchronized group), so the phone draws the same marks as the Mac.

```sh
xcodebuild -project SwarmHub.xcodeproj -scheme SwarmHub -destination 'platform=iOS Simulator,name=iPhone 16' test
```

`SwarmHubTests/LiveServerTests.swift` also runs against a real server when you pass `TEST_RUNNER_SWARMHUB_IT_ADDRESS`, `TEST_RUNNER_SWARMHUB_IT_TOKEN` and `TEST_RUNNER_SWARMHUB_IT_BOT` (a bot whose agent answers) to `xcodebuild test`. It connects, lists the bots, sends a message and waits for the reply. The workspace demo (`HerdrWorkspace/dev/preview.py`) is a model-free server to run it against.

Debug builds take `-ServerAddress URL -ServerToken HEX [-OpenBot NAME]` as launch arguments, for simulator screenshots without typing. Release builds ignore them.

## Not yet

- No push notifications: the app refreshes while it is open.
- One session per bot: the newest. Older sessions are on the Mac.
- No attachments, file previews, groups, goals or bot settings. Helpers are shown but not steered.
- Pins and sections are arranged on the Mac only.
- An agent started from the phone gets the bot's instructions but not the Mac app's extra notes (card formats and similar). A bot started from the Mac has them.

The `design/` folder holds screen drawings made in October 2026 for an earlier server model. Use them for layout and tone only.
