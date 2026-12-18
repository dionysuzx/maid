use super::*;
use crate::github::{ApiComment, CommentKind, GitHubRestClient, Listing};
use std::{future::Future, time::Duration};
use tokio::time::{Instant, sleep, sleep_until};

const ACTIVE: Duration = Duration::from_secs(3);
const IDLE: Duration = Duration::from_secs(5);
const ACTIVE_WINDOW: Duration = Duration::from_secs(60);
const FALLBACK: Duration = Duration::from_secs(60);

enum Page {
    Pulls {
        listing: Listing<OpenPullRequest>,
        source: AutoReviewSource,
    },
    Comments {
        listing: Listing<ApiComment>,
    },
}

struct Feed {
    repo: RepoSlug,
    page: Page,
    due: Instant,
    active_until: Instant,
}

impl Feed {
    async fn refresh(&mut self, github: &GitHubRestClient) -> Result<bool> {
        sleep_until(self.due).await;
        match &mut self.page {
            Page::Pulls { listing, .. } => listing.refresh(github).await,
            Page::Comments { listing, .. } => listing.refresh(github).await,
        }
    }
}

// A change on one endpoint often precedes activity on another. Keep the
// whole repository responsive without shortening a failed endpoint's backoff.
fn schedule(feeds: &mut [Feed], index: usize, now: Instant, changed: bool) {
    if changed {
        let repo = feeds[index].repo.clone();
        for feed in feeds.iter_mut().filter(|f| f.repo == repo) {
            feed.active_until = now + ACTIVE_WINDOW;
            if feed.due <= now + IDLE {
                feed.due = feed.due.min(now + ACTIVE);
            }
        }
    }
    let feed = &mut feeds[index];
    feed.due = now
        + if now < feed.active_until {
            ACTIVE
        } else {
            IDLE
        };
}

async fn refresh_next<'a>(
    feeds: &'a mut [Feed],
    github: &GitHubRestClient,
) -> Option<&'a mut Feed> {
    let Some((index, feed)) = feeds
        .iter_mut()
        .enumerate()
        .min_by_key(|(_, feed)| feed.due)
    else {
        return std::future::pending().await;
    };
    match feed.refresh(github).await {
        Err(err) => {
            error!(repo = %feed.repo, error = ?err, "repository poll failed");
            feed.due = Instant::now() + FALLBACK;
            None
        }
        Ok(changed) => {
            schedule(feeds, index, Instant::now(), changed);
            Some(&mut feeds[index])
        }
    }
}

impl<R: Worktrees + Clone + 'static> Maid<GitHubRestClient, R> {
    pub fn inherit_github_limits(&mut self, previous: &Self) {
        self.github.inherit_limits(&previous.github);
    }

    fn feeds(&self) -> Vec<Feed> {
        let mut feeds = Vec::new();
        let now = Instant::now();
        for repo in &self.auto_review_repos {
            let mut add = |page| {
                feeds.push(Feed {
                    repo: repo.clone(),
                    page,
                    due: now,
                    active_until: now + ACTIVE_WINDOW,
                })
            };
            for (order, source) in self.repository_listings() {
                add(Page::Pulls {
                    listing: Listing::pulls(repo, order),
                    source,
                });
            }
            for kind in [CommentKind::Conversation, CommentKind::Inline] {
                add(Page::Comments {
                    listing: Listing::comments(repo, kind),
                });
            }
        }
        feeds
    }

    /// Keep each read alive across the other sources' wakeups so the inbox
    /// poll interval never blocks repository discovery or cancels a request.
    pub async fn poll_until<T>(&self, stop: impl Future<Output = T>) -> T {
        let mut feeds = self.feeds();
        let github = &self.github;
        if !feeds.is_empty() {
            let budget_seconds = github.request_spacing().as_secs_f64() * feeds.len() as f64;
            info!(
                endpoints = feeds.len(),
                minimum_pass_seconds = budget_seconds.max(ACTIVE.as_secs_f64()),
                "repository polling enabled"
            );
        }
        let notifications = |delay| async move {
            sleep(delay).await;
            github.notifications().await
        };
        let public = |delay| async move {
            sleep(delay).await;
            self.public_candidates().await
        };
        let inbox = notifications(Duration::ZERO);
        let search = public(Duration::ZERO);
        tokio::pin!(stop, inbox, search);
        loop {
            let refresh = refresh_next(&mut feeds, github);
            tokio::pin!(refresh);
            loop {
                tokio::select! {
                    outcome = &mut stop => return outcome,
                    result = &mut inbox => {
                        let result = match result {
                            Ok(items) => self.handle_notifications(items).await,
                            Err(err) => Err(err),
                        };
                        let delay = if result.is_err() { FALLBACK } else { Duration::ZERO };
                        self.report("notifications", result);
                        inbox.set(notifications(delay));
                    }
                    result = &mut search, if !self.auto_review_public_accounts.is_empty() => {
                        let result = match result {
                            Ok(items) => {
                                let mut report = PollReport::default();
                                for candidate in items {
                                    self.handle_pull(candidate, &mut report).await;
                                }
                                report.in_flight = self.in_flight();
                                Ok(report)
                            }
                            Err(err) => Err(err),
                        };
                        self.report("public PRs", result);
                        search.set(public(FALLBACK));
                    }
                    outcome = &mut refresh => {
                        if let Some(feed) = outcome {
                            let report = self.process_page(feed).await;
                            self.report("repository", Ok(report));
                        }
                        break;
                    }
                }
            }
        }
    }

    fn report(&self, source: &str, result: Result<PollReport>) {
        match result {
            Ok(report) => {
                self.metrics.record_success();
                if source != "repository" || report.started != 0 || report.failed != 0 {
                    info!(
                        source,
                        seen = report.seen,
                        skipped = report.skipped,
                        started = report.started,
                        failed = report.failed,
                        in_flight = report.in_flight,
                        "poll complete"
                    );
                }
            }
            Err(err) => error!(source, error = ?err, "poll failed"),
        }
    }

    async fn process_page(&self, feed: &mut Feed) -> PollReport {
        let mut report = PollReport::default();
        match &mut feed.page {
            Page::Pulls { listing, source } => {
                for entry in listing.pending() {
                    let candidate = AutoReviewCandidate::listed(entry.item.clone(), source.clone());
                    entry.pending =
                        self.handle_pull(candidate, &mut report).await == Disposition::Retry;
                }
            }
            Page::Comments { listing } => {
                for entry in listing.pending() {
                    match self.handle_comment(&entry.item, &mut report).await {
                        Ok(outcome) => entry.pending = outcome == Disposition::Retry,
                        Err(err) => {
                            error!(comment = entry.item.url(), error = ?err, "comment poll failed");
                            report.failed += 1;
                        }
                    }
                }
            }
        }
        report.in_flight = self.in_flight();
        report
    }

    async fn handle_comment(
        &self,
        comment: &ApiComment,
        report: &mut PollReport,
    ) -> Result<Disposition> {
        if !is_recent(comment, Utc::now(), self.review_request_window) {
            return Ok(Disposition::Settled);
        }
        let Some(request) = self.mention_request(comment.author(), comment.body())? else {
            return Ok(Disposition::Settled);
        };
        report.seen += 1;
        if self.at_capacity() {
            report.skipped += 1;
            return Ok(Disposition::Retry);
        }
        let admission = self
            .admit_request(
                comment.node_id().to_owned(),
                request,
                comment.resolve(&self.github),
            )
            .await?;
        self.dispatch(admission, report).await
    }
}

fn is_recent(comment: &ApiComment, now: DateTime<Utc>, window: ChronoDuration) -> bool {
    comment.updated_at().is_some_and(|at| now - at <= window)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_accelerates_only_the_same_repository_and_preserves_backoff() {
        let now = Instant::now();
        let feed = |slug: &str, delay| {
            let repo = RepoSlug::parse(slug).unwrap();
            Feed {
                page: Page::Comments {
                    listing: Listing::comments(&repo, CommentKind::Inline),
                },
                repo,
                due: now + delay,
                active_until: now,
            }
        };
        let mut feeds = [
            feed("o/r", Duration::ZERO),
            feed("o/r", IDLE),
            feed("o/r", FALLBACK),
            feed("o/other", IDLE),
        ];
        schedule(&mut feeds, 0, now, true);
        assert_eq!(feeds[0].due, now + ACTIVE);
        assert_eq!(feeds[1].due, now + ACTIVE);
        assert_eq!(feeds[2].due, now + FALLBACK);
        assert_eq!(feeds[3].due, now + IDLE);
        let expiry = now + ACTIVE_WINDOW;
        schedule(&mut feeds, 1, expiry - Duration::from_secs(1), false);
        assert_eq!(feeds[1].due, expiry - Duration::from_secs(1) + ACTIVE);
        schedule(&mut feeds, 0, expiry, false);
        assert_eq!(feeds[0].due, expiry + IDLE);
    }

    #[test]
    fn comment_lookback_includes_the_boundary_and_uses_the_edit_time() {
        let now = Utc::now();
        let window = ChronoDuration::hours(24);
        let recent = |updated_at: &str| {
            let comment = serde_json::from_value(serde_json::json!({
                "node_id":"node","url":"u","html_url":"h","user":{"login":"a"},"body":"@maid-bot",
                "created_at": (now - window - window).to_rfc3339(),
                "updated_at": updated_at,
            }))
            .unwrap();
            is_recent(&comment, now, window)
        };
        assert!(recent(&(now - window).to_rfc3339()));
        assert!(!recent(
            &(now - window - ChronoDuration::seconds(1)).to_rfc3339()
        ));
        assert!(!recent("invalid"));
    }
}
