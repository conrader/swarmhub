## Summary

<!-- What changed and why? -->

## Cross-Platform Parity (macOS + iOS)

- [ ] **API & model contracts**: Any `/api/...` or model change in `Sources/AgentApp/` has been mirrored in `Apps/iOS/SwarmHub/` (or explicitly tracked in a follow-up issue).
- [ ] **UI & feature parity**: Removed, renamed, or redesigned macOS surfaces are updated on iOS so obsolete views/endpoints do not linger.
- [ ] **Parity guardrails**: `swift test --filter 'Todo|Parity'` passes on macOS.
- [ ] **iOS Simulator verification**: `xcodebuild` builds and tests `Apps/iOS/SwarmHub.xcodeproj` on iOS Simulator (`./scripts/release-preflight.sh` `ios` gate passes on a Mac with Xcode iOS SDK).
