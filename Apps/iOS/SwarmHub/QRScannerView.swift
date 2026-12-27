import SwiftUI
import VisionKit

/// The camera, looking for the Mac's pairing code. Where live scanning is unavailable, the Camera app opens the
/// same code as a link to this app.
struct QRScannerView: View {
    @Environment(\.dismiss) private var dismiss
    let found: (Pairing) -> Void
    @State private var note: String?

    var body: some View {
        NavigationStack {
            Group {
                if DataScannerViewController.isSupported && DataScannerViewController.isAvailable {
                    Scanner { text in
                        if let pairing = Pairing(text) {
                            found(pairing)
                            dismiss()
                        } else {
                            note = "That code isn't a SwarmHub pairing code. Open Settings → Servers on the Mac and choose Show QR code."
                        }
                    }
                    .ignoresSafeArea()
                    .overlay(alignment: .bottom) {
                        Text(note ?? "Point the camera at the QR code in SwarmHub for Mac, Settings → Servers.")
                            .font(.callout).multilineTextAlignment(.center).padding(12)
                            .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 12)).padding()
                    }
                } else {
                    EmptyDestination(title: "Use the Camera app", symbol: "camera",
                                     description: "Live scanning isn't available here. Open the Camera app, point it at the code on the Mac and tap the SwarmHub link.")
                }
            }
            .navigationTitle(L10n.tr("Scan the QR code from your Mac"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } } }
        }
    }

    private struct Scanner: UIViewControllerRepresentable {
        let read: (String) -> Void

        func makeUIViewController(context: Context) -> DataScannerViewController {
            let scanner = DataScannerViewController(recognizedDataTypes: [.barcode(symbologies: [.qr])],
                                                    qualityLevel: .balanced, isHighlightingEnabled: true)
            scanner.delegate = context.coordinator
            try? scanner.startScanning()
            return scanner
        }

        func updateUIViewController(_ controller: DataScannerViewController, context: Context) {}

        func makeCoordinator() -> Coordinator { Coordinator(read: read) }

        final class Coordinator: NSObject, DataScannerViewControllerDelegate {
            let read: (String) -> Void
            private var last: String?
            init(read: @escaping (String) -> Void) { self.read = read }

            func dataScanner(_ scanner: DataScannerViewController, didAdd items: [RecognizedItem], allItems: [RecognizedItem]) {
                for item in items {
                    if case .barcode(let code) = item, let text = code.payloadStringValue, text != last {
                        last = text
                        read(text)
                        return
                    }
                }
            }
        }
    }
}
