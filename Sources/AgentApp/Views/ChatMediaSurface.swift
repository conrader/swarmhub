import SwiftUI

struct ChatMediaSurface<Content: View>: View {
    let bounds: CGSize
    @ViewBuilder let content: () -> Content

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 10)
        content()
            .frame(idealWidth: bounds.width, maxWidth: bounds.width)
            .frame(height: bounds.height)
            .background(AppColor.raised, in: shape)
            .clipShape(shape)
            .overlay { shape.strokeBorder(AppColor.separator, lineWidth: 1).allowsHitTesting(false) }
    }
}

struct ChatMediaStatus: View {
    let kind: ChatMediaKind
    var error: String?
    var retry: (() -> Void)?

    var body: some View {
        VStack(spacing: 6) {
            if let error {
                Image(systemName: kind == .video ? "film" : "photo")
                    .font(.title3)
                    .accessibilityHidden(true)
                Text(error)
                    .font(.caption)
                    .multilineTextAlignment(.center)
                    .lineLimit(3)
                    .help(error)
                if let retry {
                    Button("Retry preview", action: retry).controlSize(.small)
                }
            } else {
                ProgressView().controlSize(.small)
                Text(kind == .video ? "Loading video…" : "Loading image…").font(.caption)
            }
        }
        .foregroundStyle(.secondary)
        .padding(12)
        .accessibilityElement(children: .contain)
    }
}
