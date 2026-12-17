use tracing::Subscriber;
use tracing_subscriber::{
    Layer,
    fmt::{MakeWriter, layer},
    registry::LookupSpan,
};

use crate::LogFormat;

pub(crate) fn fmt_layer<S, W>(format: LogFormat, writer: W) -> Box<dyn Layer<S> + Send + Sync>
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

    use serde_json::{Value, from_str, json};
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
        let mut record: Value = from_str(lines[0]).unwrap();
        let timestamp = record.as_object_mut().unwrap().remove("timestamp").unwrap();
        // The timestamp is the wall clock at the event, so only its type is fixed.
        assert!(timestamp.is_string(), "{output}");
        assert_eq!(
            record,
            json!({
                "level": "INFO",
                "target": module_path!(),
                "message": "forwarded",
                "bundle_id": "ipn:1.2",
                "peer": 7,
                "span": { "name": "dispatch", "cla": "tcp" },
            })
        );
    }

    #[test]
    fn multi_line_message_is_one_record() {
        let output = output(LogFormat::Json, || {
            info!(error = "first\n\"second\"", "line one\nline two");
        });

        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 1, "{output}");
        let mut record: Value = from_str(lines[0]).unwrap();
        record.as_object_mut().unwrap().remove("timestamp");
        assert_eq!(
            record,
            json!({
                "level": "INFO",
                "target": module_path!(),
                "message": "line one\nline two",
                "error": "first\n\"second\"",
            })
        );
    }

    #[test]
    fn pretty_record_is_text() {
        let output = output(LogFormat::Pretty, || {
            info!(bundle_id = "ipn:1.2", "forwarded");
        });

        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 1, "{output}");
        // The line opens with the wall-clock timestamp, which is not fixed.
        let (_timestamp, event) = lines[0].split_once(' ').unwrap();
        assert_eq!(
            event,
            format!(
                "\x1b[32m INFO\x1b[0m \x1b[2m{}\x1b[0m\x1b[2m:\x1b[0m forwarded \
                 \x1b[3mbundle_id\x1b[0m\x1b[2m=\x1b[0m\"ipn:1.2\"",
                module_path!()
            ),
            "{output}"
        );
    }
}
