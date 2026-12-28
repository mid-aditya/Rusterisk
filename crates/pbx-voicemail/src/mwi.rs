//! RFC 3842 message-summary formatting for MWI NOTIFY bodies.

use crate::model::{Message, MwiSummary};

/// Build a summary from the mailbox id and its messages.
pub fn summarize(mailbox: &str, messages: &[Message]) -> MwiSummary {
    let new_messages = messages.iter().filter(|message| message.is_new()).count() as u32;
    let saved_messages = messages
        .iter()
        .filter(|message| message.is_saved_for_mwi())
        .count() as u32;
    MwiSummary {
        mailbox: mailbox.to_string(),
        new_messages,
        saved_messages,
        waiting: new_messages > 0,
    }
}

/// Format the `application/simple-message-summary` body per RFC 3842.
///
/// `Voice-Message` is `<new>/<saved> (<urgent-new>/<urgent-old>)`; urgent
/// counts are always zero because voicemail messages are not flagged urgent.
pub fn message_summary_body(summary: &MwiSummary) -> String {
    let waiting = if summary.waiting { "yes" } else { "no" };
    format!(
        "Messages-Waiting: {waiting}\r\nMessage-Account: <sip:{}@localhost>\r\nVoice-Message: {}/{} (0/0)\r\n",
        summary.mailbox, summary.new_messages, summary.saved_messages
    )
}

/// Case-insensitive check for the `message-summary` event package.
pub fn is_message_summary_event(event: &str) -> bool {
    event
        .split(';')
        .next()
        .map(|package| package.trim().eq_ignore_ascii_case("message-summary"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn message(heard: bool, saved: bool, deleted: bool) -> Message {
        Message {
            id: Uuid::new_v4(),
            mailbox: "1000".to_string(),
            caller: "alice".to_string(),
            caller_name: None,
            created_at: 1,
            duration_ms: 1000,
            size_bytes: 16044,
            heard,
            saved,
            deleted,
            transcript: None,
            email_sent: false,
            forwarded_from: None,
            reply_to: None,
        }
    }

    #[test]
    fn summary_counts_new_and_saved_and_ignores_deleted() {
        let messages = vec![
            message(false, false, false),
            message(false, false, false),
            message(false, true, false),
            message(true, false, false),
            message(false, false, true),
        ];
        let summary = summarize("1000", &messages);
        assert_eq!(summary.new_messages, 2);
        assert_eq!(summary.saved_messages, 2);
        assert!(summary.waiting);
        assert_eq!(summary.total(), 4);
    }

    #[test]
    fn summary_body_follows_rfc3842_shape() {
        let summary = MwiSummary {
            mailbox: "1000".to_string(),
            new_messages: 2,
            saved_messages: 1,
            waiting: true,
        };
        let body = message_summary_body(&summary);
        assert_eq!(
            body,
            "Messages-Waiting: yes\r\nMessage-Account: <sip:1000@localhost>\r\nVoice-Message: 2/1 (0/0)\r\n"
        );
        let empty = MwiSummary {
            mailbox: "1000".to_string(),
            new_messages: 0,
            saved_messages: 0,
            waiting: false,
        };
        assert!(message_summary_body(&empty).starts_with("Messages-Waiting: no\r\n"));
        assert!(is_message_summary_event("message-summary"));
        assert!(is_message_summary_event("Message-Summary;id=1"));
        assert!(!is_message_summary_event("presence"));
    }
}
