//! Shuts down the nodes a test launched and closes their databases once the test ends.
//!
//! The process exits right after its last test, and `exit` destroys the global state of `RocksDB`.
//! A database that is still open then, or that a thread of a node closes even later, can crash the
//! process although the test passed. So the thread that launched a node shuts it down when the
//! thread ends, also after a panic. The Rust test harness joins the thread of a test before it
//! exits.
//!
//! The tokio runtime of the test is gone by then, but a node only shuts down while its tasks are
//! polled. That is why the nodes run on runtimes of their own.

use crate::{wait::POLL_INTERVAL, TmpDB};
use eyre::{ensure, eyre};
use parking_lot::Mutex;
use reth_concurrency::_async::time::timeout;
use reth_network_api::NetworkInfo;
use reth_node_api::FullNodeComponents;
use reth_node_builder::{
    rpc::{EngineShutdown, RethRpcAddOns},
    FullNode, NodeHandle,
};
use reth_provider::{providers::RocksDBProvider, RocksDBProviderFactory};
use reth_tasks::Runtime;
use std::{
    cell::RefCell,
    future::{poll_fn, Future, IntoFuture},
    panic::resume_unwind,
    pin::pin,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

/// Maximum time the nodes of a test have to shut down and close their databases after the test.
///
/// They usually need less than a second, so a node that runs into this timeout is stuck, or its
/// database is still in use. It is shorter than the 60 seconds after which nextest kills most
/// tests, so that the error is reported.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

thread_local! {
    static LAUNCHED_NODES: LaunchedNodes = const { LaunchedNodes(RefCell::new(Vec::new())) };
}

/// Launches a node with `launch`, for tests of the node builder itself and for nodes that
/// [`E2ETestSetupBuilder`](crate::E2ETestSetupBuilder) can not set up.
///
/// `launch` receives the runtime to launch the node on. Like the nodes of the setup builder, the
/// node is shut down and its database is closed when the test ends, which a node that is launched
/// on [`Runtime::test`] is not.
///
/// ```ignore
/// let NodeHandle { node, .. } = launch_node(|runtime| {
///     NodeBuilder::new(config).testing_node(runtime).node(EthereumNode::default()).launch()
/// })
/// .await?;
/// ```
pub async fn launch_node<Node, AddOns, Launch>(
    launch: impl FnOnce(Runtime) -> Launch,
) -> eyre::Result<NodeHandle<Node, AddOns>>
where
    Node: FullNodeComponents,
    AddOns: RethRpcAddOns<Node>,
    Launch: IntoFuture<Output = eyre::Result<NodeHandle<Node, AddOns>>>,
{
    let runtime = Runtime::test_owned();
    let launched = LaunchedNode::register(runtime.clone());
    let handle = launched.run(async { launch(runtime).await }).await?;
    launched.hold(&handle.node, None);
    Ok(handle)
}

/// A node that is shut down when the thread that launched it ends.
#[derive(Clone)]
pub(crate) struct LaunchedNode {
    runtime: Runtime,
    // `None` until the node is launched, and once they are released.
    handles: Arc<Mutex<Option<NodeHandles>>>,
}

impl LaunchedNode {
    /// Registers a node that the current thread launches on `runtime`.
    ///
    /// The runtime must not be the one of the test, see [`Runtime::test_owned`].
    pub(crate) fn register(runtime: Runtime) -> Self {
        let node = Self { runtime, handles: Arc::default() };
        LAUNCHED_NODES.with(|nodes| nodes.0.borrow_mut().push(node.clone()));
        node
    }

    /// Runs `launch` in the context of the runtime of the node.
    ///
    /// The sockets, timers and tasks it creates would otherwise belong to the runtime of the test
    /// and fail once the test ends.
    pub(crate) async fn run<F: Future>(&self, launch: F) -> F::Output {
        let mut launch = pin!(launch);
        poll_fn(|cx| {
            let _guard = self.runtime.handle().enter();
            launch.as_mut().poll(cx)
        })
        .await
    }

    /// Holds the databases of the launched `node` until the test ends, or until
    /// [`Self::release`].
    pub(crate) fn hold<Node, AddOns>(&self, node: &FullNode<Node, AddOns>, database: Option<TmpDB>)
    where
        Node: FullNodeComponents,
        AddOns: RethRpcAddOns<Node>,
    {
        let network = node.network.clone();
        *self.handles.lock() = Some(NodeHandles {
            is_syncing: Box::new(move || network.is_syncing()),
            engine_shutdown: node.add_ons_handle.engine_shutdown.clone(),
            rocksdb: node.provider.rocksdb_provider(),
            _database: database,
        });
    }

    /// Releases the databases of the node, which the caller closes itself.
    pub(crate) fn release(&self) {
        self.handles.lock().take();
    }
}

/// What it takes to shut down a running node and to close its databases.
struct NodeHandles {
    is_syncing: Box<dyn Fn() -> bool + Send>,
    engine_shutdown: EngineShutdown,
    rocksdb: RocksDBProvider,
    // Dropped last, since this removes the datadir that `RocksDB` flushes to.
    _database: Option<TmpDB>,
}

/// The nodes that a thread launched, which it shuts down when it ends.
struct LaunchedNodes(RefCell<Vec<LaunchedNode>>);

impl Drop for LaunchedNodes {
    fn drop(&mut self) {
        let nodes = self.0.take();
        // Shutting down needs thread locals, which may be destroyed on this thread already.
        let shut_down = thread::spawn(|| shut_down(nodes, SHUTDOWN_TIMEOUT));
        // The Rust test harness has the result of the test already, but a panic in the destructor
        // of a thread local aborts the process.
        match shut_down.join() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => panic!("{err}"),
            Err(panic) => resume_unwind(panic),
        }
    }
}

/// Shuts down `nodes` and closes their databases.
///
/// Returns an error if this takes longer than `limit`.
fn shut_down(nodes: Vec<LaunchedNode>, limit: Duration) -> eyre::Result<()> {
    let deadline = Instant::now() + limit;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let not_shut_down = || eyre!("the nodes of the test did not shut down within {limit:?}");

    // The shutdown signal cancels a backfill, which can end the engine loop with a fatal error
    // before the loop sees the signal. Nothing would terminate the engine thread then, so terminate
    // it first. The loop logs that as a fatal error too, so leave idle nodes alone. Nodes can share
    // a runtime and with it the signal, so do this for all of them before the first signal.
    for node in &nodes {
        if let Some(handles) = &*node.handles.lock() &&
            (handles.is_syncing)() &&
            let Some(terminated) = handles.engine_shutdown.shutdown()
        {
            let terminated = async { timeout(remaining(), terminated).await };
            // Only a timeout is an error. The receiver fails if the engine loop already ended.
            if node.runtime.handle().block_on(terminated).is_err() {
                return Err(not_shut_down())
            }
        }
    }

    for node in &nodes {
        if !node.runtime.graceful_shutdown_with_timeout(remaining()) {
            return Err(not_shut_down())
        }
        // Drops the tasks that do not observe the shutdown signal, and waits for blocking tasks. If
        // the launch failed, nothing else waits for those that use its databases.
        node.runtime.clone().shutdown_timeout(remaining());
    }

    for node in nodes {
        if let Some(handles) = node.handles.lock().take() {
            // Threads of the node can still be about to drop their providers.
            while !handles.rocksdb.is_last_handle() {
                ensure!(
                    Instant::now() < deadline,
                    "a database of the test is still in use {limit:?} after the test ended: drop \
                     all handles that hold a provider of a node, e.g. a clone of `inner.provider`, \
                     and join the threads that hold one before the test ends"
                );
                thread::sleep(POLL_INTERVAL);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_chain_spec, wait::poll_until, E2ETestSetupExt};
    use alloy_primitives::B256;
    use eyre::bail;
    use reth_chainspec::EthereumHardfork;
    use reth_concurrency::_async::time::sleep;
    use reth_node_builder::NodeBuilder;
    use reth_node_core::{
        dirs::{ChainPath, DataDirPath},
        node_config::NodeConfig,
    };
    use reth_node_ethereum::EthereumNode;
    use std::{future::pending, path::Path, sync::mpsc};

    /// The time limit of the shutdowns that are expected to fail.
    const LIMIT: Duration = Duration::from_millis(10);

    /// Runs `test` on a thread and a runtime of its own, like the Rust test harness, and returns
    /// once the thread ended.
    fn run_test<T: Send + 'static>(
        test: impl Future<Output = T> + Send + 'static,
    ) -> thread::Result<T> {
        thread::spawn(|| Runtime::test_owned().handle().block_on(test)).join()
    }

    fn open_rocksdb(path: impl AsRef<Path>) -> RocksDBProvider {
        RocksDBProvider::builder(path).with_default_tables().build().unwrap()
    }

    /// Asserts that a node closed its databases and removed its datadir.
    fn assert_closed(data_dir: &ChainPath<DataDirPath>) {
        assert!(!data_dir.data_dir().exists());
        // A process can not open `RocksDB` twice at the same path.
        open_rocksdb(data_dir.rocksdb());
        reth_fs_util::remove_dir_all(data_dir.data_dir()).unwrap();
    }

    #[reth_concurrency::test]
    fn nodes_are_closed_when_the_test_ends() {
        let data_dirs = run_test(async {
            let (nodes, _) = EthereumNode::test_setup(2, test_chain_spec(EthereumHardfork::Cancun))
                .build()
                .await
                .unwrap();
            nodes.iter().map(|node| node.inner.data_dir.clone()).collect::<Vec<_>>()
        })
        .unwrap();
        assert_eq!(data_dirs.len(), 2);
        data_dirs.iter().for_each(assert_closed);
    }

    #[reth_concurrency::test]
    fn nodes_are_closed_when_the_test_fails() {
        let (data_dir_tx, data_dir_rx) = mpsc::channel();
        run_test(async move {
            let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Cancun)
                .build_single()
                .await
                .unwrap();
            data_dir_tx.send(node.inner.data_dir).unwrap();
            panic!("the test fails");
        })
        .unwrap_err();
        assert_closed(&data_dir_rx.recv().unwrap());
    }

    #[reth_concurrency::test]
    fn restarted_nodes_are_closed_when_the_test_ends() {
        let data_dir = run_test(async {
            let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Cancun)
                .with_restartable_nodes()
                .build_single()
                .await
                .unwrap();
            node.restart().await.unwrap().inner.data_dir
        })
        .unwrap();
        assert_closed(&data_dir);
    }

    #[reth_concurrency::test]
    fn nodes_are_closed_during_a_backfill() {
        let data_dirs = run_test(async {
            let (mut nodes, _) =
                EthereumNode::test_setup(2, test_chain_spec(EthereumHardfork::Cancun))
                    .build()
                    .await
                    .unwrap();
            // More blocks than the backfill threshold of 32.
            let head = nodes[0].advance_blocks(40).await.unwrap().pop().unwrap().block().hash();

            // No peer serves the finalized block, so the backfill does not finish.
            nodes[1].update_forkchoice(B256::random(), head).await.unwrap();
            let network = &nodes[1].inner.network;
            poll_until("backfill to start", || async { Ok(network.is_syncing().then_some(())) })
                .await
                .unwrap();
            nodes.iter().map(|node| node.inner.data_dir.clone()).collect::<Vec<_>>()
        })
        .unwrap();
        data_dirs.iter().for_each(assert_closed);
    }

    #[reth_concurrency::test]
    fn nodes_are_shut_down_if_their_launch_fails() {
        let (shut_down_tx, shut_down_rx) = mpsc::channel();
        let err = run_test(async move {
            launch_node(|runtime| {
                runtime.spawn_critical_with_graceful_shutdown_signal(
                    "probe",
                    |shutdown| async move {
                        let _guard = shutdown.await;
                        shut_down_tx.send(()).unwrap();
                    },
                );
                NodeBuilder::new(NodeConfig::test().with_unused_ports())
                    .testing_node(runtime)
                    .node(EthereumNode::default())
                    .on_component_initialized(|_| bail!("the launch fails"))
                    .launch()
            })
            .await
            .unwrap_err()
        })
        .unwrap();
        assert_eq!(err.to_string(), "the launch fails");
        shut_down_rx.try_recv().unwrap();
    }

    #[reth_concurrency::test]
    fn directly_launched_nodes_are_closed_when_the_test_ends() {
        let datadir = tempfile::tempdir().unwrap();
        let path = datadir.path().to_path_buf();
        let rocksdb_path = run_test(async {
            let NodeHandle { node, .. } = launch_node(|runtime| {
                NodeBuilder::new(NodeConfig::test().with_unused_ports())
                    .testing_node_with_persistent_datadir(runtime, path)
                    .node(EthereumNode::default())
                    .launch()
            })
            .await
            .unwrap();
            node.data_dir.rocksdb()
        })
        .unwrap();
        assert!(RocksDBProvider::exists(&rocksdb_path));
        open_rocksdb(rocksdb_path);
    }

    fn launched_node(
        is_syncing: bool,
        engine_shutdown: EngineShutdown,
        rocksdb: RocksDBProvider,
    ) -> LaunchedNode {
        let is_syncing = Box::new(move || is_syncing);
        let handles = NodeHandles { is_syncing, engine_shutdown, rocksdb, _database: None };
        LaunchedNode {
            runtime: Runtime::test_owned(),
            handles: Arc::new(Mutex::new(Some(handles))),
        }
    }

    #[reth_concurrency::test]
    fn launches_use_the_runtime_of_the_node() {
        let runtime = Runtime::test_owned();
        let node = LaunchedNode { runtime: runtime.clone(), handles: Arc::default() };
        let (timer_tx, timer_rx) = mpsc::channel();
        run_test(async move {
            node.run(async { timer_tx.send(sleep(Duration::ZERO)).unwrap() }).await;
        })
        .unwrap();
        // This would panic if the timer belonged to the runtime of the test, which is gone.
        runtime.handle().block_on(timer_rx.recv().unwrap());
    }

    #[reth_concurrency::test]
    fn shut_down_drops_tasks_that_ignore_the_shutdown_signal() {
        let datadir = tempfile::tempdir().unwrap();
        let rocksdb = open_rocksdb(datadir.path());
        let node = launched_node(false, EngineShutdown::default(), rocksdb.clone());
        node.runtime.handle().spawn(async move {
            let _rocksdb = rocksdb;
            pending::<()>().await
        });

        shut_down(vec![node], SHUTDOWN_TIMEOUT).unwrap();
    }

    #[reth_concurrency::test]
    fn shut_down_waits_for_threads_that_use_a_database() {
        let datadir = tempfile::tempdir().unwrap();
        let rocksdb = open_rocksdb(datadir.path());
        let node = launched_node(false, EngineShutdown::default(), rocksdb.clone());
        thread::spawn(move || {
            thread::sleep(POLL_INTERVAL * 5);
            drop(rocksdb);
        });

        shut_down(vec![node], SHUTDOWN_TIMEOUT).unwrap();
        open_rocksdb(datadir.path());
    }

    #[reth_concurrency::test]
    fn shut_down_waits_for_blocking_tasks_of_a_failed_launch() {
        let datadir = tempfile::tempdir().unwrap();
        let rocksdb = open_rocksdb(datadir.path());
        let node = LaunchedNode { runtime: Runtime::test_owned(), handles: Arc::default() };
        let (started_tx, started_rx) = mpsc::channel();
        node.runtime.handle().spawn_blocking(move || {
            started_tx.send(()).unwrap();
            thread::sleep(POLL_INTERVAL * 5);
            drop(rocksdb);
        });
        started_rx.recv().unwrap();

        shut_down(vec![node], SHUTDOWN_TIMEOUT).unwrap();
        open_rocksdb(datadir.path());
    }

    #[reth_concurrency::test]
    fn shut_down_fails_if_a_database_stays_in_use() {
        let datadir = tempfile::tempdir().unwrap();
        let in_use = open_rocksdb(datadir.path());
        let node = launched_node(false, EngineShutdown::default(), in_use.clone());

        let err = shut_down(vec![node], LIMIT).unwrap_err();
        drop(in_use);
        assert_eq!(
            err.to_string(),
            "a database of the test is still in use 10ms after the test ended: drop all handles \
             that hold a provider of a node, e.g. a clone of `inner.provider`, and join the \
             threads that hold one before the test ends"
        );
    }

    #[reth_concurrency::test]
    fn shut_down_fails_if_a_backfilling_engine_does_not_terminate() {
        let datadir = tempfile::tempdir().unwrap();
        let (engine_shutdown, _unanswered) = EngineShutdown::new();
        let node = launched_node(true, engine_shutdown, open_rocksdb(datadir.path()));

        let err = shut_down(vec![node], LIMIT).unwrap_err();
        assert_eq!(err.to_string(), "the nodes of the test did not shut down within 10ms");
    }

    #[reth_concurrency::test]
    fn shut_down_fails_if_a_task_ignores_the_shutdown_signal() {
        let runtime = Runtime::test_owned();
        runtime.spawn_critical_with_graceful_shutdown_signal("stuck", |shutdown| async move {
            let _guard = shutdown.await;
            pending::<()>().await
        });
        let node = LaunchedNode { runtime, handles: Arc::default() };

        let err = shut_down(vec![node], LIMIT).unwrap_err();
        assert_eq!(err.to_string(), "the nodes of the test did not shut down within 10ms");
    }
}
