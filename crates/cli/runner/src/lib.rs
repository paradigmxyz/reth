//! A CLI runner using the selected async primitives.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/paradigmxyz/reth/main/assets/reth-docs.png",
    html_favicon_url = "https://avatars0.githubusercontent.com/u/97369466?s=256",
    issue_tracker_base_url = "https://github.com/paradigmxyz/reth/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

//! Entrypoint for running commands.

use reth_concurrency::{
    _async::task::JoinHandle,
    sync::{mpsc, thread},
};
use reth_tasks::{PanickedTaskError, TaskExecutor};
use std::{
    future::Future,
    pin::{pin, Pin},
    time::Duration,
};
use tracing::{debug, error, warn};

#[cfg(not(all(feature = "fuzz", dst)))]
use tracing::info;

/// Executes CLI commands.
///
/// Provides utilities for running a cli command to completion.
#[derive(Debug)]
pub struct CliRunner {
    config: CliRunnerConfig,
    runtime: reth_tasks::Runtime,
}

impl CliRunner {
    /// Attempts to create a new [`CliRunner`] using the default
    /// [`Runtime`](reth_tasks::Runtime).
    ///
    /// The default runtime is multi-threaded, with both I/O and time drivers enabled.
    pub fn try_default_runtime() -> Result<Self, reth_tasks::RuntimeBuildError> {
        Self::try_with_runtime_config(reth_tasks::RuntimeConfig::default())
    }

    /// Creates a new [`CliRunner`] with the given [`RuntimeConfig`](reth_tasks::RuntimeConfig).
    pub fn try_with_runtime_config(
        config: reth_tasks::RuntimeConfig,
    ) -> Result<Self, reth_tasks::RuntimeBuildError> {
        let runtime = reth_tasks::RuntimeBuilder::new(config).build()?;
        Ok(Self { config: CliRunnerConfig::default(), runtime })
    }

    /// Sets the [`CliRunnerConfig`] for this runner.
    pub const fn with_config(mut self, config: CliRunnerConfig) -> Self {
        self.config = config;
        self
    }

    /// Returns a clone of the underlying [`Runtime`](reth_tasks::Runtime).
    pub fn runtime(&self) -> reth_tasks::Runtime {
        self.runtime.clone()
    }

    /// Executes an async block on the runtime and blocks until completion.
    pub fn block_on<F, T>(&self, fut: F) -> T
    where
        F: Future<Output = T>,
    {
        self.runtime.handle().block_on(Box::pin(fut) as Pin<Box<dyn Future<Output = T> + '_>>)
    }

    /// Executes the given _async_ command on the tokio runtime until the command future resolves
    /// or, unless [`CliRunnerConfig::handle_signals`] is disabled, until the process receives a
    /// `SIGINT` or `SIGTERM` signal.
    ///
    /// Tasks spawned by the command via the [`TaskExecutor`] are shut down and an attempt is made
    /// to drive their shutdown to completion after the command has finished.
    pub fn run_command_until_exit<F, E>(
        self,
        command: impl FnOnce(CliContext) -> F,
    ) -> Result<(), E>
    where
        F: Future<Output = Result<(), E>>,
        E: Send
            + Sync
            + std::fmt::Display
            + From<std::io::Error>
            + From<reth_tasks::PanickedTaskError>
            + 'static,
    {
        let (context, task_manager_handle) = cli_context(&self.runtime);
        self.run_until_exit(task_manager_handle, Box::pin(command(context)))
    }

    /// Runs the type-erased command until it finished or ctrl-c was fired, then shuts down.
    fn run_until_exit<E>(
        self,
        task_manager_handle: JoinHandle<Result<(), PanickedTaskError>>,
        command: Pin<Box<dyn Future<Output = Result<(), E>> + '_>>,
    ) -> Result<(), E>
    where
        E: Send
            + Sync
            + std::fmt::Display
            + From<std::io::Error>
            + From<reth_tasks::PanickedTaskError>
            + 'static,
    {
        // Executes the command until it finished or ctrl-c was fired
        let command_res = self.runtime.handle().block_on(run_to_completion_or_panic(
            task_manager_handle,
            run_until_signal(&self.config, &self.runtime, command),
        ));

        if let Err(err) = &command_res {
            error!(target: "reth::cli", %err, "shutting down due to error");
        } else {
            debug!(target: "reth::cli", "shutting down gracefully");
            // after the command has finished or exit signal was received we shutdown the
            // runtime which fires the shutdown signal to all tasks spawned via the task
            // executor and awaiting on tasks spawned with graceful shutdown
            self.runtime.graceful_shutdown_with_timeout(self.config.graceful_shutdown_timeout);
        }

        runtime_shutdown(self.runtime, true);

        command_res
    }

    /// Executes a command in a blocking context with access to `CliContext`.
    ///
    /// See [`Runtime::spawn_blocking`](reth_concurrency::_async::runtime::Runtime::spawn_blocking).
    pub fn run_blocking_command_until_exit<F, E>(
        self,
        command: impl FnOnce(CliContext) -> F + Send + 'static,
    ) -> Result<(), E>
    where
        F: Future<Output = Result<(), E>> + Send + 'static,
        E: Send
            + Sync
            + std::fmt::Display
            + From<std::io::Error>
            + From<reth_tasks::PanickedTaskError>
            + 'static,
    {
        self.run_blocking_until_exit(Box::new(move |context| Box::pin(command(context))))
    }

    /// Runs the type-erased command on the blocking thread pool until it finished or ctrl-c was
    /// fired, then shuts down.
    fn run_blocking_until_exit<E>(
        self,
        command: Box<dyn FnOnce(CliContext) -> BoxedCommand<E> + Send>,
    ) -> Result<(), E>
    where
        E: Send
            + Sync
            + std::fmt::Display
            + From<std::io::Error>
            + From<reth_tasks::PanickedTaskError>
            + 'static,
    {
        let (context, task_manager_handle) = cli_context(&self.runtime);

        // Spawn the command on the blocking thread pool
        let handle = self.runtime.handle().clone();
        let command_handle = self.runtime.spawn_blocking(move || handle.block_on(command(context)));

        // Wait for the command to complete or ctrl-c
        let command_res = self.runtime.handle().block_on(run_to_completion_or_panic(
            task_manager_handle,
            run_until_signal(&self.config, &self.runtime, async move {
                command_handle.await.expect("Failed to join blocking task")
            }),
        ));

        if let Err(err) = &command_res {
            error!(target: "reth::cli", %err, "shutting down due to error");
        } else {
            debug!(target: "reth::cli", "shutting down gracefully");
            self.runtime.graceful_shutdown_with_timeout(self.config.graceful_shutdown_timeout);
        }

        runtime_shutdown(self.runtime, true);

        command_res
    }

    /// Executes a regular future until completion or until external signal received.
    pub fn run_until_ctrl_c<F, E>(self, fut: F) -> Result<(), E>
    where
        F: Future<Output = Result<(), E>>,
        E: Send + Sync + From<std::io::Error> + 'static,
    {
        self.runtime.handle().block_on(run_until_ctrl_c(
            Box::pin(fut) as Pin<Box<dyn Future<Output = Result<(), E>> + '_>>
        ))?;
        Ok(())
    }

    /// Executes a regular future as a spawned blocking task until completion or until external
    /// signal received.
    ///
    /// See [`Runtime::spawn_blocking`](reth_concurrency::_async::runtime::Runtime::spawn_blocking).
    pub fn run_blocking_until_ctrl_c<F, E>(self, fut: F) -> Result<(), E>
    where
        F: Future<Output = Result<(), E>> + Send + 'static,
        E: Send + Sync + From<std::io::Error> + 'static,
    {
        self.run_blocking_until_ctrl_c_boxed(Box::pin(fut))
    }

    fn run_blocking_until_ctrl_c_boxed<E>(self, fut: BoxedCommand<E>) -> Result<(), E>
    where
        E: Send + Sync + From<std::io::Error> + 'static,
    {
        let handle = self.runtime.handle().clone();
        let mut command = self.runtime.spawn_blocking(move || handle.block_on(fut));
        let res = self.runtime.handle().block_on(run_until_ctrl_c(async {
            (&mut command).await.expect("Failed to join task")
        }));

        // A finished command waits so its tasks close the database before exit; a signal exits
        // right away because the blocking command thread cannot be cancelled.
        runtime_shutdown(self.runtime, command.is_finished());

        res
    }
}

/// A type-erased command future, so that code driving it is not instantiated per command.
type BoxedCommand<E> = Pin<Box<dyn Future<Output = Result<(), E>> + Send>>;

/// Extracts the task manager handle from the runtime and creates the [`CliContext`].
fn cli_context(
    runtime: &reth_tasks::Runtime,
) -> (CliContext, JoinHandle<Result<(), PanickedTaskError>>) {
    let handle =
        runtime.take_task_manager_handle().expect("Runtime must contain a TaskManager handle");
    let context = CliContext { task_executor: runtime.clone() };
    (context, handle)
}

/// Additional context provided by the [`CliRunner`] when executing commands
#[derive(Debug)]
pub struct CliContext {
    /// Used to execute/spawn tasks
    pub task_executor: TaskExecutor,
}

/// Default timeout for graceful shutdown of tasks.
const DEFAULT_GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Configuration for [`CliRunner`].
#[derive(Debug, Clone)]
pub struct CliRunnerConfig {
    /// Timeout for graceful shutdown of tasks.
    ///
    /// After the command completes, this is the maximum time to wait for spawned tasks
    /// to finish before forcefully terminating them.
    pub graceful_shutdown_timeout: Duration,
    /// Whether the runner stops a command when the process receives `SIGINT` or `SIGTERM`.
    ///
    /// Enabled by default. When disabled, [`CliRunner::run_command_until_exit`] and
    /// [`CliRunner::run_blocking_command_until_exit`] only stop once the command resolves, so the
    /// command must handle these signals itself, for example to stop components that depend on
    /// the spawned tasks before their graceful shutdown starts.
    pub handle_signals: bool,
    /// Whether the runner, on the first `SIGINT` or `SIGTERM`, asks the command to stop through
    /// [`Runtime::on_shutdown_request`](reth_tasks::Runtime::on_shutdown_request) and waits up to
    /// [`CliRunnerConfig::graceful_shutdown_timeout`] for it, instead of dropping it at once.
    ///
    /// Disabled by default. A second signal drops the command, and so does the first one while
    /// the command has not called `on_shutdown_request`, as during startup.
    pub request_shutdown: bool,
}

impl Default for CliRunnerConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl CliRunnerConfig {
    /// Creates a new config with default values.
    pub const fn new() -> Self {
        Self {
            graceful_shutdown_timeout: DEFAULT_GRACEFUL_SHUTDOWN_TIMEOUT,
            handle_signals: true,
            request_shutdown: false,
        }
    }

    /// Sets the graceful shutdown timeout.
    pub const fn with_graceful_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.graceful_shutdown_timeout = timeout;
        self
    }

    /// Sets whether the runner stops a command on `SIGINT` or `SIGTERM`.
    ///
    /// See [`CliRunnerConfig::handle_signals`].
    pub const fn with_signal_handling(mut self, handle_signals: bool) -> Self {
        self.handle_signals = handle_signals;
        self
    }

    /// Sets whether the runner asks the command to stop on a signal before dropping it.
    ///
    /// See [`CliRunnerConfig::request_shutdown`].
    pub const fn with_shutdown_request(mut self, request_shutdown: bool) -> Self {
        self.request_shutdown = request_shutdown;
        self
    }
}

/// Runs the given future to completion or until a critical task panicked.
///
/// Returns the error if a task panicked, or the given future returned an error.
async fn run_to_completion_or_panic<F, E>(
    task_manager_handle: JoinHandle<Result<(), PanickedTaskError>>,
    fut: F,
) -> Result<(), E>
where
    F: Future<Output = Result<(), E>>,
    E: Send + Sync + From<reth_tasks::PanickedTaskError> + 'static,
{
    let fut = pin!(fut);
    reth_concurrency::_async::select! {
        task_manager_result = task_manager_handle => {
            if let Ok(Err(panicked_error)) = task_manager_result {
                return Err(panicked_error.into());
            }
        },
        res = fut => res?,
    }
    Ok(())
}

/// Runs the future to completion, and with `handle_signals` stops early on the signals
/// [`run_until_ctrl_c`] handles: at once, or with `request_shutdown` after asking the command to
/// stop and waiting for it.
async fn run_until_signal<F, E>(
    config: &CliRunnerConfig,
    runtime: &reth_tasks::Runtime,
    fut: F,
) -> Result<(), E>
where
    F: Future<Output = Result<(), E>>,
    E: Send + Sync + 'static + From<std::io::Error>,
{
    if !config.handle_signals {
        return fut.await
    }
    if !config.request_shutdown {
        return run_until_ctrl_c(fut).await
    }

    let mut fut = pin!(fut);
    let mut finished = false;
    run_until_ctrl_c(async {
        let res = fut.as_mut().await;
        finished = true;
        res
    })
    .await?;
    if finished {
        return Ok(())
    }

    // Nothing acts on the request, so waiting would only delay the shutdown.
    if !runtime.request_shutdown() {
        return Ok(())
    }
    let timeout = config.graceful_shutdown_timeout;
    run_until_ctrl_c(async {
        reth_concurrency::_async::time::timeout(timeout, fut).await.unwrap_or_else(|_| {
            warn!(target: "reth::cli", ?timeout, "command did not stop after the shutdown request");
            Ok(())
        })
    })
    .await
}

/// Runs the future to completion or until:
/// - `ctrl-c` is received.
/// - `SIGTERM` is received (unix only).
async fn run_until_ctrl_c<F, E>(fut: F) -> Result<(), E>
where
    F: Future<Output = Result<(), E>>,
    E: Send + Sync + 'static + From<std::io::Error>,
{
    #[cfg(all(feature = "fuzz", dst))]
    return fut.await;

    #[cfg(not(all(feature = "fuzz", dst)))]
    {
        let ctrl_c = tokio::signal::ctrl_c();

        #[cfg(unix)]
        {
            let mut stream =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            let sigterm = stream.recv();
            let sigterm = pin!(sigterm);
            let ctrl_c = pin!(ctrl_c);
            let fut = pin!(fut);

            reth_concurrency::_async::select! {
                _ = ctrl_c => {
                    info!(target: "reth::cli", "Received ctrl-c");
                },
                _ = sigterm => {
                    info!(target: "reth::cli", "Received SIGTERM");
                },
                res = fut => res?,
            }
        }

        #[cfg(not(unix))]
        {
            let ctrl_c = pin!(ctrl_c);
            let fut = pin!(fut);

            reth_concurrency::_async::select! {
                _ = ctrl_c => {
                    info!(target: "reth::cli", "Received ctrl-c");
                },
                res = fut => res?,
            }
        }

        Ok(())
    }
}

/// Default timeout for waiting on the tokio runtime to shut down.
const DEFAULT_RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Shut down the given [`Runtime`](reth_tasks::Runtime), and wait for it if `wait` is set.
///
/// Shuts down the owned tokio runtime even if tasks retain clones of the shared handle.
/// Pool teardown can block, so it runs on a separate thread, selected logically in DST.
fn runtime_shutdown(rt: reth_tasks::Runtime, wait: bool) {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("rt-shutdown".to_string())
        .spawn(move || {
            rt.shutdown_timeout(DEFAULT_RUNTIME_SHUTDOWN_TIMEOUT);
            let _ = tx.send(());
        })
        .unwrap();

    if wait {
        let _ = rx.recv_timeout(DEFAULT_RUNTIME_SHUTDOWN_TIMEOUT).inspect_err(|err| {
            tracing::warn!(target: "reth::cli", %err, "runtime shutdown timed out");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };

    // Signals reach every test in the process, so tests that raise or handle them take turns.
    static SIGNALS: Mutex<()> = Mutex::new(());

    // Sets its flag only after a slow drop, like a task closing the last database handle.
    struct SlowDrop(Arc<AtomicBool>);

    impl Drop for SlowDrop {
        fn drop(&mut self) {
            std::thread::sleep(Duration::from_millis(100));
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn runtime_shutdown_stops_tasks_with_live_runtime_clones() {
        let runtime = reth_tasks::Runtime::test();
        let retained = runtime.clone();
        let task_runtime = runtime.clone();
        let (started, ready) = mpsc::channel();
        let task = runtime.handle().spawn(async move {
            let _runtime = task_runtime;
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();

        runtime_shutdown(runtime, true);

        assert!(task.is_finished(), "shutdown returned while a task still owned the runtime");
        assert!(retained.handle().block_on(task).unwrap_err().is_cancelled());
    }

    #[cfg(unix)]
    #[test]
    fn command_outlives_signal_without_signal_handling() {
        let _signals = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
        let runner = CliRunner::try_default_runtime()
            .unwrap()
            .with_config(CliRunnerConfig::new().with_signal_handling(false));
        let mut ran_after_signal = false;
        let res: Result<(), Box<dyn std::error::Error + Send + Sync>> = runner
            .run_command_until_exit(|_| async {
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
                // SAFETY: the process-wide SIGTERM handler is installed above.
                assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
                sigterm.recv().await;
                // Give a runner that handles SIGTERM the chance to drop this command.
                reth_concurrency::_async::time::sleep(Duration::from_millis(100)).await;
                ran_after_signal = true;
                Ok(())
            });
        res.unwrap();
        assert!(ran_after_signal, "runner stopped the command on SIGTERM");
    }

    #[cfg(unix)]
    #[test]
    fn command_stops_on_shutdown_request_before_tasks() {
        let _signals = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
        let runner = CliRunner::try_default_runtime()
            .unwrap()
            .with_config(CliRunnerConfig::new().with_shutdown_request(true));
        let mut stopped_with_tasks_running = false;
        let res: Result<(), Box<dyn std::error::Error + Send + Sync>> = runner
            .run_command_until_exit(|ctx| async {
                let runtime = ctx.task_executor;
                let task = runtime.spawn_task(std::future::pending());
                // SAFETY: the runner installed its SIGTERM handler before polling this command.
                assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
                runtime.on_shutdown_request().await;
                stopped_with_tasks_running = !task.is_finished();
                Ok(())
            });
        res.unwrap();
        assert!(stopped_with_tasks_running, "tasks stopped before the command");
    }

    #[cfg(unix)]
    #[test]
    fn command_ignoring_shutdown_request_is_dropped_on_signal() {
        let _signals = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
        let runner = CliRunner::try_default_runtime()
            .unwrap()
            .with_config(CliRunnerConfig::new().with_shutdown_request(true));
        let mut ran_after_signal = false;
        let res: Result<(), Box<dyn std::error::Error + Send + Sync>> = runner
            .run_command_until_exit(|_| async {
                // SAFETY: the runner installed its SIGTERM handler before polling this command.
                assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
                // Give a runner that waits for the command the chance to keep polling it.
                reth_concurrency::_async::time::sleep(Duration::from_millis(100)).await;
                ran_after_signal = true;
                Ok(())
            });
        res.unwrap();
        assert!(!ran_after_signal, "runner waited for a command that ignores the request");
    }

    #[test]
    fn blocking_command_returns_after_its_tasks_are_dropped() {
        let _signals = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
        for fails in [false, true] {
            let runner = CliRunner::try_default_runtime().unwrap();
            let runtime = runner.runtime();
            let dropped = Arc::new(AtomicBool::new(false));
            let guard = SlowDrop(dropped.clone());
            let res = runner.run_blocking_until_ctrl_c(async move {
                // Tasks keep runtime clones, so dropping the runner alone does not stop them.
                let task_runtime = runtime.clone();
                runtime.spawn_task(async move {
                    let _guard = guard;
                    let _runtime = task_runtime;
                    std::future::pending::<()>().await;
                });
                if fails {
                    return Err(std::io::Error::other("command failed"));
                }
                Ok(())
            });
            assert_eq!(res.is_err(), fails);
            assert!(
                dropped.load(Ordering::SeqCst),
                "runner returned before its tasks were dropped"
            );
        }
    }
}
