//! Cross-thread cancellation and interruption of database attachments.
use super::{simple::TypeConnectionContainer, Connection, SimpleConnection};
use crate::FbError;

use std::sync::{atomic::AtomicBool, Arc, Mutex};

/// One-shot callback that interrupts a disposable attachment.
pub type AttachmentInterrupt = Box<dyn FnOnce() -> Result<(), FbError> + Send>;
type StatementInterrupt = Box<dyn Fn() -> Result<(), FbError> + Send>;

struct StatementInterrupts {
    cancel: StatementInterrupt,
    abort: StatementInterrupt,
}

struct StatementControl {
    interrupts: Mutex<Option<StatementInterrupts>>,
    aborted: std::sync::atomic::AtomicBool,
}

/// A cross-thread control for cancelling work on a single attachment.
/// Revoke it when the operation finishes, before reusing the attachment.
#[derive(Clone)]
pub struct StatementCancelHandle(Arc<StatementControl>);

impl StatementCancelHandle {
    /// Request cancellation while this attachment and command still own the handle.
    pub fn request(&self) -> Result<bool, FbError> {
        let slot = self
            .0
            .interrupts
            .lock()
            .map_err(|_| "Statement cancellation lock is unavailable")?;
        if let Some(interrupts) = slot.as_ref() {
            (interrupts.cancel)()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Forcibly disconnect this command's attachment, discarding its transaction.
    /// The callback is consumed while holding the revocation lock, so a stale
    /// handle cannot disconnect a later command or outlive its attachment.
    pub fn abort(&self) -> Result<bool, FbError> {
        let mut slot = self
            .0
            .interrupts
            .lock()
            .map_err(|_| "Statement cancellation lock is unavailable")?;
        let Some(interrupts) = slot.take() else {
            return Ok(false);
        };
        (interrupts.abort)()?;
        self.0
            .aborted
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(true)
    }

    pub fn was_aborted(&self) -> bool {
        self.0.aborted.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Disable all outstanding copies, waiting for any in-flight callback.
    pub fn revoke(&self) {
        self.0
            .interrupts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

fn install_statement_cancel<C: rsfbclient_core::FirebirdClient>(
    connection: &mut Connection<C>,
    interrupt: StatementInterrupt,
    abort: StatementInterrupt,
) -> StatementCancelHandle {
    if let Some(old) = connection.statement_cancel.take() {
        old.revoke();
    }
    let handle = StatementCancelHandle(Arc::new(StatementControl {
        interrupts: Mutex::new(Some(StatementInterrupts {
            cancel: interrupt,
            abort,
        })),
        aborted: std::sync::atomic::AtomicBool::new(false),
    }));
    connection.statement_cancel = Some(handle.clone());
    handle
}

impl SimpleConnection {
    /// Request cancellation of an active operation without disconnecting.
    pub fn statement_cancel_handle(&mut self) -> Result<StatementCancelHandle, FbError> {
        let handle = match &mut self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(connection) => {
                let interrupt = unsafe {
                    connection.cli.attachment_cancel(
                        connection.handle,
                        rsfbclient_core::ibase::fb_cancel_raise as u16,
                    )?
                };
                let abort = unsafe {
                    connection.cli.attachment_cancel(
                        connection.handle,
                        rsfbclient_core::ibase::fb_cancel_abort as u16,
                    )?
                };
                install_statement_cancel(connection, interrupt, abort)
            }
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(connection) => {
                let interrupt = unsafe {
                    connection.cli.attachment_cancel(
                        connection.handle,
                        rsfbclient_core::ibase::fb_cancel_raise as u16,
                    )?
                };
                let abort = unsafe {
                    connection.cli.attachment_cancel(
                        connection.handle,
                        rsfbclient_core::ibase::fb_cancel_abort as u16,
                    )?
                };
                install_statement_cancel(connection, interrupt, abort)
            }
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(connection) => {
                let interrupt = connection.cli.statement_interrupt()?;
                let socket = connection.cli.clone_socket()?;
                let abort = Box::new(move || {
                    socket.shutdown(std::net::Shutdown::Both)?;
                    Ok(())
                });
                install_statement_cancel(connection, interrupt, abort)
            }
        };
        Ok(handle)
    }

    /// Interrupt work on a disposable connection from another thread.
    ///
    /// # Safety
    /// The callback must be discarded or finished before the connection is
    /// closed, dropped, or replaced.
    pub unsafe fn disposable_interrupt(&self) -> Result<AttachmentInterrupt, FbError> {
        match &self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(connection) => unsafe {
                let abort = connection.cli.attachment_cancel(
                    connection.handle,
                    rsfbclient_core::ibase::fb_cancel_abort as u16,
                )?;
                Ok(Box::new(move || abort()))
            },
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(connection) => unsafe {
                let abort = connection.cli.attachment_cancel(
                    connection.handle,
                    rsfbclient_core::ibase::fb_cancel_abort as u16,
                )?;
                Ok(Box::new(move || abort()))
            },
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(connection) => {
                let socket = connection.cli.clone_socket()?;
                Ok(Box::new(move || {
                    socket.shutdown(std::net::Shutdown::Both)?;
                    Ok(())
                }))
            }
        }
    }
}

impl SimpleConnection {
    /// Close the connection, interrupting a supported remote transport if it
    /// exceeds the deadline. Embedded attachments and native connections without
    /// a private TCP relay close normally.
    pub fn close_with_timeout(self, timeout: std::time::Duration) -> Result<(), FbError> {
        let (result, deadline) = watch_transport(
            self.transport_shutdown(),
            timeout,
            None,
            "Firebird attachment close timed out",
            || self.close(),
        );
        deadline.map_or(result, Err)
    }

    /// Run work with a connection deadline. When it expires, the transport is
    /// disconnected and the caller must discard this connection.
    ///
    /// The operation result and deadline diagnostic are returned separately:
    /// a successful response can race the deadline. The remote outcome of a
    /// write whose response was lost cannot be inferred from an I/O error.
    /// Embedded and native attachments without a private TCP relay run normally.
    pub fn with_transport_timeout<T>(
        &mut self,
        timeout: std::time::Duration,
        operation: impl FnOnce(&mut Self) -> T,
    ) -> (T, Option<FbError>) {
        watch_transport(
            self.transport_shutdown(),
            timeout,
            None,
            "Firebird transport timed out",
            || operation(self),
        )
    }

    /// Run one operation and close this connection under a single deadline.
    ///
    /// Cancellation or timeout shuts down the connection's own socket or
    /// private relay, including during detach. Embedded connections and native
    /// connections without a private relay require cooperative cancellation.
    /// The operation still runs if cancellation was already requested. Check
    /// the flag before issuing work that must not start after cancellation.
    ///
    /// Returns the operation result, the close result and any interruption
    /// separately. An interrupted write may have reached the server.
    pub fn run_disposable<T>(
        mut self,
        timeout: std::time::Duration,
        cancelled: &AtomicBool,
        operation: impl FnOnce(&mut Self) -> T,
    ) -> (T, Result<(), FbError>, Option<FbError>) {
        let ((value, closed), stop) = watch_transport(
            self.transport_shutdown(),
            timeout,
            Some(cancelled),
            "Firebird transport timed out",
            || (operation(&mut self), self.close()),
        );
        (value, closed, stop)
    }

    fn transport_shutdown(&self) -> Option<AttachmentInterrupt> {
        match &self.inner {
            #[cfg(feature = "linking")]
            TypeConnectionContainer::NativeDynLink(_) => None,
            #[cfg(feature = "dynamic_loading")]
            TypeConnectionContainer::NativeDynLoad(connection) => connection.cli.relay_shutdown(),
            #[cfg(feature = "pure_rust")]
            TypeConnectionContainer::PureRust(connection) => {
                let socket = connection.cli.clone_socket().ok()?;
                Some(Box::new(move || {
                    socket.shutdown(std::net::Shutdown::Both)?;
                    Ok(())
                }))
            }
        }
    }
}

fn watch_transport<T>(
    shutdown: Option<AttachmentInterrupt>,
    timeout: std::time::Duration,
    cancelled: Option<&AtomicBool>,
    diagnostic: &str,
    operation: impl FnOnce() -> T,
) -> (T, Option<FbError>) {
    use std::{io, sync::mpsc, thread};

    let Some(shutdown) = shutdown else {
        return (operation(), None);
    };

    thread::scope(|scope| {
        let (done, pending) = mpsc::channel::<()>();
        let started = std::time::Instant::now();
        let watchdog = thread::Builder::new().spawn_scoped(scope, move || loop {
            let remaining = timeout.saturating_sub(started.elapsed());
            let interval = if cancelled.is_some() {
                remaining.min(std::time::Duration::from_millis(25))
            } else {
                remaining
            };
            if pending.recv_timeout(interval) != Err(mpsc::RecvTimeoutError::Timeout) {
                return None;
            }
            if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                return Some((
                    io::ErrorKind::Interrupted,
                    "Firebird operation cancelled",
                    shutdown(),
                ));
            }
            if started.elapsed() >= timeout {
                return Some((io::ErrorKind::TimedOut, diagnostic, shutdown()));
            }
        });
        let watchdog = match watchdog {
            Ok(watchdog) => watchdog,
            Err(error) => return (operation(), Some(error.into())),
        };
        let result = operation();
        drop(done);
        let deadline = match watchdog.join() {
            Ok(None) => None,
            Ok(Some((kind, diagnostic, shutdown))) => {
                let message = match shutdown {
                    Ok(()) => diagnostic.to_owned(),
                    Err(error) => format!("{diagnostic}; transport shutdown failed: {error}"),
                };
                Some(io::Error::new(kind, message).into())
            }
            Err(_) => Some("Firebird transport watchdog failed".into()),
        };
        (result, deadline)
    })
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use std::{io, sync::mpsc, time::Duration};

    #[test]
    fn deadline_invokes_shutdown_only_for_pending_work() {
        let (interrupt, blocked) = mpsc::channel();
        let (result, diagnostic) = watch_transport(
            Some(Box::new(move || {
                interrupt.send(()).map_err(|error| error.to_string().into())
            })),
            Duration::from_millis(50),
            None,
            "test deadline",
            || blocked.recv_timeout(Duration::from_secs(5)),
        );
        assert_eq!(result, Ok(()));
        assert!(matches!(
            diagnostic,
            Some(FbError::Io(error))
                if error.kind() == io::ErrorKind::TimedOut && error.to_string() == "test deadline"
        ));

        let (value, diagnostic) = watch_transport(
            Some(Box::new(|| {
                Err("completed operations must not shut down the socket".into())
            })),
            Duration::from_secs(5),
            None,
            "test deadline",
            || 42,
        );
        assert_eq!(value, 42);
        assert!(diagnostic.is_none());
    }

    #[test]
    fn cancellation_interrupts_pending_work_before_the_deadline() {
        let cancelled = AtomicBool::new(false);
        let (interrupt, blocked) = mpsc::channel();
        let (result, diagnostic) = watch_transport(
            Some(Box::new(move || {
                interrupt.send(()).map_err(|error| error.to_string().into())
            })),
            Duration::from_secs(30),
            Some(&cancelled),
            "test deadline",
            || {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                blocked.recv_timeout(Duration::from_secs(5))
            },
        );
        assert_eq!(result, Ok(()));
        assert!(matches!(
            diagnostic,
            Some(FbError::Io(error)) if error.kind() == io::ErrorKind::Interrupted
        ));
    }

    #[cfg(feature = "pure_rust")]
    #[test]
    fn remote_query_and_detach_stop_when_firebird_stops_replying() -> Result<(), FbError> {
        use crate::Queryable;
        use std::{
            io::Read,
            net::{Shutdown, TcpListener, TcpStream},
            time::Instant,
        };

        for detach in [false, true] {
            let proxy = TcpListener::bind(("127.0.0.1", 0))?;
            let port = proxy.local_addr()?.port();
            let server = TcpStream::connect(("127.0.0.1", 3050))?;
            let ignore_replies = std::sync::atomic::AtomicBool::new(false);
            std::thread::scope(|scope| -> Result<(), FbError> {
                let ignore_replies = &ignore_replies;
                let relay = scope.spawn(move || -> io::Result<()> {
                    use std::io::Write;
                    let (mut client, _) = proxy.accept()?;
                    client.set_read_timeout(Some(Duration::from_secs(5)))?;
                    let mut replies = server.try_clone()?;
                    let mut downstream = client.try_clone()?;
                    let writer = scope.spawn(move || -> io::Result<()> {
                        let mut buffer = [0u8; 4096];
                        loop {
                            let size = replies.read(&mut buffer)?;
                            if size == 0 {
                                return Ok(());
                            }
                            if !ignore_replies.load(std::sync::atomic::Ordering::Acquire) {
                                downstream.write_all(&buffer[..size])?;
                            }
                        }
                    });
                    let result = io::copy(&mut client, &mut &server);
                    let _ = server.shutdown(Shutdown::Both);
                    let _ = client.shutdown(Shutdown::Both);
                    let _ = writer.join().unwrap();
                    result.map(|_| ())
                });

                let mut conn: SimpleConnection = crate::builder_pure_rust()
                    .host("127.0.0.1")
                    .port(port)
                    .connect()?
                    .into();
                ignore_replies.store(true, std::sync::atomic::Ordering::Release);
                let deadline = Duration::from_millis(100);
                let started = Instant::now();
                let diagnostic = if detach {
                    conn.close_with_timeout(deadline).err()
                } else {
                    let (result, diagnostic) = conn.with_transport_timeout(deadline, |conn| {
                        conn.query_first::<_, (i32,)>("SELECT 1 FROM RDB$DATABASE", ())
                    });
                    assert!(result.is_err());
                    drop(conn);
                    diagnostic
                };
                assert!(
                    matches!(diagnostic, Some(FbError::Io(error)) if error.kind() == io::ErrorKind::TimedOut)
                );
                assert!(
                    started.elapsed() < Duration::from_secs(4),
                    "the operation outlasted its transport deadline"
                );
                relay.join().unwrap()?;
                Ok(())
            })?;
        }
        Ok(())
    }
}
