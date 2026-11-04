//! Server panic reporting. The detached server's stderr is /dev/null, so without this hook a panic leaves no trace.

pub(crate) fn install_panic_logging() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let location = info
            .location()
            .map_or_else(|| "unknown".to_owned(), ToString::to_string);
        let message = info.payload_as_str().unwrap_or("non-string panic payload");
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!(
            event = "server.panic",
            subsystem = "server",
            thread = thread.name().unwrap_or("<unnamed>"),
            location = %location,
            message,
            backtrace = %backtrace,
            "server thread panicked"
        );
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    // The main-loop panic save runs inside `Drop` while the thread unwinds. It relies on a nested panic caught there not aborting the process.
    #[test]
    fn nested_panic_caught_inside_drop_during_unwind_does_not_abort() {
        struct CatchesNestedPanic(Arc<AtomicBool>);
        impl Drop for CatchesNestedPanic {
            fn drop(&mut self) {
                assert!(std::thread::panicking());
                let caught = std::panic::catch_unwind(|| panic!("nested panic")).is_err();
                self.0.store(caught, Ordering::SeqCst);
            }
        }

        let caught = Arc::new(AtomicBool::new(false));
        let guard_flag = caught.clone();
        let outer = std::thread::spawn(move || {
            let _guard = CatchesNestedPanic(guard_flag);
            panic!("outer panic");
        })
        .join();

        assert!(outer.is_err());
        assert!(caught.load(Ordering::SeqCst));
    }
}
