//! A producer and consumer using the same API in native and deterministic execution.

use reth_concurrency::{
    r#async::{
        spawn,
        sync::mpsc,
        time::{interval, sleep, timeout, Duration},
    },
    Runtime,
};

fn main() {
    let value = Runtime::new().run_async(|| async {
        let (sender, mut receiver) = mpsc::channel(1);
        let producer = spawn(async move {
            sleep(Duration::from_millis(10)).await;
            let mut ticks = interval(Duration::from_millis(10));
            for value in [10, 14, 18] {
                ticks.tick().await;
                sender.send(value).await.unwrap();
            }
        });
        let value = timeout(Duration::from_secs(1), async {
            let mut sum = 0;
            while let Some(value) = receiver.recv().await {
                sum += value;
            }
            sum
        })
        .await
        .unwrap();
        producer.await.unwrap();
        value
    });
    println!("received {value}");
}
