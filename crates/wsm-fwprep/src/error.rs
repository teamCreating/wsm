use thiserror::Error;

#[derive(Debug, Error)]
pub enum FwprepError {
    #[error("Prepared directory verification cancelled")]
    VerificationCancelled,

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("ZIP archive error: {0}")]
    Zip(#[from] zip::result::ZipError),

    #[error("Plist error: {0}")]
    Plist(#[from] plist::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Invalid format in {context}: {message}")]
    InvalidFormat {
        context: &'static str,
        message: String,
    },

    #[error("Unsupported feature in {context}: {message}")]
    Unsupported {
        context: &'static str,
        message: String,
    },

    #[error("Checksum or authentication failure in {context}: {message}")]
    Integrity {
        context: &'static str,
        message: String,
    },

    #[error("Missing required asset: {0}")]
    NotFound(String),
}

pub type Result<T> = std::result::Result<T, FwprepError>;

impl FwprepError {
    pub fn invalid(context: &'static str, message: impl Into<String>) -> Self {
        Self::InvalidFormat {
            context,
            message: message.into(),
        }
    }

    pub fn unsupported(context: &'static str, message: impl Into<String>) -> Self {
        Self::Unsupported {
            context,
            message: message.into(),
        }
    }

    pub fn integrity(context: &'static str, message: impl Into<String>) -> Self {
        Self::Integrity {
            context,
            message: message.into(),
        }
    }
}
