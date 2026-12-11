// Errors returned by the BPA server during startup.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Failed to read configuration")]
    ConfigRead(#[from] config::ConfigError),
}
