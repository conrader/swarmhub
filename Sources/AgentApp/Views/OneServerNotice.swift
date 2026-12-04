import SwiftUI

/// Once, after the one-server migration retired This Mac's own server: says so, and offers to remove it from this Mac
/// (`removeLocalService`). Nothing is removed unless the person chooses to; either answer is final.
struct OneServerNotice: ViewModifier {
    @EnvironmentObject private var store: AppStore

    func body(content: Content) -> some View {
        let name = store.oneServerLocalNotice
        content.alert(name.map(HerdrOneServer.noticeTitle) ?? "",
                      isPresented: Binding(get: { name != nil && store.storeRestoreOffer == nil && store.modalErrorMessage == nil },
                                           set: { if !$0 { store.dismissOneServerLocalNotice() } })) {
            Button(HerdrOneServer.noticeRemove, role: .destructive) {
                store.dismissOneServerLocalNotice()
                Task { @MainActor in
                    do { _ = try await store.removeLocalService() } catch { store.errorMessage = error.localizedDescription }
                }
            }
            Button(HerdrOneServer.noticeLater, role: .cancel) { store.dismissOneServerLocalNotice() }
        } message: { Text(HerdrOneServer.noticeDetail) }
    }
}
