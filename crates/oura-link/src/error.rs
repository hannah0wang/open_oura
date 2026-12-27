//! Error and result types for the BLE link layer.
use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Error, Debug)]
pub enum Error {
    #[error("ble error: {0}")]
    Ble(String),
    #[error("no matching Oura ring found")]
    DeviceNotFound,
    #[error("timed out connecting to the ring (is it still linked to a phone? take it off/on the charger and retry)")]
    ConnectTimeout,
    /// A single BLE operation (a GATT write, a disconnect) got no answer in time:
    /// the link most likely dropped without the OS noticing.
    #[error("timed out after {seconds}s waiting for {operation} (BLE link lost?)")]
    Timeout {
        operation: &'static str,
        seconds: u64,
    },
    /// The link died partway through a response: a history batch ended without the
    /// ring's summary packet. Progress up to the last committed batch is kept, so a
    /// reconnect resumes rather than restarts.
    #[error("BLE link lost: {0}")]
    LinkLost(String),
    /// The ring refused the history request for the saved cursor (extended result
    /// code `0xff`). Ring 5 answers this way when the cursor is past its retained
    /// history, e.g. after the ring rebooted and its counter restarted lower. The
    /// text keeps the substring open_health matches on.
    #[error("extended history request failed with result code 0xff (the ring rejected the sync cursor)")]
    CursorRejected,
    #[error("characteristic not found: {0}")]
    CharacteristicNotFound(String),
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[cfg(feature = "ble")]
impl From<btleplug::Error> for Error {
    fn from(e: btleplug::Error) -> Self {
        Error::Ble(e.to_string())
    }
}

impl Error {
    /// Whether this error represents a connection or service discovery condition
    /// that is potentially retryable.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Error::ConnectTimeout | Error::Timeout { .. } | Error::CharacteristicNotFound(_)
        )
    }
}

impl Error {
    /// Whether a fresh connection is likely to succeed where this attempt failed:
    /// the ring was out of range, the link dropped, or an OS BLE call failed or
    /// stalled. Auth failures, protocol errors and I/O (storage) errors are not
    /// transient: retrying them repeats the same failure.
    pub fn is_transient(&self) -> bool {
        self.is_retryable()
            || matches!(self, Error::DeviceNotFound | Error::LinkLost(_) | Error::Ble(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_errors() {
        assert!(Error::ConnectTimeout.is_retryable());
        assert!(Error::CharacteristicNotFound("dummy".into()).is_retryable());
        assert!(Error::Timeout { operation: "a GATT write", seconds: 10 }.is_retryable());
        assert!(!Error::DeviceNotFound.is_retryable());
        assert!(!Error::Auth("bad key".into()).is_retryable());
    }

    #[test]
    fn transient_errors() {
        assert!(Error::DeviceNotFound.is_transient());
        assert!(Error::LinkLost("no summary".into()).is_transient());
        assert!(Error::Ble("not connected".into()).is_transient());
        assert!(Error::Timeout { operation: "a GATT write", seconds: 10 }.is_transient());
        assert!(!Error::Auth("bad key".into()).is_transient());
        assert!(!Error::Protocol("batch callback failed".into()).is_transient());
        assert!(!Error::Io(std::io::Error::other("disk full")).is_transient());
    }
}

