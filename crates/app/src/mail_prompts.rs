//! `utils/mail-prompts.ts`: ready-made workflows offered as MCP prompts. Each one is only an instruction to the
//! assistant naming the tools to use; every one tells it to ask before it sends or changes anything.

use std::collections::HashMap;

use crate::definitions::{Toolset, is_tool_listed};

pub struct MailPromptArgument {
    pub name: &'static str,
    pub description: &'static str,
    pub required: bool,
}

pub struct MailPrompt {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub arguments: &'static [MailPromptArgument],
    /// The tools this workflow names; a test keeps this list and the text in step.
    pub tools: &'static [&'static str],
    pub render: fn(&HashMap<String, String>) -> String,
}

const ASK_FIRST: &str = "Do not send anything or change the mailbox without asking me first.";

fn arg<'a>(args: &'a HashMap<String, String>, name: &str) -> &'a str {
    args.get(name).map(String::as_str).unwrap_or("")
}

pub const MAIL_PROMPTS: &[MailPrompt] = &[
    MailPrompt {
        name: "morning-brief",
        title: "Morning brief",
        description: "What needs you today: unread, who is waiting on you, and what you are waiting on.",
        arguments: &[],
        tools: &["get_inbox_digest", "get_follow_up_candidates"],
        render: |_| {
            format!(
                "Give me a short brief of my mail. Use get_inbox_digest for what is unread and what is waiting on me, and \
                 get_follow_up_candidates for what I sent that nobody answered. Group it as: (1) needs me today, (2) can wait, \
                 (3) I am waiting on others. One line per thread, with the sender and why it matters. {ASK_FIRST}"
            )
        },
    },
    MailPrompt {
        name: "who-is-waiting-on-me",
        title: "Who is waiting on me",
        description: "Threads where the last word was theirs and a reply is due.",
        arguments: &[MailPromptArgument {
            name: "account",
            description: "Only this account (address or slug). Default: all.",
            required: false,
        }],
        tools: &["get_actionable_threads", "get_thread_brief"],
        render: |args| {
            let account = arg(args, "account");
            let scope = if account.is_empty() {
                String::new()
            } else {
                format!(" in the account {account}")
            };
            format!(
                "List the threads where someone is waiting for my reply{scope}, oldest first, using get_actionable_threads. \
                 For the five most urgent, use get_thread_brief and say in one sentence what they want from me. {ASK_FIRST}"
            )
        },
    },
    MailPrompt {
        name: "waiting-on-others",
        title: "Waiting on others",
        description: "Mail you sent that nobody answered, with a nudge or a reminder for each.",
        arguments: &[],
        tools: &[
            "get_follow_up_candidates",
            "set_reply_reminder",
            "list_reply_reminders",
        ],
        render: |_| {
            format!(
                "Find the mail I sent that nobody has answered, using get_follow_up_candidates, and skip the ones that already \
                 have a reminder (list_reply_reminders). For each, say how long it has waited and suggest either a short nudge \
                 (as a draft, not sent) or a reminder date (set_reply_reminder). Show me the list first; set no reminder until \
                 I pick. {ASK_FIRST}"
            )
        },
    },
    MailPrompt {
        name: "prepare-for-meeting",
        title: "Prepare for a meeting",
        description: "Recent history with a person or a company before you talk to them.",
        arguments: &[MailPromptArgument {
            name: "who",
            description: "A person's name or e-mail, or a domain such as example.com.",
            required: true,
        }],
        tools: &["prepare_meeting_context"],
        render: |args| {
            format!(
                "I am about to talk to {}. Use prepare_meeting_context to find our recent threads and summarise: \
                 what we last discussed, what is still open on each side, and anything with a date. Keep it to what I can read \
                 in a minute. {ASK_FIRST}",
                // JS template literal of an undefined argument
                args.get("who").map(String::as_str).unwrap_or("undefined")
            )
        },
    },
    MailPrompt {
        name: "answer-invitations",
        title: "Answer calendar invitations",
        description: "Find invitations you have not answered and propose accept, tentative or decline.",
        arguments: &[],
        tools: &["search_emails", "respond_to_invite"],
        render: |_| {
            format!(
                "Find calendar invitations in my inbox that I have not answered, using search_emails with an attachment filter \
                 for .ics files. For each, give the title, the time and the organizer, and propose accept, tentative or \
                 decline with a reason. Use respond_to_invite with dryRun first so I see the reply; send nothing until I say \
                 which ones. {ASK_FIRST}"
            )
        },
    },
    MailPrompt {
        name: "clean-up-newsletters",
        title: "Clean up newsletters",
        description: "The senders that fill your inbox, and which you could unsubscribe from.",
        arguments: &[],
        tools: &["top_senders", "get_unsubscribe_info"],
        render: |_| {
            format!(
                "Use top_senders to find who sends me the most mail, and get_unsubscribe_info to see which of them offer an \
                 unsubscribe link. Show me a table (sender, how many in the last 90 days, can unsubscribe). Unsubscribe from \
                 none until I name them. {ASK_FIRST}"
            )
        },
    },
    MailPrompt {
        name: "draft-replies",
        title: "Draft replies",
        description: "Drafts for the threads waiting on you. Nothing is sent.",
        arguments: &[MailPromptArgument {
            name: "count",
            description: "How many threads (default 3).",
            required: false,
        }],
        tools: &["get_actionable_threads", "create_reply_draft"],
        render: |args| {
            let count = arg(args, "count").trim();
            let count = if count.is_empty() { "3" } else { count };
            format!(
                "Take the {count} most urgent threads waiting on me (get_actionable_threads) and write a \
                 reply draft for each with create_reply_draft, in my voice and as short as the thread allows. Save them as \
                 drafts only and list them so I can review. {ASK_FIRST}"
            )
        },
    },
];

/// The prompts whose tools the profile lists, so no prompt tells the model to call a refused tool.
pub fn listed_prompts(toolset: Toolset) -> impl Iterator<Item = &'static MailPrompt> {
    MAIL_PROMPTS.iter().filter(move |prompt| {
        prompt
            .tools
            .iter()
            .all(|tool| is_tool_listed(toolset, tool))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definitions::TOOLS;

    fn all_args(prompt: &MailPrompt, value: &str) -> HashMap<String, String> {
        prompt
            .arguments
            .iter()
            .map(|a| (a.name.to_owned(), value.to_owned()))
            .collect()
    }

    fn word(text: &str, name: &str) -> bool {
        // \bname\b with ASCII word characters
        let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        text.match_indices(name).any(|(at, _)| {
            !text[..at].chars().next_back().is_some_and(is_word)
                && !text[at + name.len()..].chars().next().is_some_and(is_word)
        })
    }

    #[test]
    fn each_prompt_tools_list_covers_every_tool_its_text_names() {
        for prompt in MAIL_PROMPTS {
            let text = (prompt.render)(&all_args(prompt, "x"));
            let mut named: Vec<&str> = TOOLS
                .iter()
                .map(|t| t.name.as_ref())
                .filter(|name| word(&text, name))
                .collect();
            let mut tools = prompt.tools.to_vec();
            named.sort();
            tools.sort();
            assert_eq!(
                named, tools,
                "{}: tools list and text disagree",
                prompt.name
            );
            assert!(
                text.contains("without asking me first"),
                "{} does not ask first",
                prompt.name
            );
        }
    }

    #[test]
    fn a_narrower_profile_hides_prompts_naming_a_tool_it_does_not_list() {
        assert_eq!(listed_prompts(Toolset::Full).count(), MAIL_PROMPTS.len());
        assert!(
            listed_prompts(Toolset::Reader).count() < MAIL_PROMPTS.len(),
            "reader should hide at least one prompt"
        );
    }

    #[test]
    fn render_uses_arguments_and_defaults() {
        let find = |name: &str| {
            MAIL_PROMPTS
                .iter()
                .find(|p| p.name == name)
                .map(|p| p.render)
                .unwrap_or(|_| String::new())
        };
        let mut args = HashMap::new();
        assert!(find("draft-replies")(&args).starts_with("Take the 3 most urgent"));
        args.insert("count".to_owned(), " 5 ".to_owned());
        assert!(find("draft-replies")(&args).starts_with("Take the 5 most urgent"));
        args.insert("account".to_owned(), "a@b.c".to_owned());
        assert!(find("who-is-waiting-on-me")(&args).contains("reply in the account a@b.c, oldest"));
        args.insert("who".to_owned(), "anna@example.com".to_owned());
        assert!(find("prepare-for-meeting")(&args).contains("talk to anna@example.com."));
    }
}
