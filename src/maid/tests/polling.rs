use super::*;
use crate::github::{GitHubApiRequestRate, GitHubRestClient};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

async fn serve(listener: TcpListener, mut respond: impl FnMut(&str, &str, &str) -> String) {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        // poll_until can drop a request at any point during shutdown.
        if let Err(err) = serve_request(stream, &mut respond).await {
            use std::io::ErrorKind;
            assert!(
                matches!(
                    err.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::BrokenPipe
                        | ErrorKind::UnexpectedEof
                        | ErrorKind::ConnectionAborted
                ),
                "{err}"
            );
        }
    }
}

async fn serve_request(
    stream: tokio::net::TcpStream,
    respond: &mut impl FnMut(&str, &str, &str) -> String,
) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        if stream.read_line(&mut headers).await? == 0 {
            return Ok(());
        }
    }
    let length = headers
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |size| size.parse().unwrap());
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await?;
    let request = headers
        .lines()
        .next()
        .unwrap()
        .strip_suffix(" HTTP/1.1")
        .unwrap();
    let response = respond(request, &headers, std::str::from_utf8(&body).unwrap());
    stream.write_all(response.as_bytes()).await
}

fn ok(headers: &str, body: impl ToString) -> String {
    let body = body.to_string();
    format!(
        "HTTP/1.1 200 OK\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn client(listener: &TcpListener) -> GitHubRestClient {
    let mut github = GitHubRestClient::with_options(
        "token",
        None,
        GitHubApiRequestRate::per_hour(3_600_000).unwrap(),
        Default::default(),
    );
    github.fixture = Some(listener.local_addr().unwrap());
    github
}

#[tokio::test]
async fn conditional_get_keeps_last_good_page_and_replaces_or_clears_its_validator() {
    use crate::github::{CommentKind, Listing};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let github = client(&listener);
    let mut replies = [
        (None, ok("etag: W/\"A\"\r\n", json!([{
            "node_id":"node","url":"u","html_url":"h","body":"first","user":{"login":"a"},"created_at":"2026-01-01T00:00:00Z"
        }]))),
        (Some("W/\"A\""), "HTTP/1.1 304 Not Modified\r\netag: \"B\"\r\nconnection: close\r\n\r\n".to_owned()),
        (Some("\"B\""), ok("etag: \"bad\"\r\n","[{}]")),
        (Some("\"B\""), ok("","[]")),
        (None, ok("","[]")),
        (None, "HTTP/1.1 304 Not Modified\r\nconnection: close\r\n\r\n".to_owned()),
    ].into_iter();
    let server = tokio::spawn(serve(listener, move |_, headers, _| {
        let (validator, reply) = replies.next().unwrap();
        assert_eq!(
            headers
                .lines()
                .find_map(|s| s.strip_prefix("if-none-match: ")),
            validator
        );
        reply
    }));
    let mut page = Listing::comments(&RepoSlug::parse("o/r").unwrap(), CommentKind::Conversation);
    assert!(page.refresh(&github).await.unwrap());
    assert!(!page.refresh(&github).await.unwrap());
    assert!(page.refresh(&github).await.is_err());
    assert_eq!(page.pending().next().unwrap().item.body(), "first");
    assert!(page.refresh(&github).await.unwrap());
    assert!(page.pending().next().is_none());
    assert!(!page.refresh(&github).await.unwrap());
    // An unsolicited 304 cannot stand in for a successful read.
    assert!(page.refresh(&github).await.is_err());
    server.abort();
}

fn pull() -> serde_json::Value {
    json!({
        "url":"https://api.github.com/repos/o/r/pulls/1",
        "state":"open",
        "html_url":"https://github.com/o/r/pull/1",
        "user":{"login":"dionysuzx"}, "number":1,
        "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z",
        "head":{"sha":"a".repeat(40)},
        "base":{"repo":{"owner":{"login":"o"},"name":"r","clone_url":"https://github.com/o/r.git"}}
    })
}

fn comment(inline: bool) -> serde_json::Value {
    let kind = if inline { "pulls" } else { "issues" };
    let parent = if inline {
        "pull_request_url"
    } else {
        "issue_url"
    };
    json!({
        "node_id":kind,
        "url":format!("https://api.github.com/repos/o/r/{kind}/comments/2"),
        "html_url":format!("https://github.com/o/r/pull/1#{kind}-2"),
        "body":format!("@maid-bot {kind}"),"user":{"login":"Dionysuzx"},
        "created_at":Utc::now().to_rfc3339(),
        (parent):format!("https://api.github.com/repos/o/r/{kind}/1")
    })
}

fn revision(comment: &serde_json::Value, reacted: bool) -> serde_json::Value {
    json!({"data":{
        "viewer":{"login":"maid-bot"},
        "node":{
            "author":{"__typename":"User","login":comment["user"]["login"]}, "body": comment["body"],
            "editor":null, "lastEditedAt":null,
            "reactionGroups":[{"content":"THUMBS_UP","viewerHasReacted":reacted}]
        }
    }})
}

#[tokio::test]
async fn repository_pages_retry_after_capacity_returns_during_the_notification_wait() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let github = client(&listener);
    let agent = FakeAgent::default();
    let mut worker = Maid::new(
        github,
        idle_worktrees(),
        AgentPanel::new(vec![Arc::new(agent.clone())]).unwrap(),
        templates(),
        "maid-bot",
        ["dionysuzx"],
    )
    .with_auto_review_accounts(["dionysuzx"])
    .with_auto_review_repos([RepoSlug::parse("o/r").unwrap()])
    .into_concurrent(3);
    let mut busy = Some(
        worker
            .workers
            .as_ref()
            .unwrap()
            .slots
            .clone()
            .try_acquire_many_owned(3)
            .unwrap(),
    );
    let requests = Arc::new(StdMutex::new(Vec::new()));
    let records = requests.clone();
    let mut handled = HashSet::new();
    let server = tokio::spawn(serve(listener, move |request, headers, body| {
        records.lock().unwrap().push(request.to_owned());
        if request.starts_with("GET /notifications?") {
            return ok("x-poll-interval: 60\r\n", "[]");
        }
        let path = request.split('?').next().unwrap();
        let listing = match path {
            "GET /repos/o/r/pulls" => json!([pull()]),
            "GET /repos/o/r/issues/comments" | "GET /repos/o/r/pulls/comments" => {
                assert!(request.contains("sort=updated&direction=desc"));
                let inline = path.ends_with("pulls/comments");
                let mut untrusted = comment(inline);
                untrusted["user"]["login"] = json!("outsider");
                untrusted["url"] = json!("https://api.github.com/repos/o/r/issues/comments/3");
                let mut other_bot = comment(inline);
                other_bot["body"] = json!("@maid-bot-test review");
                other_bot["url"] = json!("https://api.github.com/repos/o/r/issues/comments/4");
                json!([untrusted, other_bot, comment(inline)])
            }
            "GET /repos/o/r/issues/comments/2" => return ok("", comment(false)),
            "PATCH /notifications/threads/n1" => return ok("", "{}"),
            "GET /repos/o/r/issues/1" => {
                return ok("", json!({"pull_request":{"url":pull()["url"]}}));
            }
            "GET /repos/o/r/pulls/1" => return ok("", pull()),
            "POST /repos/o/r/issues/1/comments" => return ok("", "{}"),
            _ if path.starts_with("GET /repos/o/r/git/commits/") => {
                return ok("", json!({"tree":{"sha":"b".repeat(40)}}));
            }
            "POST /graphql" => {
                let query: serde_json::Value = serde_json::from_str(body).unwrap();
                let kind = query["variables"]["id"].as_str().unwrap();
                assert!(matches!(kind, "issues" | "pulls"));
                let key = format!("/repos/o/r/{kind}/comments/2/reactions");
                return ok(
                    "",
                    revision(&comment(kind == "pulls"), handled.contains(&key)),
                );
            }
            _ if path.starts_with("POST ") && path.ends_with("/reactions") => {
                let key = path.split_whitespace().nth(1).unwrap();
                if body.contains("+1") {
                    handled.insert(key.to_owned());
                }
                return ok("", "{}");
            }
            _ => panic!("unexpected request {request}"),
        };
        let tag = format!("\"{}\"", path.trim_start_matches("GET "));
        if headers.contains("if-none-match:") {
            drop(busy.take());
            assert!(headers.contains(&format!("if-none-match: {tag}\r\n")));
            return "HTTP/1.1 304 Not Modified\r\nconnection: close\r\n\r\n".to_string();
        }
        ok(&format!("etag: {tag}\r\n"), listing)
    }));
    let done = async {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            if agent.prompts().len() >= 3 {
                break;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), worker.poll_until(done))
        .await
        .unwrap();
    worker.drain().await;
    // The inbox catches up with an already completed direct mention.
    let report = worker
        .handle_notifications(vec![notification("n1")])
        .await
        .unwrap();
    assert_eq!((report.started, report.failed), (0, 0));
    let log = requests.lock().unwrap();
    assert_eq!(
        log.iter()
            .filter(|s| s.starts_with("GET /notifications?"))
            .count(),
        1
    );
    assert_eq!(
        log.iter()
            .filter(|s| *s == "POST /repos/o/r/issues/1/comments")
            .count(),
        3
    );
    assert_eq!(
        log.iter()
            .filter(|s| s.contains("per_page=50") && !s.contains("notifications"))
            .count(),
        6
    );
    assert_eq!(log.iter().filter(|s| s.starts_with("PATCH ")).count(), 1);
    assert_eq!(
        log.iter()
            .filter(|s| *s == "GET /repos/o/r/issues/1")
            .count(),
        1
    );
    assert_eq!(
        log.iter()
            .filter(|s| *s == "GET /repos/o/r/pulls/1")
            .count(),
        4
    );
    assert_eq!(agent.prompts().len(), 3);
    server.abort();
}

#[tokio::test]
async fn direct_and_inbox_mentions_require_a_trusted_editor_even_with_identical_rest_timestamps() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent = FakeAgent::default();
    let mut worker = Maid::new(
        client(&listener),
        idle_worktrees(),
        AgentPanel::new(vec![Arc::new(agent.clone())]).unwrap(),
        templates(),
        "maid-bot",
        ["dionysuzx", "trusted-editor", "maid-bot"],
    )
    .with_auto_review_repos([RepoSlug::parse("o/r").unwrap()])
    .into_concurrent(2);

    let editor = Arc::new(StdMutex::new(Some(("Bot", "trusted-editor"))));
    let current_editor = editor.clone();
    let checked = Arc::new(Notify::new());
    let verified = checked.clone();
    let reactions = Arc::new(StdMutex::new(Vec::new()));
    let posted = reactions.clone();
    let server = tokio::spawn(serve(listener, move |request, _, body| {
        let mut candidate = comment(true);
        candidate["updated_at"] = candidate["created_at"].clone();
        match request.split('?').next().unwrap() {
            "GET /notifications" => ok("x-poll-interval: 60\r\n", "[]"),
            "GET /repos/o/r/pulls"
            | "GET /repos/o/r/issues/comments"
            | "GET /repos/o/r/issues/1/comments" => ok("", "[]"),
            "GET /repos/o/r/pulls/comments" | "GET /repos/o/r/pulls/1/comments" => {
                ok("", json!([candidate]))
            }
            "GET /repos/o/r/pulls/comments/2" => ok("", candidate),
            "GET /repos/o/r/pulls/1" => ok("", pull()),
            "POST /graphql" => {
                let mut response = revision(&candidate, false);
                let node = &mut response["data"]["node"];
                node["lastEditedAt"] = candidate["created_at"].clone();
                node["editor"] = json!(
                    current_editor
                        .lock()
                        .unwrap()
                        .map(|(kind, login)| json!({"__typename":kind,"login":login}))
                );
                verified.notify_one();
                ok("", response)
            }
            "PATCH /notifications/threads/n1" | "POST /repos/o/r/issues/1/comments" => ok("", "{}"),
            "POST /repos/o/r/pulls/comments/2/reactions" => {
                let reaction: serde_json::Value = serde_json::from_str(body).unwrap();
                posted.lock().unwrap().push(reaction["content"].clone());
                ok("", "{}")
            }
            _ => panic!("unexpected request {request}"),
        }
    }));
    tokio::time::timeout(
        Duration::from_secs(5),
        worker.poll_until(checked.notified()),
    )
    .await
    .unwrap();
    worker.drain().await;
    assert!(agent.prompts().is_empty());
    assert!(reactions.lock().unwrap().is_empty());

    let mut inbox = notification("n1");
    inbox.latest_comment_url = Some(comment(true)["url"].as_str().unwrap().to_owned());
    for actor in [
        Some(("Bot", "trusted-editor")),
        Some(("User", "outsider")),
        None,
        Some(("User", "MAID-BOT")),
    ] {
        *editor.lock().unwrap() = actor;
        let report = worker
            .handle_notifications(vec![inbox.clone()])
            .await
            .unwrap();
        assert_eq!((report.started, report.failed), (0, 0));
    }
    assert!(agent.prompts().is_empty());
    assert!(reactions.lock().unwrap().is_empty());

    *editor.lock().unwrap() = Some(("User", "Trusted-Editor"));
    let report = worker.handle_notifications(vec![inbox]).await.unwrap();
    worker.drain().await;
    assert_eq!((report.started, report.failed), (1, 0));
    assert_eq!(agent.prompts().len(), 1);
    assert_eq!(*reactions.lock().unwrap(), vec![json!("eyes"), json!("+1")]);
    server.abort();
}

#[tokio::test]
async fn verification_fails_closed_on_partial_results_and_changed_comment_text_or_author() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let github = client(&listener);
    let original = revision(&comment(false), false);
    let mention = mention("dionysuzx", "@maid-bot issues");
    let mut cases = Vec::new();
    for (pointer, value) in [
        ("/data/node/body", json!("@maid-bot different")),
        ("/data/node/author/login", json!("outsider")),
        ("/data/node/author/__typename", json!("Bot")),
        ("/data/node/author/__typename", json!("Unknown")),
        ("/data/node/editor", json!({"login":"dionysuzx"})),
        ("/data/viewer/login", json!("wrong-bot")),
        ("/data/node/reactionGroups", json!([])),
        ("/data/node", json!(null)),
    ] {
        let mut data = original.clone();
        *data.pointer_mut(pointer).unwrap() = value;
        cases.push(data);
    }
    for missing in ["editor", "lastEditedAt"] {
        let mut data = original.clone();
        data["data"]["node"]
            .as_object_mut()
            .unwrap()
            .remove(missing);
        cases.push(data);
    }
    let mut partial = original.clone();
    partial["errors"] = json!([{"message":"editor unavailable"}]);
    cases.push(partial);
    let count = cases.len();
    cases.push(original);
    let mut replies = cases.into_iter();
    let server = tokio::spawn(serve(listener, move |request, _, _| {
        assert_eq!(request, "POST /graphql");
        ok("", replies.next().unwrap())
    }));
    for _ in 0..count {
        assert!(github.mention_status(&mention, "maid-bot").await.is_err());
    }
    assert_eq!(
        github.mention_status(&mention, "maid-bot").await.unwrap(),
        MentionStatus::Original
    );
    server.abort();
}

#[tokio::test]
async fn app_authors_and_editors_require_the_explicit_rest_bot_login() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let github = client(&listener);
    let mut logins = ["helper", "helper[bot]"].into_iter();
    let server = tokio::spawn(serve(listener, move |_, _, _| {
        let mut response = revision(&comment(false), false);
        let node = &mut response["data"]["node"];
        let actor = json!({"__typename":"Bot","login":logins.next().unwrap()});
        node["author"] = actor.clone();
        node["editor"] = actor;
        node["lastEditedAt"] = json!("2026-12-01T00:00:00Z");
        ok("", response)
    }));
    for (account, expected) in [
        ("helper[bot]", true),
        ("HELPER[bot]", true),
        ("helper", false),
    ] {
        let maid = Maid::new(
            github.clone(),
            idle_worktrees(),
            AgentPanel::new(vec![Arc::new(FakeAgent::default())]).unwrap(),
            templates(),
            "maid-bot",
            [account],
        );
        let mention = mention("Helper[bot]", "@maid-bot issues");
        let admission = maid.admit_mention(mention).await.unwrap();
        assert_eq!(matches!(admission, Admission::Ready(_)), expected);
    }
    server.abort();
}

#[tokio::test]
async fn a_new_page_retries_unfinished_and_edited_comments_only() {
    use crate::github::{CommentKind, Listing};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let github = client(&listener);
    let original = comment(false);
    let other = comment(true);
    let mut edited = original.clone();
    edited["body"] = json!("@maid-bot updated");
    let mut pages = [
        json!([original, other]),
        json!([other, original]),
        json!([edited, other]),
    ]
    .into_iter();
    let server = tokio::spawn(serve(listener, move |_, _, _| {
        ok("", pages.next().unwrap())
    }));
    let mut page = Listing::comments(&RepoSlug::parse("o/r").unwrap(), CommentKind::Conversation);
    assert!(page.refresh(&github).await.unwrap());
    page.pending().next().unwrap().pending = false;
    assert!(page.refresh(&github).await.unwrap());
    let mut remaining = page.pending();
    assert_eq!(remaining.next().unwrap().item.node_id(), "pulls");
    assert!(remaining.next().is_none());
    drop(remaining);
    assert!(page.refresh(&github).await.unwrap());
    assert_eq!(
        page.pending().map(|e| e.item.body()).collect::<Vec<_>>(),
        ["@maid-bot updated", "@maid-bot pulls"]
    );
    server.abort();
}

#[tokio::test]
async fn inbox_waits_for_the_repository_worker_even_with_a_free_slot() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent = BlockingAgent::new();
    let mut worker = Maid::new(
        client(&listener),
        idle_worktrees(),
        AgentPanel::new(vec![Arc::new(agent.clone())]).unwrap(),
        templates(),
        "maid-bot",
        ["dionysuzx"],
    )
    .with_auto_review_repos([RepoSlug::parse("o/r").unwrap()])
    .into_concurrent(2);
    let events = Arc::new(StdMutex::new(Vec::new()));
    let log = events.clone();
    let mut handled = false;
    let server = tokio::spawn(serve(listener, move |request, _, body| {
        match request.split('?').next().unwrap() {
            "GET /notifications" => ok("x-poll-interval: 60\r\n", "[]"),
            "GET /repos/o/r/pulls"
            | "GET /repos/o/r/pulls/comments"
            | "GET /repos/o/r/pulls/1/comments" => ok("", "[]"),
            "GET /repos/o/r/issues/comments" | "GET /repos/o/r/issues/1/comments" => {
                ok("", json!([comment(false)]))
            }
            "GET /repos/o/r/issues/comments/2" => ok("", comment(false)),
            "GET /repos/o/r/issues/1" => ok("", json!({"pull_request":{"url":pull()["url"]}})),
            "GET /repos/o/r/pulls/1" => ok("", pull()),
            "POST /graphql" => {
                log.lock().unwrap().push("verify");
                ok("", revision(&comment(false), handled))
            }
            "POST /repos/o/r/issues/comments/2/reactions" => {
                handled = body.contains("+1");
                ok("", "{}")
            }
            "POST /repos/o/r/issues/1/comments" => {
                log.lock().unwrap().push("reply");
                ok("", "{}")
            }
            "PATCH /notifications/threads/n1" => {
                log.lock().unwrap().push("read");
                ok("", "{}")
            }
            _ => panic!("unexpected request {request}"),
        }
    }));
    tokio::time::timeout(
        Duration::from_secs(5),
        worker.poll_until(agent.entered.wait()),
    )
    .await
    .unwrap();
    let busy = worker
        .handle_notifications(vec![notification("n1")])
        .await
        .unwrap();
    assert_eq!((busy.started, busy.failed, busy.in_flight), (0, 0, 1));
    assert_eq!(*events.lock().unwrap(), ["verify"]);
    agent.release.notify_one();
    worker.drain().await;
    let done = worker
        .handle_notifications(vec![notification("n1")])
        .await
        .unwrap();
    assert_eq!((done.started, done.failed), (0, 0));
    assert_eq!(
        *events.lock().unwrap(),
        ["verify", "reply", "verify", "read"]
    );
    server.abort();
}

#[tokio::test]
async fn cancelled_connections_do_not_break_the_next_poll() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let github = client(&listener);
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(listener, |_, _, _| ok("", "[]")));
    for partial in ["", "GET /", "POST / HTTP/1.1\r\ncontent-length: 5\r\n\r\nx"] {
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        socket.write_all(partial.as_bytes()).await.unwrap();
        socket.shutdown().await.unwrap();
    }
    assert!(github.notifications().await.unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn a_late_public_result_cannot_undo_a_repository_review() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let agent = FakeAgent::default();
    let worker = Maid::new(
        client(&listener),
        idle_worktrees(),
        AgentPanel::new(vec![Arc::new(agent.clone())]).unwrap(),
        templates(),
        "maid-bot",
        ["dionysuzx"],
    )
    .with_auto_review_accounts(["dionysuzx"])
    .with_public_auto_review_accounts(["dionysuzx"])
    .with_review_cadence(ReviewCadence::EveryHead);
    let old = pushed(&pr(), &"a".repeat(40));
    let new = pushed(&pr(), "b");
    let current = Arc::new(StdMutex::new(pull()));
    let live = current.clone();
    let server = tokio::spawn(serve(listener, move |path, _, _| match path {
        "GET /repos/o/r/pulls/1" => ok("", live.lock().unwrap().clone()),
        "POST /repos/o/r/issues/1/comments" | "POST /repos/o/r/issues/1/reactions" => ok("", "{}"),
        _ if path.starts_with("GET /repos/o/r/git/commits/") => {
            ok("", json!({"tree":{"sha":path.rsplit('/').next().unwrap()}}))
        }
        _ => panic!("unexpected request {path}"),
    }));
    let repository = |pr: &PullRequest| {
        AutoReviewCandidate::listed(
            OpenPullRequest {
                pull_request: pr.clone(),
                requested_reviewers: vec![],
                created_at: None,
                updated_at: None,
            },
            AutoReviewSource::Repository,
        )
    };
    let mut report = PollReport::default();
    worker.handle_pull(repository(&old), &mut report).await;
    assert_eq!(report.responded, 1);
    let delayed = AutoReviewCandidate::public_author(old.clone(), "dionysuzx");
    current.lock().unwrap()["head"]["sha"] = json!(new.head.to_string());
    worker.handle_pull(repository(&new), &mut report).await;
    assert_eq!(report.responded, 2);
    worker.handle_pull(delayed.clone(), &mut report).await;
    assert_eq!(report.responded, 2);
    assert_eq!(
        worker
            .reviewed_heads
            .last_reviewed(&new)
            .unwrap()
            .unwrap()
            .commit,
        new.head
    );

    // A real force-push back to A is distinct from the stale search result.
    *current.lock().unwrap() = pull();
    current.lock().unwrap()["state"] = json!("closed");
    worker.handle_pull(delayed.clone(), &mut report).await;
    assert_eq!(report.responded, 2);
    current.lock().unwrap()["state"] = json!("open");
    worker.handle_pull(delayed, &mut report).await;
    assert_eq!(report.responded, 3);
    assert_eq!(report.failed, 0);
    assert_eq!(agent.prompts().len(), 3);
    server.abort();
}
