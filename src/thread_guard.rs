//! Keeps pg_ripple's hook and transaction callbacks inert off the backend's own thread.
//!
//! Extensions such as pg_duckdb (parallel Postgres scans) and pg_ducklake run the Postgres
//! executor, SPI and transaction machinery on a helper thread while the backend thread waits.
//! Postgres then calls this extension's `ExecutorEnd` hook and transaction callbacks there.
//! pgrx aborts the whole server on any Postgres call from a second thread, and the dictionary
//! cache and mutation journal are thread-local, so nothing done on such a thread could be
//! consistent anyway. Each entry point therefore checks `is_foreign()` first and, on a helper
//! thread, does no pgrx call at all (the `ExecutorEnd` hook only chains to the next hook).

use std::sync::OnceLock;
use std::thread::{self, ThreadId};

static BACKEND_THREAD: OnceLock<ThreadId> = OnceLock::new();

/// Remembers the thread running `_PG_init` as the backend thread (fork keeps its id).
pub(crate) fn init() {
    let _ = BACKEND_THREAD.set(thread::current().id());
}

#[inline]
pub(crate) fn is_foreign() -> bool {
    BACKEND_THREAD.get().is_some_and(|id| *id != thread::current().id())
}

/// Declared directly: the wrapped `pg_sys::standard_ExecutorEnd` runs pgrx's thread check.
pub(crate) mod unchecked {
    unsafe extern "C-unwind" {
        #[link_name = "standard_ExecutorEnd"]
        pub(crate) fn standard_executor_end(query_desc: *mut pgrx::pg_sys::QueryDesc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_threads_other_than_the_initializing_one_are_foreign() {
        init();
        assert!(!is_foreign());
        assert!(thread::spawn(is_foreign).join().unwrap());
        assert!(!is_foreign());
    }
}
