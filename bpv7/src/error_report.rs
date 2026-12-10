use alloc::string::ToString;
use core::{
    error::Error,
    fmt::{self, Display, Formatter},
};

/// An error's message followed by each of its causes, joined by `: `.
///
/// A cause whose message the text already holds is skipped, since an error
/// that writes its source into its own message would otherwise print it
/// twice.
#[derive(Debug, Clone, Copy)]
pub struct ErrorReport<'a>(pub &'a (dyn Error + 'static));

impl Display for ErrorReport<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut text = self.0.to_string();
        let mut source = self.0.source();
        while let Some(cause) = source {
            let message = cause.to_string();
            if !text.contains(&message) {
                text.push_str(": ");
                text.push_str(&message);
            }
            source = cause.source();
        }
        f.write_str(&text)
    }
}
