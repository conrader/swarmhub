import SwiftUI
import UIKit

/// Horizontally scrollable GFM Markdown table rendered cleanly inside iOS chat bubbles.
struct MarkdownTableView: View {
    let table: RenderedTable

    @Environment(\.displayScale) private var displayScale
    @ScaledMetric(relativeTo: .subheadline) private var maxCellWidth: CGFloat = 210
    @ScaledMetric(relativeTo: .subheadline) private var cellHorizontalPadding: CGFloat = 10
    @ScaledMetric(relativeTo: .subheadline) private var cellVerticalPadding: CGFloat = 7

    private var hairline: CGFloat {
        1 / max(displayScale, 1)
    }

    var body: some View {
        if !table.headers.isEmpty {
            let border = RoundedRectangle(cornerRadius: 10, style: .continuous)
            ScrollView(.horizontal, showsIndicators: true) {
                Grid(alignment: .topLeading, horizontalSpacing: 0, verticalSpacing: 0) {
                    tableRow(table.headers, isHeader: true, hasNextRow: !table.rows.isEmpty)
                    ForEach(Array(table.rows.enumerated()), id: \.offset) { rowIndex, row in
                        tableRow(row, isHeader: false, hasNextRow: rowIndex < table.rows.count - 1)
                    }
                }
                .fixedSize()
                .background(Color(.secondarySystemGroupedBackground).opacity(0.65))
                .clipShape(border)
                .overlay {
                    border
                        .strokeBorder(Color(.separator).opacity(0.7), lineWidth: hairline)
                        .allowsHitTesting(false)
                }
                .padding(.bottom, 2)
            }
            .fixedSize(horizontal: false, vertical: true)
            .textSelection(.enabled)
            .contextMenu {
                Button {
                    UIPasteboard.general.string = table.plainText
                } label: {
                    Label("Copy table", systemImage: "doc.on.doc")
                }
            }
        }
    }

    private func tableRow(_ cells: [AttributedString], isHeader: Bool, hasNextRow: Bool) -> some View {
        GridRow {
            ForEach(Array(cells.enumerated()), id: \.offset) { columnIndex, cell in
                let alignment = table.alignment(at: columnIndex)
                MarkdownTableCellLayout(maxWidth: min(maxCellWidth, 300)) {
                    cellText(cell, isHeader: isHeader, alignment: alignment)
                }
                .padding(.horizontal, cellHorizontalPadding)
                .padding(.vertical, cellVerticalPadding)
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: alignment.cellAlignment)
                .gridColumnAlignment(alignment.horizontalAlignment)
                .background(isHeader ? Color(.tertiarySystemFill) : Color.clear)
                .overlay(alignment: .trailing) {
                    if columnIndex < cells.count - 1 {
                        Color(.separator)
                            .opacity(0.45)
                            .frame(width: hairline)
                            .allowsHitTesting(false)
                    }
                }
                .overlay(alignment: .bottom) {
                    if hasNextRow {
                        Color(.separator)
                            .opacity(isHeader ? 0.85 : 0.55)
                            .frame(height: isHeader ? max(hairline * 1.5, 0.75) : hairline)
                            .allowsHitTesting(false)
                    }
                }
                .accessibilityAddTraits(isHeader ? .isHeader : [])
            }
        }
    }

    private func cellText(_ cell: AttributedString, isHeader: Bool, alignment: Transcript.TableAlignment) -> some View {
        let display = cell.characters.isEmpty ? AttributedString(" ") : cell
        return Text(display)
            .font(isHeader ? .subheadline.weight(.semibold) : .subheadline)
            .multilineTextAlignment(alignment.textAlignment)
            .fixedSize(horizontal: false, vertical: true)
            .accessibilityHidden(cell.characters.isEmpty)
    }
}

/// Constrains cell ideal width to a Dynamic-Type-scaled maximum during `Grid`'s sizing pass
/// so short columns stay compact while long text wraps cleanly and reports its full height.
private struct MarkdownTableCellLayout: Layout {
    let maxWidth: CGFloat

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let width = min(proposal.width ?? maxWidth, maxWidth)
        return subviews.first?.sizeThatFits(ProposedViewSize(width: width, height: nil)) ?? .zero
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        subviews.first?.place(at: bounds.origin, anchor: .topLeading, proposal: ProposedViewSize(bounds.size))
    }
}

private extension Transcript.TableAlignment {
    var horizontalAlignment: HorizontalAlignment {
        switch self {
        case .leading: .leading
        case .center: .center
        case .trailing: .trailing
        }
    }

    var cellAlignment: Alignment {
        switch self {
        case .leading: .topLeading
        case .center: .top
        case .trailing: .topTrailing
        }
    }

    var textAlignment: TextAlignment {
        switch self {
        case .leading: .leading
        case .center: .center
        case .trailing: .trailing
        }
    }
}
