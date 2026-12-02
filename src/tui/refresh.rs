use super::app::Tab;
use crate::conductor::{
    Conductor, EnrichmentProgress, QueryOutcome, RunnerEnrichmentCache, RunnerQueryProgress,
};
use crate::models::runner::{ContactThreshold, RunnerFilters};
use std::sync::Arc;
use tokio::{sync::mpsc, task::JoinHandle};

const UPDATE_CAPACITY: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefreshQuery {
    Progressive,
    Full,
    Offline,
    Uncontacted(ContactThreshold),
    Empty,
    Rotating,
}

pub(super) enum RefreshUpdate {
    Summaries(QueryOutcome),
    Enrichment(EnrichmentProgress),
    Complete(QueryOutcome),
    Failed(anyhow::Error),
}

struct Completion {
    outcome: QueryOutcome,
    cache: Option<RunnerEnrichmentCache>,
}

enum WorkerUpdate {
    Progress(RunnerQueryProgress),
    Finished(Box<anyhow::Result<Completion>>),
}

struct PendingSearch {
    tab: Tab,
    handle: JoinHandle<()>,
    updates: mpsc::Receiver<WorkerUpdate>,
}

impl Drop for PendingSearch {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

#[derive(Default)]
pub(super) struct RunnerRefresh {
    pending: Option<PendingSearch>,
    cache: Arc<RunnerEnrichmentCache>,
}

impl RunnerRefresh {
    pub(super) fn start(
        &mut self,
        conductor: &Conductor,
        tab: Tab,
        query: RefreshQuery,
        filters: RunnerFilters,
    ) {
        // Each task has its own channel. Dropping it also discards any queued updates.
        self.pending = None;
        let conductor = conductor.clone();
        let cache = Arc::clone(&self.cache);
        let (sender, updates) = mpsc::channel(UPDATE_CAPACITY);
        let handle = tokio::spawn(async move {
            let result = run_query(&conductor, query, filters, cache, &sender).await;
            let _ = sender.send(WorkerUpdate::Finished(Box::new(result))).await;
        });
        self.pending = Some(PendingSearch {
            tab,
            handle,
            updates,
        });
    }

    pub(super) fn reset(&mut self) {
        self.pending = None;
        self.cache = Arc::default();
    }

    pub(super) async fn poll(&mut self) -> Option<(Tab, Vec<RefreshUpdate>)> {
        let pending = self.pending.as_mut()?;
        let tab = pending.tab;
        let mut updates = Vec::new();
        for _ in 0..UPDATE_CAPACITY {
            match pending.updates.try_recv() {
                Ok(WorkerUpdate::Progress(progress)) => push_progress(&mut updates, progress),
                Ok(WorkerUpdate::Finished(result)) => {
                    let update = self.finish(*result, &mut updates);
                    updates.push(update);
                    self.pending = None;
                    break;
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    // An empty, open channel may still deliver a final update.
                    let error = match (&mut pending.handle).await {
                        Ok(()) => anyhow::anyhow!("Search task ended without a final update"),
                        Err(error) => anyhow::anyhow!("Search task failed unexpectedly: {error}"),
                    };
                    updates.push(RefreshUpdate::Failed(error));
                    self.pending = None;
                    break;
                }
            }
        }
        (!updates.is_empty()).then_some((tab, updates))
    }

    fn finish(
        &mut self,
        result: anyhow::Result<Completion>,
        updates: &mut Vec<RefreshUpdate>,
    ) -> RefreshUpdate {
        match result {
            Ok(completion) => {
                // The final result already includes the preceding enrichment batch.
                if matches!(updates.last(), Some(RefreshUpdate::Enrichment(_))) {
                    updates.pop();
                }
                if let Some(cache) = completion.cache {
                    self.cache = Arc::new(cache);
                }
                RefreshUpdate::Complete(completion.outcome)
            }
            Err(error) => RefreshUpdate::Failed(error),
        }
    }
}

fn push_progress(updates: &mut Vec<RefreshUpdate>, progress: RunnerQueryProgress) {
    match progress {
        RunnerQueryProgress::Summaries(outcome) => updates.push(RefreshUpdate::Summaries(outcome)),
        RunnerQueryProgress::Enrichment(progress) => {
            if let Some(RefreshUpdate::Enrichment(batch)) = updates.last_mut() {
                batch.runners.extend(progress.runners);
                batch.metrics = progress.metrics;
            } else {
                updates.push(RefreshUpdate::Enrichment(progress));
            }
        }
    }
}

async fn run_query(
    conductor: &Conductor,
    query: RefreshQuery,
    filters: RunnerFilters,
    cache: Arc<RunnerEnrichmentCache>,
    sender: &mpsc::Sender<WorkerUpdate>,
) -> anyhow::Result<Completion> {
    let outcome = match query {
        RefreshQuery::Progressive => {
            let result = conductor
                .stream_runner_refresh(filters, cache, |progress| async move {
                    sender.send(WorkerUpdate::Progress(progress)).await.is_ok()
                })
                .await?;
            return Ok(Completion {
                outcome: result.outcome,
                cache: Some(result.cache),
            });
        }
        RefreshQuery::Full => conductor.fetch_runners_with_metrics(filters).await,
        RefreshQuery::Offline => conductor.list_offline_runners_with_metrics(filters).await,
        RefreshQuery::Uncontacted(threshold) => {
            conductor
                .list_uncontacted_runners_with_metrics(filters, threshold)
                .await
        }
        RefreshQuery::Empty => {
            conductor
                .list_runners_without_managers_with_metrics(filters)
                .await
        }
        RefreshQuery::Rotating => {
            conductor
                .detect_rotating_runners_with_metrics(filters)
                .await
        }
    }?;
    Ok(Completion {
        outcome,
        cache: None,
    })
}

#[cfg(test)]
#[allow(
    clippy::significant_drop_tightening,
    reason = "Tests retain mock servers and guards until their assertions finish."
)]
mod tests {
    use super::*;
    use crate::client::GitLabClient;
    use crate::config::RunnerDiscoveryMode;
    use crate::metrics::{LiveQueryMetrics, QueryRequestCounts};
    use mockito::{Matcher, Server};
    use std::time::Duration;

    fn outcome(detail_requests: usize) -> QueryOutcome {
        let now = crate::time::now();
        QueryOutcome {
            runners: Vec::new(),
            metrics: LiveQueryMetrics::success(
                now,
                now,
                0,
                0,
                RunnerDiscoveryMode::VisibleRunners,
                QueryRequestCounts {
                    detail_requests,
                    ..QueryRequestCounts::default()
                },
            ),
            all_runners_fell_back: false,
        }
    }

    fn completed(outcome: QueryOutcome, cache: Option<RunnerEnrichmentCache>) -> WorkerUpdate {
        WorkerUpdate::Finished(Box::new(Ok(Completion { outcome, cache })))
    }

    // Inject worker failures and queued updates without depending on thread or HTTP timings.
    fn install_worker(refresh: &mut RunnerRefresh, tab: Tab) -> mpsc::Sender<WorkerUpdate> {
        let (sender, updates) = mpsc::channel(UPDATE_CAPACITY);
        refresh.pending = Some(PendingSearch {
            tab,
            handle: tokio::spawn(async {}),
            updates,
        });
        sender
    }

    #[tokio::test]
    async fn finished_task_with_open_channel_can_still_deliver_completion() {
        let mut refresh = RunnerRefresh::default();
        let sender = install_worker(&mut refresh, Tab::Health);
        let pending = refresh.pending.as_ref().unwrap();
        while !pending.handle.is_finished() {
            tokio::task::yield_now().await;
        }

        assert!(refresh.poll().await.is_none());
        sender.try_send(completed(outcome(0), None)).unwrap();

        let (tab, updates) = refresh.poll().await.unwrap();
        assert_eq!(tab, Tab::Health);
        assert!(matches!(updates.as_slice(), [RefreshUpdate::Complete(_)]));
        assert!(refresh.poll().await.is_none());
    }

    #[tokio::test]
    async fn closed_channel_without_final_update_returns_failure_once() {
        let mut refresh = RunnerRefresh::default();
        let sender = install_worker(&mut refresh, Tab::Runners);
        drop(sender);

        let (tab, updates) = refresh.poll().await.unwrap();
        assert_eq!(tab, Tab::Runners);
        assert!(matches!(updates.as_slice(), [RefreshUpdate::Failed(error)]
            if error.to_string().contains("without a final update")));
        assert!(refresh.poll().await.is_none());
    }

    #[tokio::test]
    async fn batches_progress_and_retains_it_on_failure() {
        let mut refresh = RunnerRefresh::default();
        let sender = install_worker(&mut refresh, Tab::Runners);
        for (index, runner) in crate::fixtures::demo_runners()
            .into_iter()
            .take(2)
            .enumerate()
        {
            sender
                .try_send(WorkerUpdate::Progress(RunnerQueryProgress::Enrichment(
                    EnrichmentProgress {
                        runners: vec![runner],
                        metrics: outcome(index + 1).metrics,
                    },
                )))
                .unwrap();
        }
        sender
            .try_send(WorkerUpdate::Finished(Box::new(Err(anyhow::anyhow!(
                "enrichment failed"
            )))))
            .unwrap();

        let (_, updates) = refresh.poll().await.unwrap();
        assert!(matches!(updates.as_slice(),
            [RefreshUpdate::Enrichment(progress), RefreshUpdate::Failed(_)]
            if progress.runners.len() == 2 && progress.metrics.request_counts.detail_requests == 2
        ));
    }

    #[tokio::test]
    async fn completion_replaces_queued_enrichment_but_keeps_summaries() {
        let mut refresh = RunnerRefresh::default();
        let sender = install_worker(&mut refresh, Tab::Runners);
        sender
            .try_send(WorkerUpdate::Progress(RunnerQueryProgress::Summaries(
                outcome(0),
            )))
            .unwrap();
        sender
            .try_send(WorkerUpdate::Progress(RunnerQueryProgress::Enrichment(
                EnrichmentProgress {
                    runners: Vec::new(),
                    metrics: outcome(1).metrics,
                },
            )))
            .unwrap();
        sender.try_send(completed(outcome(2), None)).unwrap();

        let (_, updates) = refresh.poll().await.unwrap();
        assert!(matches!(updates.as_slice(),
            [RefreshUpdate::Summaries(_), RefreshUpdate::Complete(result)]
            if result.metrics.request_counts.detail_requests == 2
        ));
    }

    #[tokio::test]
    async fn superseded_completion_cannot_replace_the_saved_cache() {
        let mut server = Server::new_async().await;
        let summary = r#"{"id":1,"runner_type":"instance_type","active":true,"paused":false,
            "is_shared":true,"status":"online"}"#;
        let list = server
            .mock("GET", "/api/v4/runners")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_body(format!("[{summary}]"))
            .expect(2)
            .create_async()
            .await;
        let detail = server
            .mock("GET", "/api/v4/runners/1")
            .with_status(200)
            .with_body(summary)
            .expect(1)
            .create_async()
            .await;
        let managers = server
            .mock("GET", "/api/v4/runners/1/managers")
            .with_status(200)
            .with_body("[]")
            .expect(1)
            .create_async()
            .await;
        let client = GitLabClient::new(server.url(), "token".to_string()).unwrap();
        let conductor =
            Conductor::new_with_mode(client, RunnerDiscoveryMode::VisibleRunners, vec![]);
        let mut refresh = RunnerRefresh::default();

        refresh.start(
            &conductor,
            Tab::Runners,
            RefreshQuery::Progressive,
            RunnerFilters::default(),
        );
        let first = await_completion(&mut refresh).await;
        assert_eq!(first.metrics.request_counts.detail_requests, 1);

        let superseded = install_worker(&mut refresh, Tab::Runners);
        superseded
            .try_send(completed(
                outcome(99),
                Some(RunnerEnrichmentCache::default()),
            ))
            .unwrap();
        refresh.start(
            &conductor,
            Tab::Runners,
            RefreshQuery::Progressive,
            RunnerFilters::default(),
        );
        assert!(superseded.is_closed());

        let latest = await_completion(&mut refresh).await;
        assert_eq!(latest.metrics.request_counts.detail_requests, 0);
        assert_eq!(latest.metrics.reused_enrichments.detail_enrichments, 1);
        assert_eq!(latest.metrics.reused_enrichments.manager_enrichments, 1);
        list.assert_async().await;
        detail.assert_async().await;
        managers.assert_async().await;
    }

    async fn await_completion(refresh: &mut RunnerRefresh) -> QueryOutcome {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some((_, updates)) = refresh.poll().await {
                    for update in updates {
                        match update {
                            RefreshUpdate::Complete(outcome) => return outcome,
                            RefreshUpdate::Failed(error) => panic!("refresh failed: {error:#}"),
                            RefreshUpdate::Summaries(_) | RefreshUpdate::Enrichment(_) => {}
                        }
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("refresh should finish")
    }
}
