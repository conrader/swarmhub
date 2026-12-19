import SwiftUI

/// Crisp, compact WhatsApp-style receipt indicator shown next to the timestamp on outgoing user bubbles:
/// - `.pending`: subtle clock
/// - `.sent`: single grey ✓
/// - `.delivered`: double grey ✓✓
/// - `.read`: double high-contrast blue ✓✓
struct OutgoingReceiptView: View, Equatable {
    let receipt: OutgoingMessageReceipt

    var body: some View {
        Group {
            switch receipt {
            case .pending:
                Image(systemName: "clock")
                    .font(.system(size: 9.5, weight: .medium))
                    .foregroundStyle(AppColor.secondaryText)
            case .sent:
                CheckmarkShape(double: false)
                    .stroke(
                        AppColor.mark,
                        style: StrokeStyle(lineWidth: 1.35, lineCap: .round, lineJoin: .round)
                    )
                    .frame(width: 10, height: 9)
            case .delivered:
                CheckmarkShape(double: true)
                    .stroke(
                        AppColor.mark,
                        style: StrokeStyle(lineWidth: 1.35, lineCap: .round, lineJoin: .round)
                    )
                    .frame(width: 14.5, height: 9)
            case .read:
                CheckmarkShape(double: true)
                    .stroke(
                        AppColor.adaptive(Palette.receiptReadBlue),
                        style: StrokeStyle(lineWidth: 1.45, lineCap: .round, lineJoin: .round)
                    )
                    .frame(width: 14.5, height: 9)
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(receipt.accessibilityLabel)
        .accessibilityIdentifier(receipt.accessibilityIdentifier)
        .help(receipt.accessibilityLabel)
    }
}

private struct CheckmarkShape: Shape {
    let double: Bool

    func path(in rect: CGRect) -> Path {
        var path = Path()
        let h = rect.height
        if double {
            // Leading tick (WhatsApp double-tick geometry)
            path.move(to: CGPoint(x: 0.75, y: h * 0.56))
            path.addLine(to: CGPoint(x: 3.7, y: h * 0.88))
            path.addLine(to: CGPoint(x: 9.2, y: h * 0.14))
            // Second overlapping tick shifted right by 4.4pt
            path.move(to: CGPoint(x: 5.5, y: h * 0.62))
            path.addLine(to: CGPoint(x: 8.1, y: h * 0.88))
            path.addLine(to: CGPoint(x: 13.75, y: h * 0.14))
        } else {
            path.move(to: CGPoint(x: 0.9, y: h * 0.56))
            path.addLine(to: CGPoint(x: 3.8, y: h * 0.88))
            path.addLine(to: CGPoint(x: 9.2, y: h * 0.14))
        }
        return path
    }
}
