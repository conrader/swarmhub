import SwiftUI

enum WorkspaceType {
    static let title = Font.system(size: 17, weight: .semibold)
    static let heading = Font.system(size: ReadingMetrics.typeSize, weight: .semibold)
    static let row = Font.system(size: 14, weight: .medium)
    static let detail = Font.system(size: 13)
}

/// Inline feedback stays in the content column so filters and navigation remain available.
struct WorkspaceStatus: View {
    let title: String
    var symbol: String? = nil
    var detail: String? = nil

    var body: some View {
        Group {
            if let symbol {
                EmptyNote(symbol: symbol, title: title, detail: detail, colour: AppColor.mark)
            } else {
                ProgressView {
                    Text(title).font(WorkspaceType.detail).foregroundStyle(AppColor.secondaryText)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .controlSize(.small)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .padding(.vertical, 8)
    }
}
