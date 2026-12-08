import AppKit
import SwiftUI

@MainActor final class BrowserBoxKeysModel: ObservableObject {
    @Published private(set) var passkeys: [HerdrClient.BrowserBoxPasskey] = []
    @Published private(set) var totp: [HerdrClient.BrowserBoxTotp] = []
    @Published private(set) var codes: [String: HerdrClient.BrowserBoxTotpCode] = [:]
    @Published private(set) var expiresAt: [String: Date] = [:]
    @Published private(set) var loading = false
    @Published private(set) var busy = false
    @Published private(set) var copiedID: String?
    @Published var problem: String?
    @Published var notice: String?

    let bot: UUID
    let client: @MainActor () throws -> HerdrClient

    init(bot: UUID, client: @escaping @MainActor () throws -> HerdrClient) {
        self.bot = bot
        self.client = client
    }

    func refresh() async {
        loading = true
        problem = nil
        defer { loading = false }
        do {
            let c = try client()
            let keys = try await c.browserBoxKeys(bot: bot)
            passkeys = keys.passkeys
            totp = keys.totp
            await refreshAllCodes()
        } catch {
            problem = error.localizedDescription
        }
    }

    func refreshAllCodes() async {
        guard !totp.isEmpty else {
            codes = [:]
            expiresAt = [:]
            return
        }
        guard let c = try? client() else { return }
        for entry in totp {
            if let code = try? await c.browserBoxTotpCode(bot: bot, totpId: entry.id) {
                codes[entry.id] = code
                expiresAt[entry.id] = Date().addingTimeInterval(TimeInterval(max(1, code.secondsRemaining)))
            }
        }
    }

    func tick(now: Date) async {
        guard !totp.isEmpty else { return }
        var needsFetch = false
        for entry in totp {
            guard let expiry = expiresAt[entry.id] else {
                needsFetch = true
                break
            }
            if expiry <= now {
                needsFetch = true
                break
            }
        }
        if needsFetch {
            await refreshAllCodes()
        }
    }

    func secondsRemaining(for entry: HerdrClient.BrowserBoxTotp, at now: Date) -> Int {
        guard let expiry = expiresAt[entry.id] else { return entry.period }
        return max(1, Int(ceil(expiry.timeIntervalSince(now))))
    }

    func deletePasskey(_ passkey: HerdrClient.BrowserBoxPasskey) async {
        busy = true
        problem = nil
        notice = nil
        defer { busy = false }
        do {
            try await client().deleteBrowserBoxPasskey(bot: bot, credentialId: passkey.id)
            passkeys.removeAll { $0.id == passkey.id }
            notice = "Deleted passkey for \(passkey.rpId)."
        } catch {
            problem = error.localizedDescription
        }
    }

    func addTotpUri(_ uri: String) async -> Bool {
        busy = true
        problem = nil
        notice = nil
        defer { busy = false }
        do {
            let added = try await client().addBrowserBoxTotpUri(bot: bot, uri: uri)
            totp.append(added)
            await refreshAllCodes()
            notice = "Added 2FA key for \(added.issuer)."
            return true
        } catch {
            problem = error.localizedDescription
            return false
        }
    }

    func addTotpManual(
        issuer: String,
        account: String,
        secret: String,
        digits: Int,
        period: Int,
        algorithm: HerdrClient.BrowserBoxTotpAlgorithm
    ) async -> Bool {
        busy = true
        problem = nil
        notice = nil
        defer { busy = false }
        do {
            let added = try await client().addBrowserBoxTotp(
                bot: bot,
                issuer: issuer,
                account: account,
                secret: secret,
                digits: digits,
                period: period,
                algorithm: algorithm
            )
            totp.append(added)
            await refreshAllCodes()
            notice = "Added 2FA key for \(added.issuer)."
            return true
        } catch {
            problem = error.localizedDescription
            return false
        }
    }

    func deleteTotp(_ entry: HerdrClient.BrowserBoxTotp) async {
        busy = true
        problem = nil
        notice = nil
        defer { busy = false }
        do {
            try await client().deleteBrowserBoxTotp(bot: bot, totpId: entry.id)
            totp.removeAll { $0.id == entry.id }
            codes.removeValue(forKey: entry.id)
            expiresAt.removeValue(forKey: entry.id)
            notice = "Deleted 2FA key for \(entry.issuer)."
        } catch {
            problem = error.localizedDescription
        }
    }

    func copyCode(_ entry: HerdrClient.BrowserBoxTotp) {
        guard let code = codes[entry.id]?.code else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(code, forType: .string)
        copiedID = entry.id
        Task { [weak self] in
            try? await Task.sleep(for: .seconds(1.5))
            if self?.copiedID == entry.id {
                self?.copiedID = nil
            }
        }
    }

    func typeCode(_ entry: HerdrClient.BrowserBoxTotp) async {
        busy = true
        problem = nil
        notice = nil
        defer { busy = false }
        do {
            try await client().typeBrowserBoxTotpCode(bot: bot, totpId: entry.id)
            notice = "Typed 2FA code for \(entry.issuer) into Chrome."
        } catch {
            problem = error.localizedDescription
        }
    }
}

struct BrowserBoxKeysSheet: View {
    let botName: String
    @ObservedObject var model: BrowserBoxModel
    let close: () -> Void

    @StateObject private var keys: BrowserBoxKeysModel
    @State private var showAddForm = false
    @State private var useUriMode = true
    @State private var otpauthUri = ""
    @State private var issuer = ""
    @State private var account = ""
    @State private var secret = ""
    @State private var digits = 6
    @State private var period = 30
    @State private var algorithm: HerdrClient.BrowserBoxTotpAlgorithm = .sha1
    @State private var now = Date()

    init(botName: String, model: BrowserBoxModel, close: @escaping () -> Void) {
        self.botName = botName
        self.model = model
        self.close = close
        _keys = StateObject(wrappedValue: BrowserBoxKeysModel(bot: model.bot, client: model.client))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(spacing: 10) {
                SymbolTile(symbol: "key.viewfinder", colour: AppColor.sky, size: 28)
                VStack(alignment: .leading, spacing: 1) {
                    Text("Passkeys & 2FA").font(.headline)
                    Text("\(botName) · Browser Box").font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                Button {
                    Task { await keys.refresh() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                }
                .buttonStyle(.appleGhost)
                .controlSize(.small)
                .disabled(keys.loading || keys.busy)
                .help("Refresh passkeys and 2FA keys")

                Button("Done") { close() }
                    .buttonStyle(.appleProminent)
                    .controlSize(.small)
                    .keyboardShortcut(.cancelAction)
            }

            if let problem = keys.problem {
                Label(problem, systemImage: "exclamationmark.circle.fill")
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let notice = keys.notice {
                Label(notice, systemImage: "checkmark.circle.fill")
                    .font(.caption)
                    .foregroundStyle(AppColor.good)
            }

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    passkeysSection
                    totpSection
                }
            }
        }
        .padding(18)
        .frame(width: 560, height: 560)
        .task {
            await keys.refresh()
            while !Task.isCancelled {
                do {
                    try await Task.sleep(for: .seconds(1))
                } catch {
                    break
                }
                guard !Task.isCancelled else { break }
                let tickNow = Date()
                now = tickNow
                await keys.tick(now: tickNow)
            }
        }
    }

    private var passkeysSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Label("Passkeys (WebAuthn)", systemImage: "person.badge.key.fill")
                    .font(.callout.weight(.semibold))
                Spacer()
                if keys.loading {
                    ProgressView().controlSize(.small)
                }
            }

            HStack(spacing: 8) {
                Image(systemName: "checkmark.shield.fill")
                    .foregroundStyle(AppColor.good)
                VStack(alignment: .leading, spacing: 2) {
                    Text("Persistent Virtual Authenticator active")
                        .font(.caption.weight(.medium))
                    Text("New passkeys created in this Browser Box are saved automatically and survive restarts.")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(10)
            .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))

            if keys.passkeys.isEmpty && !keys.loading {
                Text("No passkeys saved yet. Sign up or register a passkey on any site in Browser Box and it will appear here.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            } else {
                VStack(spacing: 6) {
                    ForEach(keys.passkeys) { passkey in
                        HStack(spacing: 10) {
                            Image(systemName: "key.fill")
                                .foregroundStyle(.secondary)
                                .frame(width: 16)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(passkey.rpId)
                                    .font(.callout.weight(.medium))
                                HStack(spacing: 6) {
                                    if let user = passkey.userName, !user.isEmpty {
                                        Text(user)
                                    }
                                    Text("\(passkey.signCount) \(passkey.signCount == 1 ? "use" : "uses")")
                                    if let lastUsed = passkey.lastUsedAt {
                                        Text("· Last used \(lastUsed.formatted(date: .abbreviated, time: .shortened))")
                                    } else {
                                        Text("· Created \(passkey.createdAt.formatted(date: .abbreviated, time: .shortened))")
                                    }
                                }
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                            }
                            Spacer()
                            Button {
                                Task { await keys.deletePasskey(passkey) }
                            } label: {
                                Image(systemName: "trash")
                            }
                            .buttonStyle(.appleGhost)
                            .controlSize(.small)
                            .disabled(keys.busy)
                            .help("Delete passkey for \(passkey.rpId)")
                            .accessibilityLabel("Delete passkey for \(passkey.rpId)")
                        }
                        .padding(.vertical, 4)
                    }
                }
            }
        }
        .appleCard(padding: 12)
    }

    private var totpSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Label("2FA Codes (TOTP)", systemImage: "lock.rotation")
                    .font(.callout.weight(.semibold))
                Spacer()
                Button {
                    withAnimation(.easeInOut(duration: 0.15)) {
                        showAddForm.toggle()
                    }
                } label: {
                    Label(showAddForm ? "Close" : "Add 2FA key", systemImage: showAddForm ? "xmark" : "plus")
                }
                .buttonStyle(.appleSecondary)
                .controlSize(.small)
            }

            if showAddForm {
                addTotpForm
            }

            if keys.totp.isEmpty && !keys.loading {
                Text("No 2FA keys configured yet. Add an otpauth:// URI or Base32 secret to generate live 6-digit codes.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            } else {
                VStack(spacing: 8) {
                    ForEach(keys.totp) { entry in
                        let remaining = keys.secondsRemaining(for: entry, at: now)
                        let codeText = Self.formattedCode(keys.codes[entry.id]?.code ?? String(repeating: "•", count: entry.digits))
                        let expiringSoon = remaining <= 5
                        HStack(spacing: 10) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(entry.issuer)
                                    .font(.callout.weight(.medium))
                                if !entry.account.isEmpty {
                                    Text(entry.account)
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }
                            }
                            Spacer(minLength: 8)
                            Text(codeText)
                                .font(.system(.title3, design: .monospaced).weight(.semibold))
                                .foregroundStyle(expiringSoon ? AppColor.caution : .primary)
                                .textSelection(.enabled)

                            Text("\(remaining)s")
                                .font(.caption.monospacedDigit().weight(.medium))
                                .foregroundStyle(expiringSoon ? AppColor.caution : .secondary)
                                .frame(width: 28, alignment: .trailing)

                            Button {
                                keys.copyCode(entry)
                            } label: {
                                Label(keys.copiedID == entry.id ? "Copied" : "Copy", systemImage: keys.copiedID == entry.id ? "checkmark" : "doc.on.doc")
                            }
                            .buttonStyle(.appleSecondary)
                            .controlSize(.small)
                            .disabled(keys.codes[entry.id] == nil)

                            if model.state == .running {
                                Button {
                                    Task { await keys.typeCode(entry) }
                                } label: {
                                    Image(systemName: "keyboard")
                                }
                                .buttonStyle(.appleGhost)
                                .controlSize(.small)
                                .disabled(keys.busy || keys.codes[entry.id] == nil)
                                .help("Type code into focused Browser Box input")
                                .accessibilityLabel("Type code for \(entry.issuer)")
                            }

                            Button {
                                Task { await keys.deleteTotp(entry) }
                            } label: {
                                Image(systemName: "trash")
                            }
                            .buttonStyle(.appleGhost)
                            .controlSize(.small)
                            .disabled(keys.busy)
                            .help("Delete 2FA key for \(entry.issuer)")
                            .accessibilityLabel("Delete 2FA key for \(entry.issuer)")
                        }
                        .padding(.vertical, 4)
                    }
                }
            }
        }
        .appleCard(padding: 12)
    }

    private var addTotpForm: some View {
        VStack(alignment: .leading, spacing: 10) {
            Picker("Format", selection: $useUriMode) {
                Text("otpauth:// URI").tag(true)
                Text("Base32 secret").tag(false)
            }
            .pickerStyle(.segmented)
            .controlSize(.small)

            if useUriMode {
                TextField("otpauth://totp/Issuer:account?secret=...", text: $otpauthUri)
                    .textFieldStyle(.roundedBorder)
                    .font(.callout)
            } else {
                HStack(spacing: 8) {
                    TextField("Issuer (e.g. GitHub)", text: $issuer)
                        .textFieldStyle(.roundedBorder)
                    TextField("Account (optional)", text: $account)
                        .textFieldStyle(.roundedBorder)
                }
                SecureField("Base32 secret (e.g. JBSW Y3DP EHPK 3PXP)", text: $secret)
                    .textFieldStyle(.roundedBorder)
                HStack(spacing: 8) {
                    Picker("Digits", selection: $digits) {
                        Text("6 digits").tag(6)
                        Text("8 digits").tag(8)
                    }
                    .frame(width: 120)
                    Picker("Algorithm", selection: $algorithm) {
                        ForEach(HerdrClient.BrowserBoxTotpAlgorithm.allCases, id: \.self) { alg in
                            Text(alg.label).tag(alg)
                        }
                    }
                    .frame(width: 140)
                    Stepper("Period: \(period)s", value: $period, in: 10...120, step: 5)
                        .font(.caption)
                }
                .controlSize(.small)
            }

            HStack {
                Spacer()
                Button("Cancel") {
                    clearForm()
                    showAddForm = false
                }
                .buttonStyle(.appleSecondary)
                .controlSize(.small)

                Button("Save 2FA key") {
                    Task {
                        let ok: Bool
                        if useUriMode {
                            ok = await keys.addTotpUri(otpauthUri)
                        } else {
                            ok = await keys.addTotpManual(
                                issuer: issuer,
                                account: account,
                                secret: secret,
                                digits: digits,
                                period: period,
                                algorithm: algorithm
                            )
                        }
                        if ok {
                            clearForm()
                            showAddForm = false
                        }
                    }
                }
                .buttonStyle(.appleProminent)
                .controlSize(.small)
                .disabled(keys.busy || (useUriMode ? otpauthUri.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty : secret.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty))
            }
        }
        .padding(10)
        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
    }

    private func clearForm() {
        otpauthUri = ""
        issuer = ""
        account = ""
        secret = ""
        digits = 6
        period = 30
        algorithm = .sha1
    }

    nonisolated static func formattedCode(_ raw: String) -> String {
        guard raw.count == 6 || raw.count == 8 else { return raw }
        let mid = raw.index(raw.startIndex, offsetBy: raw.count / 2)
        return "\(raw[..<mid]) \(raw[mid...])"
    }
}
