import SwiftUI

/// The backing for cards and selected rows in a bot's Details panel.
struct InspectorSurface: View {
    @Environment(\.colorSchemeContrast) private var contrast
    var selected = false

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: 10, style: .continuous)
        shape.fill(AppColor.raised)
            .overlay {
                if selected { shape.fill(.tint.opacity(0.10)) }
            }
            .overlay {
                if contrast == .increased {
                    shape.strokeBorder(.primary, lineWidth: selected ? 2 : 1)
                } else if selected {
                    shape.strokeBorder(AppColor.outline, lineWidth: 1.5)
                } else {
                    shape.strokeBorder(AppColor.separator, lineWidth: 0.5)
                }
            }
            .accessibilityHidden(true)
    }
}

extension View {
    func inspectorCard(padding: CGFloat = 12, selected: Bool = false) -> some View {
        self.padding(padding)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background { InspectorSurface(selected: selected) }
    }

    /// Routines and Skills also appear in windows with the app's regular cards.
    @ViewBuilder func appleCard(padding: CGFloat, inInspector: Bool) -> some View {
        if inInspector { inspectorCard(padding: padding) }
        else { appleCard(padding: padding) }
    }
}
