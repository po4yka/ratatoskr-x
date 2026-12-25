//! Typed failures of the bootstrap sequence and the process exit codes they map to.

/// Why the service failed to start.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BootstrapError {
    /// Configuration loading or validation refused to continue.
    #[error("configuration was rejected: {0}")]
    Config(#[from] x_core::error::ConfigError),
    /// Telemetry could not be installed.
    #[error("telemetry could not start: {0}")]
    Telemetry(#[from] x_telemetry::error::TelemetryError),
    /// The database pool or schema application failed.
    #[error("database could not start: {0}")]
    Persistence(#[from] x_persistence::error::PersistenceError),
    /// The outbox or an inbox could not be addressed.
    #[error("the bus tasks could not start")]
    Bus(#[source] sqlx::Error),
    /// The public-capture bearer token file could not be read.
    #[error("the public-capture bearer token could not be read")]
    BearerToken(#[source] std::io::Error),
    /// The public-capture bearer token file holds no token.
    #[error("the public-capture bearer token file is empty")]
    BearerTokenEmpty,
    /// The extra CA file named by `public_capture.extra_ca_file` could not be read.
    #[error("the public-capture extra CA file could not be read")]
    ExtraCa(#[source] std::io::Error),
    /// The public post resolver could not be built.
    #[error("the public post resolver could not start: {0}")]
    PublicCapture(String),
    /// The daily limit or a price does not allow one paid read of a captured post.
    #[error("paid reads of captured posts were rejected: {0}")]
    PaidReads(#[from] x_sync::PublicReaderError),
    /// The admin listener could not bind, or it failed.
    #[error("the admin listener failed")]
    Listener(#[source] std::io::Error),
    /// The admin listener still had an open request at the end of the shutdown window.
    #[error("the admin listener did not stop within the shutdown window")]
    ListenerOpen,
    /// A task still worked at the end of the shutdown window and was aborted.
    #[error("the service did not stop cleanly: {0}")]
    Drain(#[from] ratatoskr_service_runtime::DrainError),
}

impl BootstrapError {
    /// The process exit status this failure maps to: `EX_CONFIG` (78) for configuration rejection
    /// and an unusable credential, one for every other failing subsystem.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Config(_)
            | Self::BearerToken(_)
            | Self::BearerTokenEmpty
            | Self::ExtraCa(_)
            | Self::PaidReads(_) => 78,
            Self::Telemetry(_)
            | Self::Persistence(_)
            | Self::Bus(_)
            | Self::PublicCapture(_)
            | Self::Listener(_)
            | Self::ListenerOpen
            | Self::Drain(_) => 1,
        }
    }

    /// Operator-readable description without any secret values.
    #[must_use]
    pub fn report(&self) -> String {
        self.to_string()
    }
}
