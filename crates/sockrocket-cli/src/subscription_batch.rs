//! Shared by startup and Merlin. Do not let HTTP completion order change
//! subscription ownership, node order, or the active selection.
use std::future::Future;
use std::net::SocketAddr;

use anyhow::Result;
use futures_util::stream::{self, StreamExt};
use sockrocket_core::Subscription;
use sockrocket_core::config::subscription::{
    SubscriptionFetchReport, fetch_subscription_report_with,
};

// A source may itself start a backup SOCKS request. Keep router memory and
// network pressure bounded even with many large subscriptions.
const MAX_SOURCES: usize = 2;

pub async fn fetch(
    sources: &[Subscription],
    port: u16,
    progress: impl FnMut(usize),
) -> Vec<Result<SubscriptionFetchReport>> {
    let socks = Some(SocketAddr::from(([127, 0, 0, 1], port)));
    collect_ordered(
        sources
            .iter()
            .map(|sub| fetch_subscription_report_with(sub, socks)),
        progress,
    )
    .await
}

async fn collect_ordered<T>(
    jobs: impl ExactSizeIterator<Item = impl Future<Output = T>>,
    mut progress: impl FnMut(usize),
) -> Vec<T> {
    let mut reports: Vec<_> = (0..jobs.len()).map(|_| None).collect();
    let mut work = stream::iter(jobs.enumerate())
        .map(|(index, job)| async move { (index, job.await) })
        .buffer_unordered(MAX_SOURCES);
    let mut completed = 0;
    progress(0);
    while let Some((index, result)) = work.next().await {
        reports[index] = Some(result);
        completed += 1;
        progress(completed);
    }
    reports
        .into_iter()
        .map(|r| r.expect("completed subscription"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[tokio::test]
    async fn slow_first_source_does_not_block_others_or_change_merge_order() {
        let running = Cell::new(0);
        let peak = Cell::new(0);
        let completed = RefCell::new(Vec::new());
        let mut progress = vec![];
        let release = tokio::sync::Notify::new();
        let jobs = (0..4).map(|index| {
            let (running, peak, release, completed) = (&running, &peak, &release, &completed);
            async move {
                running.set(running.get() + 1);
                peak.set(peak.get().max(running.get()));
                if index == 0 {
                    release.notified().await;
                } else {
                    tokio::task::yield_now().await;
                    if index == 3 {
                        release.notify_one();
                    }
                }
                completed.borrow_mut().push(index);
                running.set(running.get() - 1);
                if index == 1 { Err(index) } else { Ok(index) }
            }
        });
        let reports = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            collect_ordered(jobs, |done| progress.push(done)),
        )
        .await
        .unwrap();
        assert_eq!(peak.get(), 2);
        assert_eq!(completed.into_inner(), [1, 2, 3, 0]);
        assert_eq!(reports, [Ok(0), Err(1), Ok(2), Ok(3)]);
        assert_eq!(progress, [0, 1, 2, 3, 4]);
    }
}
