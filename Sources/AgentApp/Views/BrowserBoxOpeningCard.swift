import SwiftUI

/// What the Browser Box is doing while its picture is on the way: the step at once, after five seconds the
/// reason and a way to try again. It never only spins.
struct BrowserBoxOpeningCard: View {
    enum Step: Equatable { case checking, starting, connecting, takingOver }
    let step: Step
    /// Asks the server for the box's state, so the step follows a cold start.
    let refresh: () async -> Void
    let retry: () -> Void
    @State private var waited = 0
    @State private var attempt = 0

    private var title: String {
        switch step {
        case .checking: "Checking the browser"
        case .starting: "Starting the browser"
        case .connecting: "Connecting"
        case .takingOver: "Taking over"
        }
    }

    private var reason: String {
        switch step {
        case .checking: "The server has not answered yet. The connection may be slow."
        case .starting: "The browser was off, so the server is starting it. This takes longer when the server is busy."
        case .connecting: "The browser is running, but its picture has not arrived yet. The connection may be slow."
        case .takingOver: "The server has not handed the browser over yet. The connection may be slow."
        }
    }

    var body: some View {
        let late = waited >= 5
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                if !late { ProgressView().controlSize(.small).tint(.white) }
                Text(late ? "\(title) (\(waited) s)" : title)
                    .font(.system(size: 13, weight: .medium))
                    .monospacedDigit()
                    .foregroundStyle(Color(red: 0.94, green: 0.94, blue: 0.93))
            }
            if late {
                Text(reason)
                    .font(.system(size: 12))
                    .foregroundStyle(Color(red: 0.69, green: 0.69, blue: 0.66))
                    .fixedSize(horizontal: false, vertical: true)
                Button {
                    attempt += 1
                    retry()
                } label: {
                    Text("Try again")
                        .font(.system(size: 12, weight: .medium))
                        .foregroundStyle(.black)
                        .padding(.horizontal, 12)
                        .frame(minHeight: 28)
                        .background(Color(red: 0.94, green: 0.94, blue: 0.93), in: RoundedRectangle(cornerRadius: 7))
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 16).padding(.vertical, 12)
        .frame(maxWidth: 320, alignment: .leading)
        .fixedSize(horizontal: !late, vertical: true)
        .background(Color(red: 0.165, green: 0.165, blue: 0.157), in: RoundedRectangle(cornerRadius: 14))
        .overlay { RoundedRectangle(cornerRadius: 14).strokeBorder(.white.opacity(0.12), lineWidth: 0.5) }
        .accessibilityElement(children: .contain)
        // A new try starts its own clock.
        .task(id: attempt) {
            waited = 0
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(1))
                if Task.isCancelled { return }
                waited += 1
            }
        }
        // Apart from the clock: a server that hangs must not stop it.
        .task(id: attempt) {
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(1))
                if Task.isCancelled { return }
                await refresh()
            }
        }
    }
}
