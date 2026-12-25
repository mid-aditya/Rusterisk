//! Logging setup: text or structured JSON output via `tracing-subscriber`.

use anyhow::Result;
use tracing::Level;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Text,
    Json,
}

impl LogFormat {
    pub fn from_str(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "text" | "pretty" => Ok(LogFormat::Text),
            "json" => Ok(LogFormat::Json),
            other => Err(format!(
                "invalid log format `{other}` (expected `text` or `json`)"
            )),
        }
    }
}

pub fn parse_level(value: &str) -> Result<Level, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "info" => Ok(Level::INFO),
        "trace" => Ok(Level::TRACE),
        "debug" => Ok(Level::DEBUG),
        "warn" | "warning" => Ok(Level::WARN),
        "error" => Ok(Level::ERROR),
        other => Err(format!(
            "invalid log level `{other}` (expected trace, debug, info, warn or error)"
        )),
    }
}

pub fn init_logging(format: &str, level: &str) -> Result<()> {
    let format = LogFormat::from_str(format).map_err(anyhow::Error::msg)?;
    let level = parse_level(level).map_err(anyhow::Error::msg)?;
    match format {
        LogFormat::Text => tracing_subscriber::fmt().with_max_level(level).init(),
        LogFormat::Json => tracing_subscriber::fmt()
            .json()
            .with_max_level(level)
            .with_ansi(false)
            .init(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone)]
    struct BufferWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for BufferWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("buffer lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufferWriter {
        type Writer = BufferWriter;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn format_and_level_parse() {
        assert_eq!(LogFormat::from_str("text"), Ok(LogFormat::Text));
        assert_eq!(LogFormat::from_str("JSON"), Ok(LogFormat::Json));
        assert!(LogFormat::from_str("xml").is_err());
        assert_eq!(parse_level("DEBUG"), Ok(Level::DEBUG));
        assert_eq!(parse_level("warning"), Ok(Level::WARN));
        assert_eq!(parse_level(""), Ok(Level::INFO));
        assert!(parse_level("verbose").is_err());
    }

    #[test]
    fn json_subscriber_emits_structured_lines() {
        let writer = BufferWriter(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_ansi(false)
            .with_max_level(Level::INFO)
            .with_writer(writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(call_id = "call-1", peer = "127.0.0.1:5060", "call started");
        });
        let output = String::from_utf8(writer.0.lock().expect("buffer lock").clone())
            .expect("utf8 log output");
        let line = output
            .lines()
            .find(|line| !line.trim().is_empty())
            .expect("json log line");
        let value: serde_json::Value = serde_json::from_str(line).expect("structured JSON log");
        assert_eq!(value["level"], "INFO");
        assert_eq!(value["fields"]["message"], "call started");
        assert_eq!(value["fields"]["call_id"], "call-1");
        assert_eq!(value["fields"]["peer"], "127.0.0.1:5060");
    }
}
