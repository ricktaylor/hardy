use serde::{Deserialize, Serialize};
use tracing::Subscriber;
use tracing_subscriber::{
    Layer,
    fmt::{MakeWriter, layer},
    registry::LookupSpan,
};

/// The layout of the events written to the console.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    /// Human-readable text with ANSI colours.
    #[default]
    Pretty,
    /// One JSON object per line, without ANSI colours, holding `timestamp`,
    /// `level`, `target`, `message`, the event's fields, and the current span.
    Json,
}

pub fn fmt_layer<S, W>(format: LogFormat, writer: W) -> Box<dyn Layer<S> + Send + Sync>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    match format {
        LogFormat::Pretty => layer().with_writer(writer).boxed(),
        LogFormat::Json => layer()
            .json()
            .with_current_span(true)
            .with_span_list(false)
            .flatten_event(true)
            .with_ansi(false)
            .with_writer(writer)
            .boxed(),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Result as IoResult, Write},
        sync::{Arc, Mutex},
    };

    use serde_json::{Value, from_str};
    use tracing::{info, info_span, subscriber::with_default};
    use tracing_subscriber::{fmt::MakeWriter, layer::SubscriberExt as _, registry};

    use super::*;

    #[derive(Clone, Default)]
    struct LogCapture(Arc<Mutex<Vec<u8>>>);

    impl Write for LogCapture {
        fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> IoResult<()> {
            Ok(())
        }
    }

    impl MakeWriter<'_> for LogCapture {
        type Writer = Self;

        fn make_writer(&self) -> Self {
            self.clone()
        }
    }

    fn output(format: LogFormat, emit: impl FnOnce()) -> String {
        let capture = LogCapture::default();
        with_default(registry().with(fmt_layer(format, capture.clone())), emit);
        String::from_utf8(capture.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn json_record_has_top_level_fields() {
        let output = output(LogFormat::Json, || {
            let _span = info_span!("dispatch", cla = "tcp").entered();
            info!(bundle_id = "ipn:1.2", peer = 7, "forwarded");
        });

        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 1, "{output}");
        assert!(!output.contains('\x1b'), "{output}");
        let record: Value = from_str(lines[0]).unwrap();
        assert!(record["timestamp"].is_string(), "{record}");
        assert_eq!(record["level"], "INFO");
        assert_eq!(record["target"], module_path!());
        assert_eq!(record["message"], "forwarded");
        assert_eq!(record["bundle_id"], "ipn:1.2");
        assert_eq!(record["peer"], 7);
        assert_eq!(record["span"]["name"], "dispatch");
        assert_eq!(record["span"]["cla"], "tcp");
        assert!(record.get("spans").is_none(), "{record}");
    }

    #[test]
    fn multi_line_message_is_one_record() {
        let output = output(LogFormat::Json, || {
            info!(error = "first\n\"second\"", "line one\nline two");
        });

        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 1, "{output}");
        let record: Value = from_str(lines[0]).unwrap();
        assert_eq!(record["message"], "line one\nline two");
        assert_eq!(record["error"], "first\n\"second\"");
    }

    #[test]
    fn pretty_record_is_text() {
        let output = output(LogFormat::Pretty, || {
            info!(bundle_id = "ipn:1.2", "forwarded");
        });

        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 1, "{output}");
        assert!(lines[0].contains("forwarded"), "{output}");
        assert!(from_str::<Value>(lines[0]).is_err(), "{output}");
    }
}
