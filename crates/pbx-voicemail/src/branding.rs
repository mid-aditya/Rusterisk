use std::fs::File;
use std::io::Read;
use std::net::IpAddr;
use std::path::PathBuf;

use lettre::message::dkim::{
    DkimCanonicalization, DkimCanonicalizationType, DkimConfig, DkimSigningAlgorithm,
    DkimSigningKey,
};
use lettre::message::header::{ContentTransferEncoding, ContentType, HeaderName};
use lettre::message::{Attachment, Body, Mailbox, MultiPart, SinglePart};
use lettre::{Address, Message};
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::traits::PublicKeyParts;
use rsa::PrivateKey;
use serde::Deserialize;
use uuid::Uuid;

use crate::{EmailMessage, VoicemailError};

const MAX_KEY_BYTES: u64 = 32 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrandingConfig {
    pub from_name: String,
    pub reply_to: Option<String>,
    pub envelope_from: Option<String>,
    pub dkim_selector: String,
    pub dkim_key_path: PathBuf,
}

pub struct EmailBranding {
    from: Mailbox,
    reply_to: Option<Mailbox>,
    envelope_from: Address,
    signing: DkimConfig,
}

impl EmailBranding {
    pub fn load(
        config: &BrandingConfig,
        smtp_host: &str,
        from: &str,
    ) -> Result<Self, VoicemailError> {
        if !smtp_host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
            return Err(error(
                "branded voicemail requires a trusted loopback SMTP relay",
            ));
        }
        let name = config.from_name.trim();
        if name.is_empty() || name.len() > 120 || config.from_name.chars().any(char::is_control) {
            return Err(error("invalid voicemail brand display name"));
        }
        let from = parse_address(from)?;
        let domain = from.domain().to_ascii_lowercase();
        if !domain.contains('.')
            || !domain.split('.').all(dns_label)
            || domain.parse::<IpAddr>().is_ok()
        {
            return Err(error("voicemail From must use a DNS domain for DKIM"));
        }
        let envelope_from = config
            .envelope_from
            .as_deref()
            .map(parse_address)
            .transpose()?
            .unwrap_or_else(|| from.clone());
        if !envelope_from.domain().eq_ignore_ascii_case(&domain) {
            return Err(error(
                "voicemail envelope_from must use the same domain as smtp_from for SPF alignment",
            ));
        }
        let reply_to = config
            .reply_to
            .as_deref()
            .map(parse_address)
            .transpose()?
            .map(|addr| Mailbox::new(None, addr));
        if !dns_label(&config.dkim_selector) {
            return Err(error("invalid voicemail DKIM selector"));
        }
        let file = File::open(&config.dkim_key_path)
            .map_err(|_| error("could not open voicemail DKIM key file"))?;
        if !file.metadata().is_ok_and(|meta| meta.is_file()) {
            return Err(error("voicemail DKIM key must be a regular file"));
        }
        let mut pem = String::new();
        file.take(MAX_KEY_BYTES + 1)
            .read_to_string(&mut pem)
            .map_err(|_| error("could not read voicemail DKIM key file"))?;
        if pem.len() as u64 > MAX_KEY_BYTES {
            return Err(error("voicemail DKIM key file is too large"));
        }
        let key = PrivateKey::from_pkcs1_pem(pem.trim()).map_err(|_| {
            error("voicemail DKIM key must be a PKCS#1 RSA private key in PEM format")
        })?;
        if !(2048..=4096).contains(&key.n().bit_width()) {
            return Err(error("voicemail DKIM RSA key must be 2048 to 4096 bits"));
        }
        let signing_key = DkimSigningKey::new(pem.trim(), DkimSigningAlgorithm::Rsa)
            .map_err(|_| error("could not load voicemail DKIM signing key"))?;
        let mut headers = vec![
            "From",
            "To",
            "Subject",
            "Date",
            "Message-ID",
            "MIME-Version",
            "Content-Type",
        ];
        if reply_to.is_some() {
            headers.push("Reply-To");
        }
        let signing = DkimConfig::new(
            config.dkim_selector.clone(),
            domain,
            signing_key,
            headers
                .into_iter()
                .map(HeaderName::new_from_ascii_str)
                .collect(),
            DkimCanonicalization {
                header: DkimCanonicalizationType::Relaxed,
                body: DkimCanonicalizationType::Relaxed,
            },
        );
        Ok(Self {
            from: Mailbox::new(Some(name.to_owned()), from),
            reply_to,
            envelope_from,
            signing,
        })
    }

    pub(crate) fn render(
        &self,
        recipients: &[String],
        subject: String,
        body: String,
        id: Uuid,
        wav: &[u8],
    ) -> Result<EmailMessage, VoicemailError> {
        let mut builder = Message::builder()
            .from(self.from.clone())
            .subject(&subject)
            .message_id(Some(format!(
                "<voicemail.{id}@{}>",
                self.envelope_from.domain()
            )));
        if let Some(reply_to) = &self.reply_to {
            builder = builder.reply_to(reply_to.clone());
        }
        let mut to = Vec::with_capacity(recipients.len());
        for recipient in recipients {
            let address = parse_address(recipient)?;
            to.push(address.to_string());
            builder = builder.to(Mailbox::new(None, address));
        }
        let wav_type = ContentType::parse("audio/wav")
            .map_err(|_| error("invalid voicemail attachment media type"))?;
        let wav = Body::new_with_encoding(wav.to_vec(), ContentTransferEncoding::Base64)
            .map_err(|_| error("could not encode voicemail attachment"))?;
        let mut message = builder
            .multipart(
                MultiPart::mixed()
                    .singlepart(
                        SinglePart::builder()
                            .header(ContentType::TEXT_PLAIN)
                            .header(ContentTransferEncoding::Base64)
                            .body(body),
                    )
                    .singlepart(Attachment::new(format!("voicemail-{id}.wav")).body(wav, wav_type)),
            )
            .map_err(|_| error("could not build branded voicemail message"))?;
        message.sign(&self.signing);
        let raw = message.formatted();
        let end = raw
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .ok_or_else(|| error("could not format signed voicemail message"))?;
        if !raw[..end].split(|&byte| byte == b'\n').any(|line| {
            line.get(..15)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"DKIM-Signature:"))
        }) {
            return Err(error("voicemail DKIM signature was not generated"));
        }
        Ok(EmailMessage {
            from: self.envelope_from.to_string(),
            to,
            subject,
            raw,
        })
    }
}

fn error(message: &str) -> VoicemailError {
    VoicemailError::Smtp(message.into())
}

fn parse_address(value: &str) -> Result<Address, VoicemailError> {
    let value = value.trim();
    if value.is_empty()
        || !value.is_ascii()
        || value
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || matches!(b, b'<' | b'>'))
    {
        return Err(error("invalid branded voicemail email address"));
    }
    value
        .parse()
        .map_err(|_| error("invalid branded voicemail email address"))
}

fn dns_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
mod tests {
    use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};

    use super::*;

    fn config(path: PathBuf) -> BrandingConfig {
        BrandingConfig {
            from_name: "Example Support".into(),
            reply_to: Some("help@example.test".into()),
            envelope_from: Some("bounces@example.test".into()),
            dkim_selector: "voicemail".into(),
            dkim_key_path: path,
        }
    }

    #[test]
    fn signs_complete_branded_mime_and_uses_aligned_envelope() {
        let path = std::env::temp_dir().join(format!("rusterisk-dkim-{}.pem", Uuid::new_v4()));
        let key = PrivateKey::new(&mut getrandom::SysRng, 2048).unwrap();
        let pem = key.to_pkcs1_pem(LineEnding::LF).unwrap();
        std::fs::write(&path, pem.as_bytes()).unwrap();
        let branding = EmailBranding::load(&config(path.clone()), "127.0.0.1", "vm@example.test");
        std::fs::remove_file(path).unwrap();
        let email = branding
            .unwrap()
            .render(
                &["owner@example.test".into()],
                "New voicemail".into(),
                "first line\n.second line".into(),
                Uuid::new_v4(),
                b"RIFF-test",
            )
            .unwrap();
        assert_eq!(email.from, "bounces@example.test");
        let text = String::from_utf8(email.raw).unwrap();
        let (headers, body) = text.split_once("\r\n\r\n").unwrap();
        assert!(headers.contains("Example Support"));
        assert!(headers.contains("<vm@example.test>"));
        assert!(headers.contains("help@example.test"));
        assert!(headers.contains("DKIM-Signature:"));
        assert!(headers.contains("a=rsa-sha256"));
        assert!(headers.contains("d=example.test"));
        assert!(headers.contains("s=voicemail"));
        assert!(body.contains("Content-Type: audio/wav"));
        assert!(body.contains("UklGRi10ZXN0"));
        assert!(!text.replace("\r\n", "").contains(['\r', '\n']));
    }

    #[test]
    fn rejects_remote_relay_misaligned_sender_and_missing_key() {
        let mut settings =
            config(std::env::temp_dir().join(format!("absent-{}.pem", Uuid::new_v4())));
        assert!(
            EmailBranding::load(&settings, "smtp.example.test", "vm@example.test")
                .unwrap_err_text()
                .contains("loopback")
        );
        settings.envelope_from = Some("bounce@different.test".into());
        assert!(
            EmailBranding::load(&settings, "127.0.0.1", "vm@example.test")
                .unwrap_err_text()
                .contains("same domain")
        );
        settings.envelope_from = None;
        assert!(
            EmailBranding::load(&settings, "127.0.0.1", "vm@example.test")
                .unwrap_err_text()
                .contains("open")
        );
    }

    trait ErrText {
        fn unwrap_err_text(self) -> String;
    }
    impl ErrText for Result<EmailBranding, VoicemailError> {
        fn unwrap_err_text(self) -> String {
            self.err().expect("branding must fail closed").to_string()
        }
    }
}
