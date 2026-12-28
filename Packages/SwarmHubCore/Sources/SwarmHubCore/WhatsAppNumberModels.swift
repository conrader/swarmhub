import Foundation
import Observation

/// Links one WhatsApp number: by QR code, or by a code for its phone number.
@MainActor
@Observable
public final class WhatsAppLinkModel {
    public enum Method: String, CaseIterable, Identifiable, Sendable {
        case qrCode, phoneNumber

        public var id: Self { self }

        public var titleKey: String {
            switch self {
            case .qrCode: "QR code"
            case .phoneNumber: "Phone number"
            }
        }
    }

    public enum Code: Equatable, Sendable {
        case none
        /// Asked for; WhatsApp has not answered yet.
        case requested
        case ready(String)
        case expired
    }

    public let accountID: String
    public var method: Method
    public var phoneNumber: String
    public private(set) var qr: String?
    public private(set) var code: Code = .none
    public private(set) var isWorking = false
    public private(set) var isLinked = false
    /// Linking ended without a linked phone; `startOver()` begins again.
    public private(set) var isStopped = false
    public private(set) var problem: String?

    private let backend: any WhatsAppIntegrationsBackend
    /// Answers without a code since it was asked for.
    private var unanswered = 0

    public init(
        backend: any WhatsAppIntegrationsBackend, accountID: String,
        phoneNumber: String? = nil, method: Method = .qrCode
    ) {
        self.backend = backend
        self.accountID = accountID
        self.phoneNumber = phoneNumber ?? ""
        self.method = method
    }

    public var canRequestCode: Bool {
        !isWorking && WhatsAppPhoneNumber.digits(phoneNumber) != nil
    }

    /// Asks WhatsApp for a code to type on the phone. It arrives with one of the next `refresh()`es.
    public func requestCode() async {
        guard !isWorking, let digits = WhatsAppPhoneNumber.digits(phoneNumber) else { return }
        await work {
            _ = try await self.backend.requestWhatsAppPairingCode(id: self.accountID, phoneNumber: "+\(digits)")
            self.code = .requested
            self.unanswered = 0
        }
    }

    /// Starts linking again by QR: after the phone unlinked the number, or when linking stopped.
    public func startOver() async {
        guard !isWorking else { return }
        await work {
            _ = try await self.backend.relinkWhatsAppAccount(id: self.accountID, phoneNumber: nil)
            self.qr = nil
            self.code = .none
        }
    }

    /// Follows the linking until the number is linked or the task is cancelled.
    public func follow(every interval: Duration = .seconds(2)) async {
        while !Task.isCancelled, !isLinked {
            await refresh()
            do { try await Task.sleep(for: interval) } catch { return }
        }
    }

    private var generation = 0

    public func refresh() async {
        // An answer from before a new request (even one that already completed) must not overwrite it.
        let current = generation
        guard !isWorking, let status = try? await backend.whatsAppPairingStatus(id: accountID), !isWorking, generation == current else { return }
        apply(status)
    }

    func apply(_ status: WhatsAppPairingStatus) {
        isLinked = status.isLinked
        qr = status.qr
        let wasRequesting = (code == .requested)
        if let fresh = status.pairingCode {
            code = .ready(WhatsAppPhoneNumber.displayCode(fresh))
            problem = nil
        } else if case .ready = code {
            code = .expired
        } else if code == .requested {
            unanswered += 1
            // The error of an earlier try can still be in the first answers.
            if unanswered >= (status.lastError == nil ? 20 : 4) {
                // The server's reason may hold technical detail of the bridge: it is not shown.
                code = .none
                problem = SwarmHubL10n.tr("WhatsApp gave no code. Check the phone number and try again, or scan the QR code.")
            }
        }
        isStopped = !status.isLinked && !status.isRunning
        if isStopped {
            if wasRequesting && problem == nil {
                problem = SwarmHubL10n.tr("Linking stopped before the phone was linked.")
            }
            code = .none
        }
    }

    private func work(_ action: @MainActor () async throws -> Void) async {
        generation &+= 1
        isWorking = true
        problem = nil
        defer {
            generation &+= 1
            isWorking = false
        }
        do {
            try await action()
            isStopped = false
        } catch {
            problem = IntegrationsViewModel.whatsAppError(error)
        }
    }
}

/// The people of a bot's number: who may write to the bot, who waits for a decision, and who is blocked.
@MainActor
@Observable
public final class WhatsAppContactsModel {
    public let accountID: String
    public private(set) var contacts: [WhatsAppContact] = []
    public private(set) var isLoaded = false
    public private(set) var isWorking = false
    public private(set) var problem: String?

    private let backend: any WhatsAppIntegrationsBackend

    public init(backend: any WhatsAppIntegrationsBackend, accountID: String) {
        self.backend = backend
        self.accountID = accountID
    }

    public func contacts(_ status: WhatsAppContactStatus) -> [WhatsAppContact] {
        contacts.filter { $0.status == status }
    }

    public func load() async {
        do {
            contacts = try await backend.whatsAppContacts(accountID: accountID)
            isLoaded = true
            problem = nil
        } catch is CancellationError {
            return
        } catch {
            problem = IntegrationsViewModel.whatsAppError(error)
        }
    }

    /// Adds and approves someone by phone number. Someone who had only asked is approved.
    @discardableResult
    public func add(phone: String, label: String) async -> Bool {
        guard let digits = WhatsAppPhoneNumber.digits(phone) else { return false }
        let name = label.trimmingCharacters(in: .whitespacesAndNewlines)
        let contact = WhatsAppContactChange(
            phone: "+\(digits)",
            label: name.isEmpty ? nil : String(name.prefix(WhatsAppAccountCreateRequest.maxLabelLength)),
            status: .approved
        )
        return await work { _ = try await self.backend.addWhatsAppContact(accountID: self.accountID, contact) }
    }

    @discardableResult
    public func update(_ contact: WhatsAppContact, _ change: WhatsAppContactChange) async -> Bool {
        await work {
            _ = try await self.backend.updateWhatsAppContact(
                accountID: self.accountID, contactID: contact.id, change
            )
        }
    }

    @discardableResult
    public func setStatus(_ contact: WhatsAppContact, _ status: WhatsAppContactStatus) async -> Bool {
        await update(contact, WhatsAppContactChange(status: status))
    }

    @discardableResult
    public func remove(_ contact: WhatsAppContact) async -> Bool {
        await work {
            try await self.backend.removeWhatsAppContact(accountID: self.accountID, contactID: contact.id)
        }
    }

    /// Runs one change, then shows what the server holds. Never shows a change before the server confirmed it.
    private func work(_ action: @MainActor () async throws -> Void) async -> Bool {
        guard !isWorking else { return false }
        isWorking = true
        defer { isWorking = false }
        do {
            try await action()
            await load()
            return true
        } catch {
            await load()
            problem = IntegrationsViewModel.whatsAppError(error)
            return false
        }
    }
}

extension IntegrationsViewModel {
    /// The server's own sentence, or that it is too old for bot-owned numbers.
    public static func whatsAppError(_ error: Error) -> String {
        let message = userFacingError(error)
        // Only a server that does not know these fields fails to deserialize the request with unknown/missing field.
        if case SwarmHubTransportError.httpStatus(422, let body) = error,
           let body,
           body.localizedCaseInsensitiveContains("unknown field") || body.localizedCaseInsensitiveContains("missing field") {
            return IntegrationsAPIError.olderServer.errorDescription ?? message
        }
        // A route the server does not have answers 404 without a WhatsApp sentence of its own.
        if isNotFoundError(error),
           !message.localizedCaseInsensitiveContains("whatsapp"),
           !message.localizedCaseInsensitiveContains("bot"),
           !message.localizedCaseInsensitiveContains("contact") {
            return IntegrationsAPIError.olderServer.errorDescription ?? message
        }
        return message
    }
}
