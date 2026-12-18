/// Whether THIS binary was built as the push variant — a compile-time
/// fact of the build configuration (SWIFT_ACTIVE_COMPILATION_CONDITIONS
/// in the Debug-Push/Release-Push configurations). The plain build has
/// no aps-environment entitlement: registration can never succeed, and
/// the settings UI says so honestly instead of failing silently or
/// demanding a capability the user does not need for the original
/// feature set.
enum PushCapability {
    #if PUSH_BUILD
    static let isPushBuild = true
    #else
    static let isPushBuild = false
    #endif
}
