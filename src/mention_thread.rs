//! Decisions for a single claimed comment. A thread is only a discovery source.
use crate::domain::{AgentTask, AgentTaskOrigin, CommentMention, MentionRequest, MentionStatus};
use std::collections::HashSet;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MentionAction {
    Ignore,
    ConfirmHandled,
    RestoreReaction,
    Respond,
}

pub(crate) fn trusted(login: &str, bot: &str, masters: &HashSet<String>) -> bool {
    !login.eq_ignore_ascii_case(bot) && masters.contains(&login.to_ascii_lowercase())
}

pub(crate) fn decide(
    status: MentionStatus,
    already_posted: bool,
    bot: &str,
    masters: &HashSet<String>,
) -> MentionAction {
    match status {
        MentionStatus::Handled => return MentionAction::ConfirmHandled,
        MentionStatus::Original => {}
        MentionStatus::EditedBy(login) if trusted(&login, bot, masters) => {}
        _ => return MentionAction::Ignore,
    }
    if already_posted {
        MentionAction::RestoreReaction
    } else {
        MentionAction::Respond
    }
}

pub(crate) fn mention_task(mention: &CommentMention, request: MentionRequest) -> AgentTask {
    AgentTask {
        pr_url: mention.target.html_url().to_owned(),
        origin: AgentTaskOrigin::Mention {
            mention_url: mention.html_url.clone(),
            raw_body: request.raw_body,
            cleaned_text: request.cleaned_text,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_trusted_unanswered_comments_can_start_work() {
        let trusted = HashSet::from(["alice".to_owned(), "bot".to_owned()]);
        for posted in [true, false] {
            let action = |status| decide(status, posted, "Bot", &trusted);
            assert_eq!(
                action(MentionStatus::Handled),
                MentionAction::ConfirmHandled
            );
            let pending = if posted {
                MentionAction::RestoreReaction
            } else {
                MentionAction::Respond
            };
            assert_eq!(action(MentionStatus::Original), pending);
            assert_eq!(action(MentionStatus::EditedBy("ALICE".into())), pending);
            for editor in ["alice[bot]", "other", "bot"] {
                assert_eq!(
                    action(MentionStatus::EditedBy(editor.into())),
                    MentionAction::Ignore
                );
            }
            assert_eq!(action(MentionStatus::UnknownEditor), MentionAction::Ignore);
        }
    }
}
