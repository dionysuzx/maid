use crate::{agent::AgentLabel, domain::CommitSha};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentReply<'a> {
    Responded(&'a str),
    /// Maid logs the error rather than posting it, since stderr can hold
    /// details that do not belong in a public comment.
    Failed,
}

/// GitHub rejects a comment body longer than this many characters.
const GITHUB_COMMENT_LIMIT: usize = 65_536;
const TRUNCATED_NOTE: &str = "_Truncated to fit GitHub's comment limit._";

/// One section per agent, in panel order, then the exact prompt every agent
/// received. Each section names its commit, since the author may push again
/// before the comment posts. GitHub links the bare SHA.
///
/// GitHub rejects an over-long comment outright, which would lose every
/// reply, so when the whole comment does not fit, each reply and the prompt
/// is cut to an equal share that shrinks until it fits. The share is measured
/// rather than computed because fences grow with the backticks they enclose.
pub fn agent_comment(
    commit: Option<&CommitSha>,
    replies: &[(&AgentLabel, AgentReply<'_>)],
    prompt: &str,
) -> String {
    let mut comment = render(commit, replies, prompt, usize::MAX);
    let mut share = GITHUB_COMMENT_LIMIT / (replies.len() + 1);
    while comment.chars().count() > GITHUB_COMMENT_LIMIT && share > 0 {
        comment = render(commit, replies, prompt, share);
        share = share * 9 / 10;
    }
    comment
}

/// Renders the comment with each reply and the prompt cut to `max_chars`.
fn render(
    commit: Option<&CommitSha>,
    replies: &[(&AgentLabel, AgentReply<'_>)],
    prompt: &str,
    max_chars: usize,
) -> String {
    let sections: Vec<String> = replies
        .iter()
        .map(|(label, reply)| agent_section(label, commit, *reply, max_chars))
        .collect();

    format!(
        "{}\n\n{}",
        sections.join("\n\n---\n\n"),
        prompt_details(prompt, max_chars)
    )
}

fn agent_section(
    label: &AgentLabel,
    commit: Option<&CommitSha>,
    reply: AgentReply<'_>,
    max_chars: usize,
) -> String {
    let at = commit
        .map(|commit| format!("\nAt {commit}."))
        .unwrap_or_default();
    let body = match reply {
        AgentReply::Responded(response) => match truncated(response, max_chars) {
            None => response.to_string(),
            // Fenced, so markdown cut mid-block cannot spill into later sections.
            Some(start) => format!("{}\n\n{TRUNCATED_NOTE}", fenced(start)),
        },
        AgentReply::Failed => "Failed. The error is in Maid's logs.".to_string(),
    };
    format!("### {label}{at}\n\n{body}")
}

/// Collapsed, and fenced so a quoted code block cannot end it early.
fn prompt_details(prompt: &str, max_chars: usize) -> String {
    let (shown, note) = match truncated(prompt, max_chars) {
        None => (prompt, String::new()),
        Some(start) => (start, format!("\n\n{TRUNCATED_NOTE}")),
    };
    format!(
        "<details>\n<summary>Input prompt</summary>\n\n{}{note}\n\n</details>",
        fenced(shown)
    )
}

/// A `text` code block fenced longer than any backtick run inside `text`.
fn fenced(text: &str) -> String {
    let fence = "`".repeat(longest_backtick_run(text).max(2) + 1);
    format!("{fence}text\n{}\n{fence}", text.trim_end())
}

/// The first `max_chars` characters of `text`, or `None` when it already fits.
fn truncated(text: &str, max_chars: usize) -> Option<&str> {
    text.char_indices()
        .nth(max_chars)
        .map(|(end, _)| &text[..end])
}

fn longest_backtick_run(text: &str) -> usize {
    text.split(|ch| ch != '`').map(str::len).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentKind;

    fn label(kind: AgentKind, model: &str) -> AgentLabel {
        AgentLabel {
            kind,
            model: model.to_string(),
            effort: "high".to_string(),
        }
    }

    #[test]
    fn stitches_each_agent_section_above_the_collapsed_prompt() {
        let commit = CommitSha::parse(&"a".repeat(40)).unwrap();
        let codex = label(AgentKind::Codex, "gpt-5.5");
        let claude = label(AgentKind::Claude, "claude-opus-5-5");

        let comment = agent_comment(
            Some(&commit),
            &[
                (&codex, AgentReply::Responded("1. **[P1] Bug.**")),
                (&claude, AgentReply::Failed),
            ],
            "please review\n",
        );

        let sha = "a".repeat(40);
        assert_eq!(
            comment,
            format!(
                "### codex · gpt-5.5 · high\nAt {sha}.\n\n1. **[P1] Bug.**\n\n---\n\n\
                 ### claude · claude-opus-5-5 · high\nAt {sha}.\n\nFailed. The error is in Maid's logs.\n\n\
                 <details>\n<summary>Input prompt</summary>\n\n```text\nplease review\n```\n\n</details>"
            )
        );
    }

    #[test]
    fn omits_the_commit_when_the_target_has_none() {
        let codex = label(AgentKind::Codex, "gpt-5.5");

        let comment = agent_comment(None, &[(&codex, AgentReply::Responded("done"))], "p");

        assert!(comment.starts_with("### codex · gpt-5.5 · high\n\ndone\n\n<details>"));
    }

    #[test]
    fn fences_the_prompt_beyond_any_backtick_run_inside_it() {
        let codex = label(AgentKind::Codex, "gpt-5.5");

        let comment = agent_comment(
            None,
            &[(&codex, AgentReply::Responded("done"))],
            "quoted:\n````rust\nfn main() {}\n````",
        );

        assert!(comment.contains("\n`````text\nquoted:\n````rust\nfn main() {}\n````\n`````\n"));
    }

    #[test]
    fn cuts_long_replies_and_prompt_to_fit_github_comment_limit() {
        let antigravity = label(AgentKind::Antigravity, "gemini-4-neon-high");
        let claude = label(AgentKind::Claude, "claude-opus-5-5");
        let codex = label(AgentKind::Codex, "gpt-5.5");
        let long_reply = format!("```rust\n{}", "é".repeat(40_000));

        let comment = agent_comment(
            None,
            &[
                (&antigravity, AgentReply::Responded(&long_reply)),
                (&claude, AgentReply::Responded("short review")),
                (&codex, AgentReply::Responded(&long_reply)),
            ],
            &"p".repeat(40_000),
        );

        assert!(comment.chars().count() <= GITHUB_COMMENT_LIMIT);
        assert!(comment.contains("### claude · claude-opus-5-5 · high\n\nshort review\n\n---"));
        assert!(comment.contains("### codex · gpt-5.5 · high\n\n````text\n```rust\n"));
        assert_eq!(comment.matches(TRUNCATED_NOTE).count(), 3);
        assert!(comment.ends_with(&format!("```\n\n{TRUNCATED_NOTE}\n\n</details>")));
    }

    #[test]
    fn fits_github_comment_limit_when_fences_grow_with_backticks() {
        let antigravity = label(AgentKind::Antigravity, "gemini-4-neon-high");
        let claude = label(AgentKind::Claude, "claude-opus-5-5");
        let codex = label(AgentKind::Codex, "gpt-5.5");
        let backticks = "`".repeat(40_000);

        let comment = agent_comment(
            None,
            &[
                (&antigravity, AgentReply::Responded(&backticks)),
                (&claude, AgentReply::Responded(&backticks)),
                (&codex, AgentReply::Responded(&backticks)),
            ],
            &backticks,
        );

        assert!(comment.chars().count() <= GITHUB_COMMENT_LIMIT);
        assert_eq!(comment.matches(TRUNCATED_NOTE).count(), 4);
    }
}
