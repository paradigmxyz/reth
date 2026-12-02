//! Prometheus recorder

use eyre::WrapErr;
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use metrics_util::layers::{PrefixLayer, Stack};
use reth_tasks::TaskExecutor;
use std::sync::OnceLock;
use tracing::Instrument;

#[cfg(not(all(feature = "fuzz", dst)))]
use parking_lot::Mutex;

#[cfg(not(all(feature = "fuzz", dst)))]
use reth_concurrency::_async::{runtime, task::JoinHandle};
#[cfg(not(all(feature = "fuzz", dst)))]
use std::collections::HashMap;

/// Installs the Prometheus recorder as the global recorder.
///
/// Note: This must be installed before any metrics are `described`.
///
/// Caution: This only configures the global recorder and does not spawn the exporter.
/// Callers must run [`PrometheusRecorder::spawn_upkeep_on`] manually.
///
/// Use [`init_prometheus_recorder`] to install a custom recorder.
pub fn install_prometheus_recorder() -> &'static PrometheusRecorder {
    PROMETHEUS_RECORDER_HANDLE.get_or_init(|| {
        PrometheusRecorder::install().expect("Failed to install Prometheus recorder")
    })
}

/// Installs the provided recorder as the global recorder.
///
/// To customize the builder, first construct a recorder with
/// [`PrometheusRecorder::install_with_builder`], then pass it here.
///
/// # Panics
///
/// Panics if a recorder has already been installed.
pub fn init_prometheus_recorder(recorder: PrometheusRecorder) -> &'static PrometheusRecorder {
    PROMETHEUS_RECORDER_HANDLE.set(recorder).expect("Prometheus recorder already installed");
    PROMETHEUS_RECORDER_HANDLE.get().expect("Prometheus recorder is set")
}

/// The default Prometheus recorder handle. We use a global static to ensure that it is only
/// installed once.
static PROMETHEUS_RECORDER_HANDLE: OnceLock<PrometheusRecorder> = OnceLock::new();

/// Installs the Prometheus recorder with a custom builder.
///
/// Returns an error if a recorder has already been installed.
pub fn try_install_prometheus_recorder_with_builder(
    builder: PrometheusBuilder,
) -> eyre::Result<&'static PrometheusRecorder> {
    let recorder = PrometheusRecorder::install_with_builder(builder)?;
    PROMETHEUS_RECORDER_HANDLE
        .set(recorder)
        .map_err(|_| eyre::eyre!("Prometheus recorder already installed"))?;
    Ok(PROMETHEUS_RECORDER_HANDLE.get().expect("recorder is set"))
}

/// A handle to the Prometheus recorder.
///
/// This is intended to be used as the global recorder.
/// Callers must call [`PrometheusRecorder::spawn_upkeep_on`] on a runtime that drives upkeep.
#[derive(Debug)]
pub struct PrometheusRecorder {
    handle: PrometheusHandle,
    #[cfg(not(all(feature = "fuzz", dst)))]
    upkeep: Mutex<HashMap<runtime::Id, JoinHandle<()>>>,
}

impl PrometheusRecorder {
    fn new(handle: PrometheusHandle) -> Self {
        Self {
            handle,
            #[cfg(not(all(feature = "fuzz", dst)))]
            upkeep: Default::default(),
        }
    }

    /// Returns a reference to the [`PrometheusHandle`].
    pub const fn handle(&self) -> &PrometheusHandle {
        &self.handle
    }

    /// Spawns one upkeep task per native Tokio runtime. Repeated calls reuse it.
    ///
    /// # Panics
    ///
    /// Panics unless called within an existing native Tokio runtime.
    /// Use [`Self::spawn_upkeep_on`] with an explicit executor in DST.
    #[cfg(not(all(feature = "fuzz", dst)))]
    pub fn spawn_upkeep(&self) {
        let runtime = runtime::Handle::current();
        let mut upkeep = self.upkeep.lock();
        upkeep.retain(|_, task| !task.is_finished());
        upkeep.entry(runtime.id()).or_insert_with(|| {
            let handle = self.handle.clone();
            runtime.spawn(
                async move {
                    loop {
                        reth_concurrency::_async::time::sleep(std::time::Duration::from_secs(5))
                            .await;
                        handle.run_upkeep();
                    }
                }
                .in_current_span(),
            )
        });
    }

    /// Spawns upkeep on `executor` using the selected timer and task backend.
    ///
    /// Native calls reuse one task per executor runtime, like the no-argument native API.
    /// In DST, call once per executor: each call starts a task which finishes when the
    /// executor shuts down. No selected handles or identities survive in the global recorder.
    pub fn spawn_upkeep_on(&self, executor: &TaskExecutor) {
        #[cfg(not(all(feature = "fuzz", dst)))]
        {
            let _entered = executor.handle().enter();
            self.spawn_upkeep();
        }
        #[cfg(all(feature = "fuzz", dst))]
        {
            let handle = self.handle.clone();
            executor.spawn_with_graceful_shutdown_signal(move |shutdown| {
                async move {
                    reth_concurrency::_async::pin!(shutdown);
                    loop {
                        reth_concurrency::_async::select! {
                            biased;
                            _guard = &mut shutdown => break,
                            () = reth_concurrency::_async::time::sleep(std::time::Duration::from_secs(5)) => {
                                handle.run_upkeep();
                            }
                        }
                    }
                }.in_current_span()
            });
        }
    }

    /// Installs Prometheus as the metrics recorder.
    ///
    /// Caution: This only configures the global recorder and does not spawn the exporter.
    /// Callers must run [`Self::spawn_upkeep_on`] manually.
    pub fn install() -> eyre::Result<Self> {
        Self::install_with_builder(PrometheusBuilder::new())
    }

    /// Installs Prometheus as the metrics recorder with a custom builder.
    ///
    /// Caution: This only configures the global recorder and does not spawn the exporter.
    /// Callers must run [`Self::spawn_upkeep_on`] manually.
    pub fn install_with_builder(builder: PrometheusBuilder) -> eyre::Result<Self> {
        let recorder = builder.build_recorder();
        let handle = recorder.handle();

        // Build metrics stack
        Stack::new(recorder)
            .push(PrefixLayer::new("reth"))
            .install()
            .wrap_err("Couldn't set metrics recorder.")?;

        Ok(Self::new(handle))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Dependencies using different version of the `metrics` crate (to be exact, 0.21 vs 0.22)
    // may not be able to communicate with each other through the global recorder.
    //
    // This test ensures that `metrics-process` dependency plays well with the current
    // `metrics-exporter-prometheus` dependency version.
    #[test]
    fn process_metrics() {
        let recorder = install_prometheus_recorder();

        let process = metrics_process::Collector::default();
        process.describe();
        process.collect();

        let metrics = recorder.handle().render();
        assert!(metrics.contains("process_cpu_seconds_total"), "{metrics:?}");
    }

    #[cfg(not(all(feature = "fuzz", dst)))]
    #[test]
    fn upkeep_follows_the_runtime_lifetime() {
        let recorder = PrometheusRecorder::new(PrometheusBuilder::new().build_recorder().handle());
        let first = runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let second = runtime::Builder::new_current_thread().enable_time().build().unwrap();

        first.block_on(async { recorder.spawn_upkeep() });
        second.block_on(async { recorder.spawn_upkeep() });
        first.block_on(async { recorder.spawn_upkeep() });
        assert_eq!(first.metrics().num_alive_tasks(), 1);
        assert_eq!(second.metrics().num_alive_tasks(), 1);

        drop(first);
        second.block_on(async { recorder.spawn_upkeep() });
        assert_eq!(second.metrics().num_alive_tasks(), 1);
        assert_eq!(recorder.upkeep.lock().len(), 1);
    }
}
