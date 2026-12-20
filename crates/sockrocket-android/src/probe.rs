//! One-shot Android latency checks. The caller owns the catalog snapshot and
//! decides whether results still apply after a node or subscription change.

use std::collections::HashMap;
use std::sync::Arc;

use sockrocket_core::{Node, SharedOutbound, create_outbound_unwarmed, quick_http_latency_test};
use tokio::task::JoinSet;

const CONCURRENCY: usize = 6;
const TIMEOUT_SECS: u64 = 5;

/// Probe the selected exit even when a rule would send the test URL direct.
/// Pass the current snapshot of a live, swappable outbound.
pub async fn verify(outbound: &SharedOutbound) -> Option<u32> {
    let proxy = outbound.0.default_proxy();
    quick_http_latency_test(proxy.as_ref().unwrap_or(outbound), TIMEOUT_SECS)
        .await
        .ok()
}

pub async fn run(nodes: Arc<Vec<Node>>, results: impl FnMut(usize, Option<u32>) + Send) {
    batch(
        nodes.len(),
        move |index| {
            let nodes = nodes.clone();
            async move {
                let outbound = create_outbound_unwarmed(&nodes[index]).ok()?;
                verify(&outbound).await
            }
        },
        results,
    )
    .await;
}

async fn batch<F: Future<Output = Option<u32>> + Send + 'static>(
    count: usize,
    probe: impl Fn(usize) -> F + Send,
    mut results: impl FnMut(usize, Option<u32>) + Send,
) {
    // Dropping the batch aborts in-flight probes. Only the next six nodes
    // need a future, even for a subscription containing thousands of nodes.
    let mut tasks = JoinSet::new();
    let mut indices = HashMap::with_capacity(CONCURRENCY);
    let mut next = 0;
    loop {
        while next < count && tasks.len() < CONCURRENCY {
            indices.insert(tasks.spawn(probe(next)).id(), next);
            next += 1;
        }
        let Some(joined) = tasks.join_next_with_id().await else {
            return;
        };
        // Keep the row associated with a failed worker, too.
        let (id, latency) = joined.unwrap_or_else(|error| (error.id(), None));
        if let Some(index) = indices.remove(&id) {
            results(index, latency);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sockrocket_core::{BoxProxyStream, Outbound};
    use std::pin::Pin;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{mpsc, oneshot};
    use tokio::time::timeout;

    struct TestExit {
        response: &'static [u8],
        selected: Option<SharedOutbound>,
    }

    impl Outbound for TestExit {
        fn connect(
            &self,
            _: &str,
            _: u16,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<BoxProxyStream>> + Send + '_>> {
            let response = self.response;
            Box::pin(async move {
                let (client, mut server) = tokio::io::duplex(512);
                tokio::spawn(async move {
                    let mut request = [0; 5];
                    server.read_exact(&mut request).await.unwrap();
                    assert_eq!(&request, b"HEAD ");
                    server.write_all(response).await.unwrap();
                });
                Ok(Box::new(client) as BoxProxyStream)
            })
        }

        fn default_proxy(&self) -> Option<SharedOutbound> {
            self.selected.clone()
        }

        fn name(&self) -> &str {
            "test"
        }
    }

    #[tokio::test]
    async fn a_successful_rule_cannot_mask_a_failing_selected_exit() {
        let success = b"HTTP/1.1 204 No Content\r\n\r\n";
        let exit = |response: &'static [u8], selected| {
            SharedOutbound(Arc::new(TestExit { response, selected }))
        };
        let working = exit(success, None);
        let failing = exit(b"HTTP/1.1 503 Unavailable\r\n\r\n", None);
        assert!(verify(&working).await.is_some());
        assert_eq!(verify(&exit(success, Some(failing))).await, None);
    }

    #[tokio::test]
    async fn slow_first_probe_does_not_block_the_queue_or_reorder_rows() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut rows = Vec::new();
        let probes = batch(
            CONCURRENCY + 1,
            move |index| {
                let (release, wait) = oneshot::channel();
                tx.send((index, release)).unwrap();
                async move { wait.await.unwrap() }
            },
            |index, latency| rows.push((index, latency)),
        );
        let responses = async move {
            let mut waiting = Vec::new();
            for _ in 0..CONCURRENCY {
                waiting.push(rx.recv().await.unwrap());
            }
            assert!(rx.try_recv().is_err());
            let (index, release) = waiting.pop().unwrap();
            assert_eq!(index, CONCURRENCY - 1);
            release.send(None).unwrap();
            let (index, release) = rx.recv().await.unwrap();
            assert_eq!(index, CONCURRENCY);
            release.send(Some(42)).unwrap();
            for (index, release) in waiting {
                release.send(Some(10 + index as u32)).unwrap();
            }
        };
        timeout(Duration::from_secs(3), async {
            tokio::join!(probes, responses);
        })
        .await
        .unwrap();
        assert_eq!(rows.first(), Some(&(CONCURRENCY - 1, None)));
        rows.sort_unstable();
        assert_eq!(rows.len(), CONCURRENCY + 1);
        for (index, &row) in rows.iter().take(CONCURRENCY - 1).enumerate() {
            assert_eq!(row, (index, Some(10 + index as u32)));
        }
        assert_eq!(rows[CONCURRENCY], (CONCURRENCY, Some(42)));
    }

    #[tokio::test]
    async fn aborting_the_batch_drops_every_probe_and_leaves_queued_nodes_untouched() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(batch(
            100,
            move |_| {
                let (release, wait) = oneshot::channel::<Option<u32>>();
                tx.send(release).unwrap();
                async move { wait.await.unwrap() }
            },
            |_, _| panic!("cancelled probe published a result"),
        ));
        timeout(Duration::from_secs(3), async {
            let mut probes = Vec::new();
            for _ in 0..CONCURRENCY {
                probes.push(rx.recv().await.unwrap());
            }
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            assert!(rx.recv().await.is_none());
            for mut probe in probes {
                probe.closed().await;
            }
        })
        .await
        .unwrap();
    }
}
