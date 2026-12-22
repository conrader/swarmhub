import AppKit
import SwiftUI
import UniformTypeIdentifiers

struct SettingsPersonSection: View {
    @EnvironmentObject private var store: AppStore
    var body: some View {
        // One server: the settings of THE server.
        let server = store.theHerdrServer
        SettingsSectionCard(title: "Time zone & location") {
            Editor(server: server, model: store.personSettings(for: server)).id(server.place + server.id + server.address)
        }
    }

    private struct Editor: View {
        @EnvironmentObject private var store: AppStore
        let server: HerdrServer
        @ObservedObject var model: HerdrPersonSettings
        @State private var city = ""
        @State private var region = ""
        @State private var country = ""
        @State private var exportError = false
        private static let zones = Set(TimeZone.knownTimeZoneIdentifiers).union(["UTC"])

        var body: some View {
            VStack(alignment: .leading, spacing: 0) {
                SettingsControlRow(title: "Follow this Mac’s time zone") {
                    Toggle("Follow this Mac’s time zone", isOn: Binding(get: { model.preferences.followsMac }, set: model.followMac))
                        .labelsHidden()
                        .toggleStyle(.appleSwitch)
                        .accessibilityLabel("Follow this Mac’s time zone")
                }

                SettingsRowDivider()

                SettingsControlRow(title: "Time zone") {
                    Picker("Time zone", selection: Binding(get: { model.zone }, set: model.pin)) {
                        ForEach(Self.zones.union([model.zone]).sorted(), id: \.self) { Text($0).tag($0) }
                    }
                    .labelsHidden()
                    .pickerStyle(.menu)
                    .frame(maxWidth: 260, alignment: .trailing)
                    .disabled(model.preferences.followsMac)
                    .accessibilityLabel("Time zone")
                }

                SettingsRowDivider()

                SettingsControlRow(
                    title: "Use this Mac’s location",
                    detail: "Shares the approximate city, region, and country with this workspace’s bots."
                ) {
                    Toggle("Use this Mac’s location", isOn: Binding(get: { model.preferences.usesDeviceLocation }, set: model.useDeviceLocation))
                        .labelsHidden()
                        .toggleStyle(.appleSwitch)
                        .accessibilityLabel("Use this Mac’s location")
                }

                if model.preferences.usesDeviceLocation {
                    if let label = model.profile.location?.label {
                        HStack(spacing: 6) {
                            Image(systemName: "location.fill")
                                .font(.caption)
                                .foregroundStyle(.tint)
                                .accessibilityHidden(true)
                            Text(label)
                                .font(.callout)
                                .foregroundStyle(AppColor.secondaryText)
                        }
                        .padding(.top, 8)
                    }
                } else {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack(spacing: 8) {
                            TextField("City", text: $city)
                                .textFieldStyle(.roundedBorder)
                            TextField("Region (optional)", text: $region)
                                .textFieldStyle(.roundedBorder)
                            TextField("Country (optional)", text: $country)
                                .textFieldStyle(.roundedBorder)
                        }
                        HStack(spacing: 8) {
                            Button("Save location") { model.save(PersonPlace.manual(city: city, region: region, country: country)) }
                                .buttonStyle(.appleProminent)
                                .controlSize(.small)
                                .disabled(city.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                            if model.profile.location != nil {
                                Button("Clear location") { model.save(nil) }
                                    .buttonStyle(.appleSecondary)
                                    .controlSize(.small)
                            }
                        }
                    }
                    .padding(.top, 10)
                }

                if let status = model.status {
                    Text(status)
                        .font(.callout)
                        .foregroundStyle(AppColor.secondaryText)
                        .padding(.top, 8)
                }

                SettingsRowDivider()

                SettingsControlRow(
                    title: "Person profile",
                    detail: exportError ? "Couldn’t export this profile." : "Export your saved time zone and location profile as JSON."
                ) {
                    Button("Export profile…", action: exportProfile)
                        .buttonStyle(.appleSecondary)
                        .controlSize(.small)
                        .disabled(model.profile.updatedAt == nil)
                }
            }
            .onAppear { model.read() }
            .onChange(of: model.profile.location, initial: true) { _, place in
                city = place?.city ?? ""
                region = place?.region ?? ""
                country = place?.country ?? ""
            }
        }

        private func exportProfile() {
            let panel = NSSavePanel()
            panel.nameFieldStringValue = "SwarmHub Person Profile.json"
            panel.allowedContentTypes = [.json]
            panel.begin { answer in
                guard answer == .OK, let url = panel.url else { return }
                Task { @MainActor in
                    do {
                        let profile = try await store.herdrClient(for: server).exportPersonProfile()
                        try profile.write(to: url, options: .atomic)
                        exportError = false
                    } catch { exportError = true }
                }
            }
        }
    }
}
