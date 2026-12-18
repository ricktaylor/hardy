//! TLS mode of the connection to the database.

use serde::{Deserialize, Serialize};
use sqlx::postgres::PgSslMode;

/// Whether and how the connection to the database uses TLS, with the
/// values and meanings of libpq's `sslmode`.
///
/// `VerifyFull` is the setting for a production deployment: `Require`
/// encrypts the connection but does not verify the server's certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SslMode {
    /// Connects without TLS.
    Disable,
    /// Connects without TLS, as `Disable` does: `sqlx` does not implement
    /// libpq's fallback to TLS.
    Allow,
    /// Connects with TLS, and without it only if the server does not offer
    /// TLS.
    Prefer,
    /// Connects with TLS without verifying the server's certificate.
    Require,
    /// Connects with TLS and verifies that the server's certificate chains
    /// to a trusted CA.
    VerifyCa,
    /// Connects with TLS and verifies that the server's certificate chains
    /// to a trusted CA and names the host connected to.
    VerifyFull,
}

impl From<SslMode> for PgSslMode {
    fn from(mode: SslMode) -> Self {
        match mode {
            SslMode::Disable => Self::Disable,
            SslMode::Allow => Self::Allow,
            SslMode::Prefer => Self::Prefer,
            SslMode::Require => Self::Require,
            SslMode::VerifyCa => Self::VerifyCa,
            SslMode::VerifyFull => Self::VerifyFull,
        }
    }
}

#[cfg(test)]
mod tests {
    use sqlx::postgres::PgSslMode;

    use super::SslMode;

    #[test]
    fn maps_each_mode_to_the_sqlx_mode() {
        assert!(matches!(
            PgSslMode::from(SslMode::Disable),
            PgSslMode::Disable
        ));
        assert!(matches!(PgSslMode::from(SslMode::Allow), PgSslMode::Allow));
        assert!(matches!(
            PgSslMode::from(SslMode::Prefer),
            PgSslMode::Prefer
        ));
        assert!(matches!(
            PgSslMode::from(SslMode::Require),
            PgSslMode::Require
        ));
        assert!(matches!(
            PgSslMode::from(SslMode::VerifyCa),
            PgSslMode::VerifyCa
        ));
        assert!(matches!(
            PgSslMode::from(SslMode::VerifyFull),
            PgSslMode::VerifyFull
        ));
    }

    #[test]
    fn parses_the_libpq_names() {
        let parse = |text: &str| serde_json::from_str::<SslMode>(text).ok();
        assert_eq!(parse("\"disable\""), Some(SslMode::Disable));
        assert_eq!(parse("\"allow\""), Some(SslMode::Allow));
        assert_eq!(parse("\"prefer\""), Some(SslMode::Prefer));
        assert_eq!(parse("\"require\""), Some(SslMode::Require));
        assert_eq!(parse("\"verify-ca\""), Some(SslMode::VerifyCa));
        assert_eq!(parse("\"verify-full\""), Some(SslMode::VerifyFull));
        assert_eq!(parse("\"verify_full\""), None);
        assert_eq!(parse("\"VerifyFull\""), None);
    }
}
