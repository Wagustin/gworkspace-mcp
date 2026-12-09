use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    User(String),

    #[error("Google API error ({status}): {message}")]
    Api { status: u16, message: String },

    #[error("Authentication error: {0}")]
    Auth(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Not implemented: {0}")]
    NotImplemented(&'static str),
}

impl Error {
    pub fn code(&self) -> Option<u16> {
        match self {
            Self::Api { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub fn api_message(&self) -> &str {
        match self {
            Self::User(msg) | Self::Auth(msg) | Self::Api { message: msg, .. } => msg,
            Self::NotImplemented(name) => name,
            Self::Io(_) => "",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn error_code_and_display() {
        let user = Error::User("invalid input".to_string());
        assert_eq!(user.code(), None);
        assert_eq!(user.to_string(), "invalid input");
        assert_eq!(user.api_message(), "invalid input");

        let api = Error::Api {
            status: 404,
            message: "File not found".to_string(),
        };
        assert_eq!(api.code(), Some(404));
        assert_eq!(api.to_string(), "Google API error (404): File not found");
        assert_eq!(api.api_message(), "File not found");

        let auth = Error::Auth("refresh failed".to_string());
        assert_eq!(auth.code(), None);
        assert_eq!(auth.to_string(), "Authentication error: refresh failed");
        assert_eq!(auth.api_message(), "refresh failed");

        let io_err = Error::from(io::Error::new(io::ErrorKind::NotFound, "missing"));
        assert_eq!(io_err.code(), None);
        assert!(io_err.to_string().starts_with("I/O error:"));

        let ni = Error::NotImplemented("op");
        assert_eq!(ni.code(), None);
        assert_eq!(ni.to_string(), "Not implemented: op");
    }
}
