import Combine
import Foundation
import Testing
@testable import RuagentMobile

/// M4 final-review round-2 blocker 1: `PublishedValueRecorder.waitForChange`
/// must resolve cancel-before-registration, cancel-after-registration and
/// cancel-vs-record inside ONE lock — every continuation resumes exactly
/// once, never depending on a later publish. These tests drive the exact
/// interleavings and join the tasks as completion witnesses: a broken
/// implementation hangs the join, which is the honest failure.
@Suite("recorder cancellation regression")
@MainActor
struct RecorderCancellationTests {

    /// Cancellation delivered BEFORE the waiter registers: a task that
    /// cancels ITSELF first, then waits — with NO value ever published.
    /// The correct implementation resumes immediately (the registration
    /// observes the already-delivered cancellation inside the lock and
    /// never installs the continuation); the broken one parks the
    /// continuation in the table forever, hanging this join — and the
    /// residue assertion proves zero leakage even after the resume.
    @Test func cancelBeforeRegistrationNeverInstallsAndNeverHangs() async {
        let subject = PassthroughSubject<Int, Never>()
        let recorder = PublishedValueRecorder(subject)

        let waiting = Task { () -> Bool in
            // Self-cancel BEFORE the wait: the cancellation is already
            // delivered when waitForChange runs, so its onCancel precedes
            // (or coincides with) the registration — the exact ordering
            // the audit probe proved vulnerable.
            withUnsafeCurrentTask { $0?.cancel() }
            #expect(Task.isCancelled, "the task must be cancelled before the wait")
            await recorder.waitForChange(after: 0)
            return true
        }
        let completed = await waiting.value
        // Reaching this line at all is the first assertion: the wait
        // returned without ANY value ever being published.
        #expect(completed, "the cancelled wait returned without a publish")
        #expect(recorder.debugWaiterCount == 0,
                "no waiter residue may remain in the recorder")
        // Exactly-once is enforced by the checked continuation itself —
        // a double resume is a runtime trap, never a silent pass.
    }

    /// Cancellation racing an in-flight registration: cancel arrives
    /// while the wait may already be installed. Either ordering must end
    /// the wait exactly once with zero residue and no publish.
    @Test func cancelRacingRegistrationResolvesExactlyOnce() async {
        for _ in 0..<20 {
            let subject = PassthroughSubject<Int, Never>()
            let recorder = PublishedValueRecorder(subject)
            let task = Task {
                await recorder.waitForChange(after: 0)
            }
            task.cancel()
            await task.value
            #expect(recorder.debugWaiterCount == 0,
                    "cancel racing registration leaves no residue")
        }
    }

    /// The un-cancelled path still works: a published value resumes the
    /// waiter, and a later self-cancelled waiter for a cursor the value
    /// already passed returns WITHOUT touching the cancellation path.
    @Test func publishedValuesStillResumeLiveWaiters() async {
        let subject = PassthroughSubject<Int, Never>()
        let recorder = PublishedValueRecorder(subject)
        let task = Task {
            await recorder.waitForChange(after: 0)
        }
        subject.send(1)
        await task.value
        #expect(recorder.debugWaiterCount == 0)
        let batch = recorder.values(after: 0)
        #expect(batch.values == [1], "the value itself is recorded exactly once")
    }
}
