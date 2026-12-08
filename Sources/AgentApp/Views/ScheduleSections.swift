import SwiftUI

enum ScheduleSource { case routines, checkins, triggers }

struct ScheduleSections: View {
    @ObservedObject var bot: Bot
    let server: HerdrServer
    @State private var failures: [ScheduleSource: String] = [:]
    @State private var refresh = 0

    static func connection(_ error: Error) -> String? {
        if TransientNetwork.isTransient(error) { return error.localizedDescription }
        switch error {
        case HerdrClient.Failure.unauthorized, HerdrClient.Failure.refusedHost:
            return error.localizedDescription
        case HerdrClient.Failure.http(let code, _) where TransientNetwork.gatewayStatuses.contains(code):
            return error.localizedDescription
        default: return nil
        }
    }

    var body: some View {
        let shared = failures[.triggers].flatMap { reason in
            failures[.routines] == reason || failures[.checkins] == reason ? reason : nil
        }
        VStack(alignment: .leading, spacing: 14) {
            if let shared {
                StatusCard(kind: .warning, title: "Server connection unavailable", detail: shared, inInspector: true) {
                    VStack(alignment: .leading) {
                        SettingsPaneButton(title: "Open Server Settings", pane: .servers)
                        Button("Retry all") { refresh += 1 }
                    }
                }
            }
            HerdrRoutinesPanel(bot: bot, server: server, inInspector: true,
                               sharedListError: shared == failures[.routines] ? shared : nil,
                               sharedCheckinError: shared == failures[.checkins] ? shared : nil,
                               refreshAll: refresh, reportConnection: report)
            Divider()
            HerdrTriggersPanel(bot: bot, server: server, inInspector: true, collapsible: true, sharedError: shared, refreshAll: refresh, reportConnection: report)
        }
    }

    private func report(_ source: ScheduleSource, _ problem: String?) {
        failures[source] = problem
    }
}
