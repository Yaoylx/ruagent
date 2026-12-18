import Foundation
import RuagentCore

/// Effort pick of the new-session form (iphone-effort-1127).
/// `projectDefault` keeps the target model's configured default —
/// transmitted EXPLICITLY when a model is manually picked because a
/// bare omission reads as nil on the server, never as "keep default";
/// `unspecified` = effort nil (the provider decides);
/// `specific` = the exact tier from the model's `efforts` list.
public enum EffortPick: Hashable, Sendable {
    case projectDefault
    case unspecified
    case specific(String)
}

/// Pure payload construction for `session/create`'s optional `model`
/// field — extracted so the exact wire shapes are directly testable
/// without driving SwiftUI. The sheet binds `selectedModelKey` /
/// `effortPick` verbatim; there is no second implementation.
public enum CreateEffortPayload {

    /// The effective model the effort rows belong to: the manual pick
    /// if any, else the config's current entry (the actual project
    /// default). nil when the config cannot identify it — the UI then
    /// offers NO effort rows rather than guessing missing fields.
    public static func effectiveModel(
        in config: Wire.RemoteProjectConfig, selectedModelKey: String?
    ) -> Wire.ModelOption? {
        if let raw = selectedModelKey, let slash = raw.firstIndex(of: "/") {
            let providerId = String(raw[..<slash])
            let modelId = String(raw[raw.index(after: slash)...])
            return config.models.first {
                $0.providerId == providerId && $0.modelId == modelId
            }
        }
        return config.models.first(where: { $0.current == true })
    }

    /// The draft model payload, following the exact effort semantics:
    /// - no manual model AND project-default effort → nil (no `model`
    ///   key at all — the project config's default applies untouched);
    /// - effort-only pick on the default model → the config's CURRENT
    ///   (provider, model) plus the picked effort;
    /// - manual model + project-default effort → the TARGET model's own
    ///   defaultEffort transmitted explicitly;
    /// - 不指定 → effort nil, the provider decides.
    public static func resolve(
        config: Wire.RemoteProjectConfig, selectedModelKey: String?,
        effortPick: EffortPick
    ) -> Wire.DraftModelSelection? {
        // Nothing picked at all: no `model` key — the project config
        // default applies untouched.
        if selectedModelKey == nil && effortPick == .projectDefault { return nil }
        guard let effective = effectiveModel(in: config, selectedModelKey: selectedModelKey)
        else { return nil }
        let effort: String?
        switch effortPick {
        case .projectDefault:
            // Explicitly transmitting the target's default — required
            // for manual models (an omission would read as nil);
            // identical value on the effort-only path.
            effort = effective.defaultEffort
        case .unspecified:
            effort = nil
        case let .specific(tier):
            effort = tier
        }
        return Wire.DraftModelSelection(
            providerId: effective.providerId, modelId: effective.modelId,
            effort: effort)
    }
}


/// The new-session form's LINKED model+effort selection state
/// (iphone-effort-1127 fix): the sheet drives ONLY these methods — the
/// same production logic the tests drive — so the real selection order
/// (default→max→B→create, config refresh mid-edit, provider key
/// collisions) is exactly what ships. The two picks are never edited
/// independently: changing the model ALWAYS re-derives the effort pick
/// for the new target, and validation decides what may be submitted.
public struct EffortSelection: Equatable, Sendable {
    /// nil = 项目默认（不传 model 键）；"provider/model" = 显式模型。
    public private(set) var modelKey: String?
    public private(set) var effortPick: EffortPick

    public init() {
        modelKey = nil
        effortPick = .projectDefault
    }

    /// Changing the model resets the effort pick to the NEW target's
    /// configured default — including switching back to 项目默认, models
    /// with no adjustable efforts, and same-named models of different
    /// providers. The draft text is untouched (it is not part of this
    /// type at all). A tier valid for the old model can never leak
    /// into the new one.
    public mutating func selectModel(_ key: String?) {
        guard key != modelKey else { return }
        modelKey = key
        effortPick = .projectDefault
    }

    public mutating func pickEffort(_ pick: EffortPick) {
        effortPick = pick
    }

    /// Problems that make the CURRENT state unsubmittable. A config
    /// refresh can invalidate a previously valid manual model or tier
    /// — the form must surface these, never silently submit the
    /// project default or an illegal tier.
    public enum ValidationProblem: Equatable, Sendable {
        /// The manually picked model no longer exists in the config.
        case modelNoLongerOffered
        /// The picked tier is not in the effective model's efforts.
        case effortNotSupported
        /// A specific tier is parked while the effective model exposes
        /// no adjustable efforts — it would secretly submit a tier the
        /// user could no longer have chosen.
        case effortHiddenButParked
        /// The user DID pick a tier (or 不指定) but the config lost its
        /// current marker — there is no honest default model to attach
        /// the tier to. Never silently create with the project default.
        case currentModelUnknown
        /// The config itself is unavailable (never loaded or refreshed
        /// away) while the user DID deviate from the untouched default.
        /// Only a truly untouched selection may create without config.
        case configUnavailable
    }

    public func validate(config: Wire.RemoteProjectConfig) -> ValidationProblem? {
        guard let effective = CreateEffortPayload.effectiveModel(
            in: config, selectedModelKey: modelKey)
        else {
            // Manual pick that resolves to nothing = the model is gone
            // from the config. A project-default pick that resolves to
            // nothing is fine ONLY for the truly untouched state — a
            // parked tier with no identifiable target must refuse, or
            // the submit would silently create a project-default
            // session the user never chose.
            if modelKey != nil { return .modelNoLongerOffered }
            return effortPick == .projectDefault ? nil : .currentModelUnknown
        }
        if case let .specific(tier) = effortPick {
            guard let efforts = effective.efforts, efforts.count > 1 else {
                return .effortHiddenButParked
            }
            if !efforts.contains(.some(tier)) {
                return .effortNotSupported
            }
        }
        if effortPick != .projectDefault,
           effective.efforts == nil || (effective.efforts?.count ?? 0) <= 1 {
            return .effortHiddenButParked
        }
        return nil
    }

    /// The payload for submission — nil when nothing was picked at
    /// all. The caller MUST have validated first; this never invents a
    /// fallback.
    public func resolve(config: Wire.RemoteProjectConfig) -> Wire.DraftModelSelection? {
        CreateEffortPayload.resolve(
            config: config, selectedModelKey: modelKey, effortPick: effortPick)
    }

    /// The single consolidated submission decision the UI calls —
    /// validation and payload construction in one step so callers can
    /// never misuse the validate/resolve pair (or a double-optional).
    public enum Submission: Sendable {
        /// Truly untouched: `session/create` carries no model key.
        case untouched
        /// Submit this exact payload.
        case payload(Wire.DraftModelSelection)
        /// Refused — the user must re-pick (or reset to 项目默认).
        case blocked(ValidationProblem)
    }

    /// `config` nil = the project config is unavailable. Only a truly
    /// untouched selection may submit through that — anything else
    /// would be a silent project-default the user didn't choose.
    public func submission(config: Wire.RemoteProjectConfig?) -> Submission {
        guard let config else {
            return (modelKey == nil && effortPick == .projectDefault)
                ? .untouched : .blocked(.configUnavailable)
        }
        if let problem = validate(config: config) {
            return .blocked(problem)
        }
        if let payload = resolve(config: config) {
            return .payload(payload)
        }
        return .untouched
    }

    /// Reset to 项目默认 — the recovery path offered next to any
    /// validation error: clears both picks, so the form is a clean,
    /// submittable untouched state again.
    public mutating func resetToDefault() {
        modelKey = nil
        effortPick = .projectDefault
    }
}
