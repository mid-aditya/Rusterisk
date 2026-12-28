//! Voicemail Pro: mailboxes, greetings, WAV message storage, operations,
//! message-waiting (MWI) summaries, STT transcription and SMTP delivery.

mod branding;
pub mod model;
pub mod mwi;
pub mod smtp;
pub mod store;
pub mod transcribe;

pub use branding::{BrandingConfig, EmailBranding};
pub use model::{Mailbox, Message, MwiSummary, VoicemailError};
pub use mwi::{is_message_summary_event, message_summary_body, summarize};
pub use smtp::{
    build_voicemail_email, send_email, send_voicemail_email, EmailMessage, EmailTemplate,
    SmtpConfig,
};
pub use store::{VoicemailEvent, VoicemailStore};
pub use transcribe::{transcribe_wav, SttSettings};
