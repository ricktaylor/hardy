use core::{
    error::Error,
    fmt::{self, Display, Formatter},
};

use hardy_bpv7::ErrorReport;

#[derive(Debug)]
struct Layer {
    message: &'static str,
    source: Option<Box<Layer>>,
}

impl Display for Layer {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl Error for Layer {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.as_deref().map(|e| e as _)
    }
}

fn layer(message: &'static str, source: Option<Layer>) -> Layer {
    Layer {
        message,
        source: source.map(Box::new),
    }
}

#[test]
fn error_report_joins_each_cause_with_a_colon() {
    let error = layer(
        "cannot read the routes file",
        Some(layer("permission denied", None)),
    );

    assert_eq!(
        ErrorReport(&error).to_string(),
        "cannot read the routes file: permission denied"
    );
}

#[test]
fn error_report_skips_a_cause_its_message_repeats() {
    let error = layer(
        "h2 protocol error: error reading a body from connection",
        Some(layer(
            "error reading a body from connection",
            Some(layer("stream closed because of a broken pipe", None)),
        )),
    );

    assert_eq!(
        ErrorReport(&error).to_string(),
        "h2 protocol error: error reading a body from connection: stream closed because of a broken pipe"
    );
}

#[test]
fn error_report_of_an_error_without_a_source_is_its_message() {
    assert_eq!(ErrorReport(&layer("refused", None)).to_string(), "refused");
}
