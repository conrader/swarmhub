import Foundation

extension AppStore {
    // Pinning and folding affect availability. Message recency only affects order.
    var visibleChatCount: Int { SidebarLayout.make(chats: unhiddenChats, organisation: sidebar).navigationOrder.count }

    /// Match the list as it is drawn (folded rows are skipped), skip hidden conversations, and wrap at either end.
    func moveChatSelection(by offset: Int) {
        let byID = Dictionary(sidebarLayout.chats.map { ($0.id, $0) }) { first, _ in first }
        let chats = sidebarPlan.visible.compactMap { byID[$0] }
        let count = chats.count
        guard count > 0 else { return }
        let current = chats.firstIndex { $0.id == (selectedGroup?.id ?? selectedBot?.id) }
        open(chats[current.map { (($0 + offset) % count + count) % count } ?? (offset < 0 ? count - 1 : 0)])
    }
}
