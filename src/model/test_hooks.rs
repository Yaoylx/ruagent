//! Test-only injection point for the input-commit boundary of the
//! Responses request chain: a test installs a one-shot closure on its own
//! thread and the production chain consumes it exactly once, at the exact
//! statement where it fires today. Never compiled into the shipped binary.

thread_local! {
    static AFTER_INPUT_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn install_after_input_commit(hook: impl FnOnce() + 'static) {
    AFTER_INPUT_COMMIT.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
}

pub(crate) fn after_input_commit() {
    let hook = AFTER_INPUT_COMMIT.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}
