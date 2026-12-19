import AppKit
import CoreImage
import CoreImage.CIFilterBuiltins
import SwiftUI

/// Renders a crisp high-contrast `FIDO:/...` QR code via CoreImage `CIQRCodeGenerator`.
enum CableQRCodeRenderer {
    private final class SharedResources: @unchecked Sendable {
        let ciContext = CIContext(options: nil)
        let cache: NSCache<NSString, NSImage> = {
            let cache = NSCache<NSString, NSImage>()
            cache.countLimit = 8
            return cache
        }()
    }

    private static let shared = SharedResources()

    static func image(for uri: String, scale: CGFloat = 10) -> NSImage? {
        guard !uri.isEmpty else { return nil }
        let cacheKey = "\(scale.bitPattern):\(uri)" as NSString
        if let cached = shared.cache.object(forKey: cacheKey) {
            return cached
        }
        let filter = CIFilter.qrCodeGenerator()
        filter.message = Data(uri.utf8)
        // Low/Medium ECC keeps the QR version compact for fast iPhone Camera scanning.
        filter.correctionLevel = "L"
        guard let output = filter.outputImage?.transformed(by: CGAffineTransform(scaleX: scale, y: scale)),
              let cgImage = shared.ciContext.createCGImage(output, from: output.extent) else {
            return nil
        }
        let image = NSImage(
            cgImage: cgImage,
            size: NSSize(width: output.extent.width / 2, height: output.extent.height / 2)
        )
        shared.cache.setObject(image, forKey: cacheKey)
        return image
    }
}

/// ViewModel driving the Browser Box "Sign in with iPhone" passkey ceremony (Phase 1 proxy + Phase 2 caBLEv2).
@MainActor final class BrowserBoxIPhoneSignInModel: ObservableObject {
    static let defaultTimeoutSeconds: TimeInterval = 120

    enum Phase: Equatable {
        case idle
        case starting
        case waitingForPageTrigger
        case requestReady(
            rpId: String,
            origin: String,
            qrURI: String,
            progress: CableV2Progress
        )
        case submitting
        case completed
        case failed(String)
        case cancelled
    }

    @Published private(set) var phase: Phase = .idle
    @Published private(set) var secondsRemaining: Int = Int(defaultTimeoutSeconds)
    @Published private(set) var ceremonyId: String?
    @Published private(set) var bluetoothActionHint: String?

    /// Injectable API closures (default wired to `HerdrClient`).
    var startCeremony: () async throws -> HerdrClient.IPhoneWebAuthnStartResponse
    var fetchStatus: () async throws -> HerdrClient.IPhoneWebAuthnStatusResponse
    var submitCompletion: (
        _ ceremonyId: String,
        _ requestId: HerdrClient.WebAuthnRequestID,
        _ responseJson: String?,
        _ error: HerdrClient.IPhoneWebAuthnError?
    ) async throws -> Void
    var sendCancel: (_ ceremonyId: String?) async throws -> Void

    /// Injectable caBLEv2 authenticator runner so unit tests can drive every transition deterministically.
    var runCableAssertion: (
        _ qrSession: CableQR.QRSession,
        _ options: WebAuthnGetRequestOptions,
        _ origin: String,
        _ onProgress: @escaping @Sendable (CableV2Progress) -> Void
    ) async throws -> String

    var makeQRSession: () -> CableQR.QRSession = { CableQR.QRSession() }
    var now: () -> Date = { Date() }
    var pollInterval: Duration = .milliseconds(500)
    var countdownInterval: Duration = .seconds(1)
    var autoDismissDelay: Duration = .milliseconds(900)
    var onAutoDismiss: (() -> Void)?

    private var expiresAt: Date?
    private var activeRequest: HerdrClient.IPhoneWebAuthnRequest?
    private(set) var cachedQRImage: NSImage?
    private var pollTask: Task<Void, Never>?
    private var countdownTask: Task<Void, Never>?
    private var cableTask: Task<Void, Never>?
    private var retryTask: Task<Void, Never>?
    private var autoDismissTask: Task<Void, Never>?
    private var inFlightCancelTask: Task<Void, Never>?
    private var generation: UInt64 = 0
    private var isDismissed = false
    private var cancelSentForCeremony = false
    private var didCompleteSuccessfully = false

    init(bot: UUID, client: @escaping @MainActor () throws -> HerdrClient) {
        self.startCeremony = {
            try await client().startBrowserBoxIPhoneWebAuthn(bot: bot)
        }
        self.fetchStatus = {
            try await client().browserBoxIPhoneWebAuthnStatus(bot: bot)
        }
        self.submitCompletion = { ceremonyId, requestId, responseJson, error in
            try await client().completeBrowserBoxIPhoneWebAuthn(
                bot: bot,
                ceremonyId: ceremonyId,
                requestId: requestId,
                responseJson: responseJson,
                error: error
            )
        }
        self.sendCancel = { ceremonyId in
            try await client().cancelBrowserBoxIPhoneWebAuthn(bot: bot, ceremonyId: ceremonyId)
        }
        self.runCableAssertion = { qrSession, options, origin, onProgress in
            try await CableV2Session.runGetAssertion(
                qrSession: qrSession,
                options: options,
                origin: origin,
                onProgress: onProgress
            )
        }
    }

    init(
        startCeremony: @escaping () async throws -> HerdrClient.IPhoneWebAuthnStartResponse,
        fetchStatus: @escaping () async throws -> HerdrClient.IPhoneWebAuthnStatusResponse,
        submitCompletion: @escaping (
            _ ceremonyId: String,
            _ requestId: HerdrClient.WebAuthnRequestID,
            _ responseJson: String?,
            _ error: HerdrClient.IPhoneWebAuthnError?
        ) async throws -> Void,
        sendCancel: @escaping (_ ceremonyId: String?) async throws -> Void,
        runCableAssertion: @escaping (
            _ qrSession: CableQR.QRSession,
            _ options: WebAuthnGetRequestOptions,
            _ origin: String,
            _ onProgress: @escaping @Sendable (CableV2Progress) -> Void
        ) async throws -> String
    ) {
        self.startCeremony = startCeremony
        self.fetchStatus = fetchStatus
        self.submitCompletion = submitCompletion
        self.sendCancel = sendCancel
        self.runCableAssertion = runCableAssertion
    }

    func start() {
        isDismissed = false
        generation &+= 1
        stopBackgroundTasks()
        inFlightCancelTask = nil
        cancelSentForCeremony = false
        didCompleteSuccessfully = false
        activeRequest = nil
        cachedQRImage = nil
        bluetoothActionHint = nil
        ceremonyId = nil
        secondsRemaining = Int(Self.defaultTimeoutSeconds)
        phase = .starting

        pollTask = Task { [weak self] in
            await self?.runCeremonyLifecycle()
        }
    }

    func retry() {
        guard !isDismissed else { return }
        stopBackgroundTasks()
        retryTask = Task { [weak self] in
            guard let self else { return }
            await self.cancelIfNeeded()
            guard !Task.isCancelled, !self.isDismissed else { return }
            self.retryTask = nil
            self.start()
        }
    }

    /// Always called when the sheet is dismissed or cancelled by the user.
    func dismiss() {
        isDismissed = true
        stopBackgroundTasks()
        let shouldCancel = !didCompleteSuccessfully
        if shouldCancel {
            if case .failed = phase {} else if phase != .completed {
                phase = .cancelled
            }
            Task { [weak self] in
                await self?.cancelIfNeeded()
            }
        }
    }

    func cancelAndWait() async {
        isDismissed = true
        stopBackgroundTasks()
        if !didCompleteSuccessfully {
            if case .failed = phase {} else if phase != .completed {
                phase = .cancelled
            }
            await cancelIfNeeded()
        }
    }

    private func runCeremonyLifecycle() async {
        do {
            let started = try await startCeremony()
            guard !Task.isCancelled else { return }
            ceremonyId = started.ceremonyId
            let currentNow = now()
            if started.expiresAtMs > 0 {
                let serverExpiry = Date(timeIntervalSince1970: TimeInterval(started.expiresAtMs) / 1000.0)
                let delta = serverExpiry.timeIntervalSince(currentNow)
                expiresAt = delta > 5 && delta <= 600
                    ? serverExpiry
                    : currentNow.addingTimeInterval(Self.defaultTimeoutSeconds)
            } else {
                expiresAt = currentNow.addingTimeInterval(Self.defaultTimeoutSeconds)
            }
            updateRemainingSeconds()
            startCountdown()
            phase = .waitingForPageTrigger
        } catch {
            guard !Task.isCancelled else { return }
            await failCeremony(message: error.localizedDescription, reportToServer: false)
            return
        }

        while !Task.isCancelled {
            if remainingSeconds(at: now()) <= 0 {
                await failCeremony(
                    message: "Sign in with iPhone timed out after 2 minutes. Click Try Again to start a new ceremony.",
                    reportToServer: true,
                    webAuthnErrorName: "NotAllowedError"
                )
                return
            }

            do {
                let status = try await fetchStatus()
                guard !Task.isCancelled else { return }

                if let expMs = status.expiresAtMs, expMs > 0 {
                    let serverExpiry = Date(timeIntervalSince1970: TimeInterval(expMs) / 1000.0)
                    if serverExpiry.timeIntervalSince(now()) > 0 {
                        expiresAt = serverExpiry
                    }
                }

                switch status.state {
                case .armed:
                    break
                case .requestReady:
                    guard let request = status.request else { break }
                    await handleRequestReady(request)
                    return
                case .completed:
                    didCompleteSuccessfully = true
                    stopBackgroundTasks()
                    phase = .completed
                    scheduleAutoDismiss()
                    return
                case .expired:
                    await failCeremony(
                        message: status.error ?? "The sign-in ceremony expired. Click Try Again to start a new one.",
                        reportToServer: false
                    )
                    return
                case .cancelled:
                    stopBackgroundTasks()
                    cancelSentForCeremony = true
                    phase = .cancelled
                    return
                case .failed:
                    await failCeremony(
                        message: status.error ?? "The browser WebAuthn ceremony failed.",
                        reportToServer: false
                    )
                    return
                case .idle:
                    await failCeremony(
                        message: "The Browser Box ceremony is no longer active.",
                        reportToServer: false
                    )
                    return
                case .unknown:
                    break
                }
            } catch {
                guard !Task.isCancelled else { return }
                await failCeremony(message: error.localizedDescription, reportToServer: false)
                return
            }

            do {
                try await Task.sleep(for: pollInterval)
            } catch {
                return
            }
        }
    }

    private func handleRequestReady(_ request: HerdrClient.IPhoneWebAuthnRequest) async {
        activeRequest = request

        guard request.kind.lowercased() == "get" else {
            await failCeremony(
                message: "Only passkey sign-in (assertion) requests are supported for Sign in with iPhone right now.",
                reportToServer: true,
                webAuthnErrorName: "NotSupportedError"
            )
            return
        }

        let options: WebAuthnGetRequestOptions
        do {
            options = try WebAuthnGetRequestOptions.parse(
                requestDetailsJSON: request.requestDetailsJson,
                fallbackRpId: request.rpId
            )
        } catch {
            await failCeremony(
                message: error.localizedDescription,
                reportToServer: true,
                webAuthnErrorName: "InvalidStateError"
            )
            return
        }

        let trimmedRequestRpId = request.rpId.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmedRequestRpId.isEmpty,
           !WebAuthnOriginValidator.rpIdsMatch(trimmedRequestRpId, options.rpId) {
            await failCeremony(
                message: "Relying party ID mismatch between browser request (\(trimmedRequestRpId)) and WebAuthn options (\(options.rpId)).",
                reportToServer: true,
                webAuthnErrorName: "SecurityError"
            )
            return
        }

        let trimmedRequestOrigin = request.origin.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedOverrideOrigin = options.remoteDesktopOriginOverride?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let effectiveOrigin = !trimmedRequestOrigin.isEmpty ? trimmedRequestOrigin : trimmedOverrideOrigin
        guard !effectiveOrigin.isEmpty else {
            await failCeremony(
                message: "The browser did not provide a verified site origin for this passkey request.",
                reportToServer: true,
                webAuthnErrorName: "SecurityError"
            )
            return
        }

        guard WebAuthnOriginValidator.validate(origin: effectiveOrigin, matchesRpId: options.rpId) else {
            await failCeremony(
                message: "The passkey request origin (\(effectiveOrigin)) is not valid for relying party \(options.rpId).",
                reportToServer: true,
                webAuthnErrorName: "SecurityError"
            )
            return
        }

        let qrSession = makeQRSession()
        cachedQRImage = CableQRCodeRenderer.image(for: qrSession.qrURI)
        // Always display the exact options.rpId passed to CTAP2 in the anti-phishing UI.
        phase = .requestReady(
            rpId: options.rpId,
            origin: effectiveOrigin,
            qrURI: qrSession.qrURI,
            progress: .scanningBLE
        )

        let runner = runCableAssertion
        let progressHandler: @Sendable (CableV2Progress) -> Void = { [weak self] progress in
            Task { @MainActor [weak self] in
                guard let self else { return }
                if case .requestReady(let rpId, let origin, let qrURI, _) = self.phase {
                    self.phase = .requestReady(
                        rpId: rpId,
                        origin: origin,
                        qrURI: qrURI,
                        progress: progress
                    )
                }
            }
        }
        cableTask = Task { [weak self] in
            do {
                let responseJSON = try await runner(qrSession, options, effectiveOrigin, progressHandler)
                guard let self, !Task.isCancelled else { return }
                await self.finishWithResponse(responseJSON, request: request)
            } catch is CancellationError {
                return
            } catch let cableErr as CableV2Error {
                guard let self, !Task.isCancelled else { return }
                if cableErr == .cancelled { return }
                if cableErr == .bluetoothUnauthorized {
                    self.bluetoothActionHint = "Open System Settings → Privacy & Security → Bluetooth and allow SwarmHub."
                } else if cableErr == .bluetoothPoweredOff {
                    self.bluetoothActionHint = "Turn on Bluetooth in Control Center or System Settings, then click Try Again."
                }
                await self.failCeremony(
                    message: cableErr.localizedDescription,
                    reportToServer: true,
                    webAuthnErrorName: cableErr.webAuthnErrorName
                )
            } catch {
                guard let self, !Task.isCancelled else { return }
                await self.failCeremony(
                    message: error.localizedDescription,
                    reportToServer: true,
                    webAuthnErrorName: "NotAllowedError"
                )
            }
        }
        await cableTask?.value
    }

    private func finishWithResponse(
        _ responseJSON: String,
        request: HerdrClient.IPhoneWebAuthnRequest
    ) async {
        guard let ceremonyId else {
            await failCeremony(message: "Missing ceremony ID.", reportToServer: false)
            return
        }
        phase = .submitting
        do {
            try await submitCompletion(ceremonyId, request.requestId, responseJSON, nil)
            didCompleteSuccessfully = true
            stopBackgroundTasks()
            phase = .completed
            scheduleAutoDismiss()
        } catch {
            guard !Task.isCancelled else { return }
            await failCeremony(
                message: "Passkey verified, but Browser Box rejected the completion: \(error.localizedDescription)",
                reportToServer: false
            )
        }
    }

    private func failCeremony(
        message: String,
        reportToServer: Bool,
        webAuthnErrorName: String = "NotAllowedError"
    ) async {
        let failedGeneration = generation
        let failedCeremonyId = ceremonyId
        let failedRequest = activeRequest
        stopBackgroundTasks()
        phase = .failed(message)
        // Run completion/cancel reporting in a fresh uncancelled task so cancelling the
        // calling poll/cable/countdown task via stopBackgroundTasks() cannot abort URLSession.
        let cleanupTask = Task { @MainActor [weak self] in
            guard let self else { return }
            if reportToServer, let failedCeremonyId, let failedRequest {
                let errObj = HerdrClient.IPhoneWebAuthnError(name: webAuthnErrorName, message: message)
                try? await self.submitCompletion(failedCeremonyId, failedRequest.requestId, nil, errObj)
            }
            if self.generation == failedGeneration {
                await self.cancelIfNeeded()
            }
        }
        await cleanupTask.value
    }

    private func cancelIfNeeded() async {
        guard !didCompleteSuccessfully else { return }
        if let existing = inFlightCancelTask {
            await existing.value
            return
        }
        guard !cancelSentForCeremony else { return }
        cancelSentForCeremony = true
        let id = ceremonyId
        let task = Task { @MainActor [weak self] in
            guard let self else { return }
            try? await self.sendCancel(id)
        }
        inFlightCancelTask = task
        await task.value
        if inFlightCancelTask == task {
            inFlightCancelTask = nil
        }
    }

    private func startCountdown() {
        countdownTask?.cancel()
        countdownTask = Task { [weak self] in
            while !Task.isCancelled {
                do {
                    try await Task.sleep(for: self?.countdownInterval ?? .seconds(1))
                } catch {
                    return
                }
                guard let self, !Task.isCancelled else { return }
                self.updateRemainingSeconds()
                if self.secondsRemaining <= 0 {
                    await self.failCeremony(
                        message: "Sign in with iPhone timed out after 2 minutes. Click Try Again to start a new ceremony.",
                        reportToServer: true,
                        webAuthnErrorName: "NotAllowedError"
                    )
                    return
                }
            }
        }
    }

    private func updateRemainingSeconds() {
        secondsRemaining = remainingSeconds(at: now())
    }

    private func remainingSeconds(at date: Date) -> Int {
        guard let expiresAt else { return Int(Self.defaultTimeoutSeconds) }
        return max(0, Int(ceil(expiresAt.timeIntervalSince(date))))
    }

    private func scheduleAutoDismiss() {
        autoDismissTask?.cancel()
        autoDismissTask = Task { [weak self] in
            guard let self else { return }
            do {
                try await Task.sleep(for: self.autoDismissDelay)
            } catch {
                return
            }
            guard !Task.isCancelled, !self.isDismissed else { return }
            self.onAutoDismiss?()
        }
    }

    private func stopBackgroundTasks() {
        pollTask?.cancel(); pollTask = nil
        countdownTask?.cancel(); countdownTask = nil
        cableTask?.cancel(); cableTask = nil
        retryTask?.cancel(); retryTask = nil
        autoDismissTask?.cancel(); autoDismissTask = nil
    }

    nonisolated static func formattedCountdown(_ totalSeconds: Int) -> String {
        let clamped = max(0, totalSeconds)
        let mins = clamped / 60
        let secs = clamped % 60
        return String(format: "%d:%02d", mins, secs)
    }
}

/// SwiftUI sheet guiding the user through "Sign in with iPhone" passkey authentication in Browser Box.
struct BrowserBoxIPhoneSignInSheet: View {
    let botName: String
    let close: () -> Void

    @StateObject private var model: BrowserBoxIPhoneSignInModel

    init(botName: String, boxModel: BrowserBoxModel, close: @escaping () -> Void) {
        self.botName = botName
        self.close = close
        _model = StateObject(wrappedValue: BrowserBoxIPhoneSignInModel(bot: boxModel.bot, client: boxModel.client))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            header
            content
            Spacer(minLength: 0)
            footer
        }
        .padding(20)
        .frame(width: 470)
        .frame(minHeight: 460)
        .onAppear {
            model.onAutoDismiss = close
            model.start()
        }
        .onDisappear {
            model.dismiss()
        }
    }

    private var header: some View {
        HStack(spacing: 10) {
            SymbolTile(symbol: "iphone.radiowaves.left.and.right", colour: AppColor.sky, size: 30)
            VStack(alignment: .leading, spacing: 2) {
                Text("Sign in with iPhone").font(.headline)
                Text("\(botName) · Browser Box Passkey").font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
            if showCountdown {
                HStack(spacing: 4) {
                    Image(systemName: "clock")
                        .font(.caption2)
                    Text(BrowserBoxIPhoneSignInModel.formattedCountdown(model.secondsRemaining))
                        .font(.caption.monospacedDigit().weight(.semibold))
                }
                .foregroundStyle(model.secondsRemaining <= 20 ? AppColor.caution : .secondary)
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
                .background(AppColor.raised, in: Capsule())
            }
        }
    }

    private var showCountdown: Bool {
        switch model.phase {
        case .waitingForPageTrigger, .requestReady, .submitting:
            return true
        default:
            return false
        }
    }

    @ViewBuilder private var content: some View {
        switch model.phase {
        case .idle, .starting:
            VStack(spacing: 12) {
                ProgressView()
                Text("Preparing Browser Box for passkey sign-in…")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, minHeight: 280)
            .appleCard(padding: 16)

        case .waitingForPageTrigger:
            VStack(alignment: .leading, spacing: 14) {
                HStack(spacing: 10) {
                    ProgressView().controlSize(.small)
                    Text("Waiting for passkey prompt in Browser Box…")
                        .font(.callout.weight(.semibold))
                }

                VStack(alignment: .leading, spacing: 8) {
                    stepRow(number: "1", text: "In Browser Box, click “Sign in with Passkey” or “Sign in with iPhone” on the website.")
                    stepRow(number: "2", text: "A QR code will appear here automatically once Chrome requests the passkey.")
                    stepRow(number: "3", text: "Scan the QR code with your iPhone Camera and confirm with Face ID or Touch ID.")
                }
                .padding(12)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))

                Label("Keep your iPhone nearby with Bluetooth enabled on this Mac.", systemImage: "dot.radiowaves.left.and.right")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .appleCard(padding: 16)

        case .requestReady(let rpId, let origin, let qrURI, let progress):
            VStack(spacing: 14) {
                // Anti-phishing origin & RP verification card
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 6) {
                        Image(systemName: "checkmark.shield.fill")
                            .foregroundStyle(AppColor.good)
                        Text("Verify site before scanning")
                            .font(.caption.weight(.semibold))
                    }
                    HStack(spacing: 6) {
                        Text("Relying Party:")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Text(rpId)
                            .font(.caption.monospaced().weight(.semibold))
                            .textSelection(.enabled)
                    }
                    HStack(spacing: 6) {
                        Text("Origin:")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Text(origin)
                            .font(.caption.monospaced())
                            .lineLimit(2)
                            .truncationMode(.middle)
                            .textSelection(.enabled)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(10)
                .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))

                if let qrImage = model.cachedQRImage ?? CableQRCodeRenderer.image(for: qrURI) {
                    Image(nsImage: qrImage)
                        .interpolation(.none)
                        .resizable()
                        .frame(width: 210, height: 210)
                        .padding(12)
                        .background(.white, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        .overlay {
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .strokeBorder(AppColor.outline.opacity(0.35), lineWidth: 1)
                        }
                        .accessibilityLabel("FIDO passkey QR code for \(rpId)")
                }

                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(progressLabel(progress))
                        .font(.callout.weight(.medium))
                        .foregroundStyle(.primary)
                }

                Text("Point your iPhone Camera at this QR code and tap “Sign in with Passkey”.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
            }
            .frame(maxWidth: .infinity)
            .appleCard(padding: 16)

        case .submitting:
            VStack(spacing: 12) {
                ProgressView()
                Text("Completing sign-in in Browser Box…")
                    .font(.callout.weight(.medium))
            }
            .frame(maxWidth: .infinity, minHeight: 280)
            .appleCard(padding: 16)

        case .completed:
            VStack(spacing: 10) {
                Image(systemName: "checkmark.circle.fill")
                    .font(.system(size: 38))
                    .foregroundStyle(AppColor.good)
                Text("Signed in with iPhone")
                    .font(.headline)
                Text("Your passkey assertion was delivered to Browser Box.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            .frame(maxWidth: .infinity, minHeight: 280)
            .appleCard(padding: 16)

        case .failed(let message):
            VStack(spacing: 12) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.system(size: 32))
                    .foregroundStyle(AppColor.caution)
                Text("Sign in with iPhone didn’t finish")
                    .font(.headline)
                Text(message)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true)
                if let hint = model.bluetoothActionHint {
                    Text(hint)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .multilineTextAlignment(.center)
                        .padding(10)
                        .frame(maxWidth: .infinity)
                        .background(AppColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
            }
            .frame(maxWidth: .infinity, minHeight: 260)
            .appleCard(padding: 16)

        case .cancelled:
            VStack(spacing: 10) {
                Image(systemName: "xmark.circle")
                    .font(.system(size: 32))
                    .foregroundStyle(.secondary)
                Text("Sign in cancelled")
                    .font(.headline)
            }
            .frame(maxWidth: .infinity, minHeight: 260)
            .appleCard(padding: 16)
        }
    }

    private var footer: some View {
        HStack {
            if case .failed = model.phase {
                Button("Try Again") {
                    model.retry()
                }
                .buttonStyle(.appleProminent)
                .controlSize(.small)
            }
            Spacer()
            Button(model.phase == .completed ? "Done" : "Cancel", role: .cancel) {
                model.dismiss()
                close()
            }
            .buttonStyle(.appleSecondary)
            .controlSize(.small)
            .keyboardShortcut(.cancelAction)
        }
    }

    private func stepRow(number: String, text: String) -> some View {
        HStack(alignment: .top, spacing: 8) {
            Text(number)
                .font(.caption2.weight(.bold))
                .frame(width: 18, height: 18)
                .background(AppColor.sky.opacity(0.18), in: Circle())
                .foregroundStyle(AppColor.sky)
            Text(text)
                .font(.caption)
                .foregroundStyle(.primary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private func progressLabel(_ progress: CableV2Progress) -> String {
        switch progress {
        case .scanningBLE:
            return "Scan QR code · Listening for iPhone over Bluetooth…"
        case .connectingTunnel(let domain):
            return "iPhone nearby · Connecting via \(domain)…"
        case .handshaking:
            return "Establishing end-to-end encrypted channel…"
        case .waitingForConfirmation:
            return "Confirm with Face ID or Touch ID on your iPhone…"
        case .completed:
            return "Verified!"
        }
    }
}
