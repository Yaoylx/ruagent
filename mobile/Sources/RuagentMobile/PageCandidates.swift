import Foundation

/// Shared missing-row page selection (M4 §5.5.6) — extracted verbatim
/// from the session directory's and the workers panel's automatic
/// bottom-edge paging, which differed only in their row-eligibility
/// predicates.
///
/// The selection contract both consumers share:
/// - the scan starts at the authoritative boundary — the first row
///   without a body after the loaded contiguous prefix;
/// - a witnessed missing target row may move the start forward, but
///   ONLY when the witness still validates against the ordering and
///   the target lies beyond the boundary's own `limit`-row page — a
///   nearby target never jumps the scan past rows the boundary page
///   already covers;
/// - rows failing the caller's eligibility predicate (loaded, failed
///   or already in flight) are skipped rather than billed;
/// - at most `limit` rows are selected, in ordering order.

/// The authoritative first-missing-row position of one ordering.
public struct MissingRowBoundary<ID: Equatable> {
    public var rowId: ID
    public var ordinal: Int

    public init(rowId: ID, ordinal: Int) {
        self.rowId = rowId
        self.ordinal = ordinal
    }
}

/// One exact ordered automatic page, chosen at dispatch time.
public struct MissingRowSelection: Equatable {
    /// Ordinals of the selected missing rows, ascending.
    public var ordinals: [Int]
    /// The ordinal the scan started at.
    public var startOrdinal: Int
    /// Ordinal of the last selected row.
    public var endOrdinal: Int
    /// The validated target ordinal the demand was decided for.
    public var targetOrdinal: Int
}

/// Choose the exact ordered automatic page of missing rows. Returns nil
/// when the boundary does not validate against the ordering — the id at
/// the boundary ordinal must still be the boundary row — or when no
/// eligible missing row exists at or beyond the start.
///
/// - `boundary`: the model's authoritative first-missing position.
/// - `target`: a witnessed missing row as `(id, ordinal)` — the ordinal
///   the caller already witnessed with the mounted id. The ordering is
///   consulted only to validate that witness, never scanned; an
///   unvalidated witness falls back to the boundary itself.
/// - `isEligible`: the caller's row predicate — the directory looks at
///   generation and window serial of covering reads, the workers panel
///   at whether a read ticket covers the id. Loaded, failed and
///   in-flight rows must all answer false.
public func selectMissingRows<ID: Equatable>(
    order: [ID],
    boundary: MissingRowBoundary<ID>,
    target: (id: ID, ordinal: Int)?,
    isEligible: (ID) -> Bool,
    limit: Int = 30
) -> MissingRowSelection? {
    guard boundary.ordinal >= 0,
          boundary.ordinal < order.count,
          order[boundary.ordinal] == boundary.rowId else { return nil }
    let targetOrdinal: Int
    if let target {
        // The caller passes the ordinal it already witnessed with the
        // mounted id; the ordering is consulted only to validate that
        // witness, never scanned per frame or per focus callback.
        let witnessed: Int?
        if target.ordinal >= 0,
           target.ordinal < order.count,
           order[target.ordinal] == target.id {
            witnessed = target.ordinal
        } else {
            witnessed = nil
        }
        if let witnessed, witnessed >= boundary.ordinal {
            targetOrdinal = witnessed
        } else {
            targetOrdinal = boundary.ordinal
        }
    } else {
        targetOrdinal = boundary.ordinal
    }
    let startOrdinal = targetOrdinal >= boundary.ordinal + limit ? targetOrdinal : boundary.ordinal
    var ordinals: [Int] = []
    ordinals.reserveCapacity(limit)
    var endOrdinal = startOrdinal - 1
    for ordinal in startOrdinal..<order.count {
        let id = order[ordinal]
        guard isEligible(id) else { continue }
        ordinals.append(ordinal)
        endOrdinal = ordinal
        if ordinals.count == limit { break }
    }
    guard !ordinals.isEmpty else { return nil }
    return MissingRowSelection(ordinals: ordinals,
                               startOrdinal: startOrdinal,
                               endOrdinal: endOrdinal,
                               targetOrdinal: targetOrdinal)
}
