use std::io;

type Restore = Box<dyn FnMut() -> io::Result<()> + Send>;

/// Restores owned routes and resolver settings in reverse order.
///
/// Each callback must be safe after partial application and should verify
/// ownership before changing settings. Call `restore` to observe failures.
/// Drop provides best-effort rollback if the owner exits early.
#[must_use]
#[derive(Default)]
pub struct RouteDnsGuard {
    changes: Vec<Restore>,
}

impl RouteDnsGuard {
    /// Register rollback before applying a route or DNS change.
    ///
    /// A failed change rolls back the current transaction, including the
    /// failed step, because the OS may have applied part of that step.
    pub fn apply(
        &mut self,
        change: impl FnOnce() -> io::Result<()>,
        restore: impl FnMut() -> io::Result<()> + Send + 'static,
    ) -> io::Result<()> {
        self.changes.push(Box::new(restore));
        if let Err(change_error) = change() {
            return match self.restore() {
                Ok(()) => Err(change_error),
                Err(restore_error) => Err(io::Error::other(format!(
                    "{change_error}; rollback failed: {restore_error}"
                ))),
            };
        }
        Ok(())
    }

    /// Attempt every rollback and retain failed callbacks for retry.
    pub fn restore(&mut self) -> io::Result<()> {
        let mut failures = Vec::new();
        let mut first_error = None;
        while let Some(mut rollback) = self.changes.pop() {
            if let Err(error) = rollback() {
                first_error.get_or_insert(error);
                failures.push(rollback);
            }
        }
        self.changes.extend(failures.into_iter().rev());
        first_error.map_or(Ok(()), Err)
    }
}

impl Drop for RouteDnsGuard {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn rollback_covers_partial_changes_in_reverse_order() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut guard = RouteDnsGuard::default();
        let route = calls.clone();
        guard
            .apply(
                || Ok(()),
                move || {
                    route.lock().unwrap().push("route");
                    Ok(())
                },
            )
            .unwrap();
        let dns = calls.clone();
        let error = guard
            .apply(
                || Err(io::Error::other("DNS setup failed")),
                move || {
                    dns.lock().unwrap().push("dns");
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "DNS setup failed");
        drop(guard);
        assert_eq!(*calls.lock().unwrap(), ["dns", "route"]);
    }

    #[test]
    fn retries_only_failed_restorations() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut guard = RouteDnsGuard::default();
        let route = calls.clone();
        guard
            .apply(
                || Ok(()),
                move || {
                    route.lock().unwrap().push("route");
                    Ok(())
                },
            )
            .unwrap();
        let dns = calls.clone();
        let mut attempts = 0;
        guard
            .apply(
                || Ok(()),
                move || {
                    dns.lock().unwrap().push("dns");
                    attempts += 1;
                    if attempts == 1 {
                        Err(io::Error::other("temporary DNS restoration failure"))
                    } else {
                        Ok(())
                    }
                },
            )
            .unwrap();
        assert!(guard.restore().is_err());
        guard.restore().unwrap();
        drop(guard);
        assert_eq!(*calls.lock().unwrap(), ["dns", "route", "dns"]);
    }
}
