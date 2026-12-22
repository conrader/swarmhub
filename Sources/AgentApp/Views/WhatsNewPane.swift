import SwiftUI

struct ReleaseNote: Identifiable {
    let version: SemanticVersion
    let body: String
    var id: String { version.description }

    static let bundled: [ReleaseNote] = {
        let executable = URL(fileURLWithPath: CommandLine.arguments[0]).deletingLastPathComponent()
        var roots = [Bundle.main.resourceURL, executable.appending(path: "AgentApp.resources")].compactMap { $0 }
        #if SWIFT_PACKAGE
        if Bundle.main.bundleURL.pathExtension != "app", let resources = Bundle.module.resourceURL { roots.append(resources) }
        #endif
        for root in roots {
            guard let files = try? FileManager.default.contentsOfDirectory(at: root.appending(path: "releases"), includingPropertiesForKeys: nil) else { continue }
            let notes = files.compactMap { file -> ReleaseNote? in
                guard file.pathExtension == "md", let version = SemanticVersion(file.deletingPathExtension().lastPathComponent),
                      let text = try? String(contentsOf: file, encoding: .utf8) else { return nil }
                let lines = text.components(separatedBy: .newlines)
                let body = lines.first?.hasPrefix("# SwarmHub ") == true ? lines.dropFirst().joined(separator: "\n") : text
                return ReleaseNote(version: version, body: body.trimmingCharacters(in: .whitespacesAndNewlines))
            }
            if !notes.isEmpty { return notes.sorted { $0.version > $1.version } }
        }
        return []
    }()
}

struct WhatsNewPane: View {
    @State private var expanded = Set(ReleaseNote.bundled.prefix(1).map(\.id))
    private let installed = SemanticVersion(AppBuildInfo.current().version)
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        SettingsPageContainer(
            title: SettingsLayout.Pane.whatsNew.rawValue,
            subtitle: "Release history and highlights included in this build.",
            symbol: SettingsLayout.Pane.whatsNew.icon,
            colour: SettingsLayout.Pane.whatsNew.colour
        ) {
            if ReleaseNote.bundled.isEmpty {
                SettingsSectionCard {
                    EmptyNote(
                        symbol: "newspaper",
                        title: "Release notes are unavailable in this build.",
                        colour: AppColor.clay
                    )
                }
            } else {
                VStack(alignment: .leading, spacing: 12) {
                    ForEach(ReleaseNote.bundled) { note in
                        let isOpen = expanded.contains(note.id)
                        SettingsSectionCard {
                            VStack(alignment: .leading, spacing: 0) {
                                Button {
                                    withAnimation(reduceMotion ? nil : .easeInOut(duration: 0.16)) {
                                        if isOpen { expanded.remove(note.id) } else { expanded.insert(note.id) }
                                    }
                                } label: {
                                    HStack(spacing: 10) {
                                        Image(systemName: "chevron.right")
                                            .font(.system(size: 11, weight: .semibold))
                                            .foregroundStyle(.secondary)
                                            .rotationEffect(.degrees(isOpen ? 90 : 0))
                                            .frame(width: 12)
                                            .accessibilityHidden(true)
                                        Text("Version \(note.id)")
                                            .font(.headline)
                                        if installed == note.version {
                                            FactChip(text: "Installed", tone: .good)
                                        }
                                        Spacer(minLength: 0)
                                    }
                                    .contentShape(Rectangle())
                                }
                                .buttonStyle(.plain)

                                if isOpen {
                                    SettingsRowDivider()
                                    VStack(alignment: .leading, spacing: 8) {
                                        ForEach(Array(note.body.components(separatedBy: "\n").filter { !$0.isEmpty }.enumerated()), id: \.offset) { _, line in
                                            Text((try? AttributedString(markdown: line.hasPrefix("- ") ? "• " + line.dropFirst(2) : line,
                                                                        options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace))) ?? AttributedString(line))
                                                .font(.callout)
                                                .fixedSize(horizontal: false, vertical: true)
                                                .textSelection(.enabled)
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
