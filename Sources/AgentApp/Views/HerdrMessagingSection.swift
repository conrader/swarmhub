import SwiftUI

struct HerdrMessagingSection: View {
    @EnvironmentObject private var store: AppStore
    @ObservedObject var bot: Bot

    @Binding var fields: BotEditorFields

    var body: some View {
        if store.supportsSleep(bot) {
            SettingSwitch(title: "Sleeping", detail: "Pause autonomous activity and peer messages. You can still send direct messages.",
                          symbol: "moon.zzz", colour: AppColor.sky, isOn: $fields.permissions.sleeping)
                .disabled(store.sleepChanges.contains(bot.id))
        }
        SettingSwitch(title: "Other bots can message it", detail: Self.caption(bot: bot.name, server: store.herdrServer(for: bot).name, takes: fields.permissions.messages),
                      symbol: "bubble.left.and.bubble.right.fill", colour: AppColor.sky, isOn: $fields.permissions.messages)
        SettingSwitch(title: "Takes initiative", detail: "Run planned check-ins. The main bot can also offer help when work needs attention.",
                      symbol: "clock", colour: AppColor.sky, isOn: $fields.permissions.initiative)
    }

    /// What the switch means, in the words of the state it is in.
    nonisolated static func caption(bot: String, server: String, takes: Bool) -> String {
        let how = "Your bots on \(server) can ask each other for help. You can read everything they say in both chats."
        return takes ? how + ""
            : "Off: other bots cannot write to \(bot). \(bot) can still write to them." + how
    }
}
