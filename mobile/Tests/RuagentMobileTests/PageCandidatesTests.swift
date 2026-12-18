import Foundation
import Testing
@testable import RuagentMobile

/// §5.5.7 PageCandidates: pure-function cases of the shared missing-row
/// selection — boundary validation, ineligible-row skipping, the
/// 30-row cap and the nearby-target no-jump rule. No drives, no waits:
/// the function is synchronous and total.
@Suite struct PageCandidatesTests {

    /// The scan starts exactly at the authoritative boundary row and
    /// walks the ordering from there.
    @Test func selectionStartsAtBoundary() {
        let order = (0..<5).map { "row-\($0)" }
        let selection = selectMissingRows(
            order: order,
            boundary: MissingRowBoundary(rowId: "row-2", ordinal: 2),
            target: nil,
            isEligible: { _ in true })
        #expect(selection?.ordinals == [2, 3, 4])
        #expect(selection?.startOrdinal == 2)
        #expect(selection?.endOrdinal == 4)
        #expect(selection?.targetOrdinal == 2)
    }

    /// Rows failing the eligibility predicate are skipped without being
    /// billed — loaded, failed or in-flight alike, the predicate is the
    /// only authority — and the boundary itself must validate: a stale
    /// boundary id at its ordinal selects nothing.
    @Test func ineligibleRowsAreSkippedAndBoundaryValidates() {
        let order = (0..<6).map { "row-\($0)" }
        let selection = selectMissingRows(
            order: order,
            boundary: MissingRowBoundary(rowId: "row-1", ordinal: 1),
            target: nil,
            isEligible: { id in id != "row-1" && id != "row-3" && id != "row-4" })
        #expect(selection?.ordinals == [2, 5],
                "row-1 is ineligible at its own boundary and the gaps never bill")

        // A boundary whose id no longer sits at its ordinal is not a
        // boundary at all: the whole selection is void, never a guess.
        let stale = selectMissingRows(
            order: order,
            boundary: MissingRowBoundary(rowId: "row-9", ordinal: 1),
            target: nil,
            isEligible: { _ in true })
        #expect(stale == nil)

        // Out-of-range ordinals are equally invalid.
        let outOfRange = selectMissingRows(
            order: order,
            boundary: MissingRowBoundary(rowId: "row-1", ordinal: 99),
            target: nil,
            isEligible: { _ in true })
        #expect(outOfRange == nil)
    }

    /// At most thirty rows are selected, in ordering order — the exact
    /// wire cap both consumers share.
    @Test func selectionCapsAtThirty() {
        let order = (0..<50).map { "row-\($0)" }
        let selection = selectMissingRows(
            order: order,
            boundary: MissingRowBoundary(rowId: "row-0", ordinal: 0),
            target: nil,
            isEligible: { _ in true })
        #expect(selection?.ordinals.count == 30)
        #expect(selection?.ordinals == Array(0..<30))
        #expect(selection?.endOrdinal == 29)
    }

    /// A witnessed target inside the boundary's own 30-row page never
    /// jumps the scan forward — the page starting at the boundary
    /// already covers it. Only a target beyond that page moves the start.
    @Test func nearbyTargetNeverJumps() {
        let order = (0..<60).map { "row-\($0)" }

        // Target at ordinal 10 — inside the boundary page [0, 30):
        // the scan still starts at the boundary itself.
        let near = selectMissingRows(
            order: order,
            boundary: MissingRowBoundary(rowId: "row-0", ordinal: 0),
            target: (id: "row-10", ordinal: 10),
            isEligible: { _ in true })
        #expect(near?.startOrdinal == 0, "a target inside the boundary page must not jump")
        #expect(near?.targetOrdinal == 10)
        #expect(near?.ordinals.first == 0)

        // Target at ordinal 31 — beyond the boundary page: the scan
        // starts exactly at the witnessed row.
        let far = selectMissingRows(
            order: order,
            boundary: MissingRowBoundary(rowId: "row-0", ordinal: 0),
            target: (id: "row-31", ordinal: 31),
            isEligible: { _ in true })
        #expect(far?.startOrdinal == 31)
        #expect(far?.ordinals.first == 31)

        // A witness that no longer validates against the ordering —
        // the id moved away from its hinted ordinal — falls back to
        // the boundary, never to a scan of the ordering.
        let invalid = selectMissingRows(
            order: order,
            boundary: MissingRowBoundary(rowId: "row-0", ordinal: 0),
            target: (id: "row-40", ordinal: 10),
            isEligible: { _ in true })
        #expect(invalid?.startOrdinal == 0)
        #expect(invalid?.targetOrdinal == 0,
                "an unvalidated witness is no witness at all")
    }
}
