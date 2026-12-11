//! Small shared helpers: Windows time conversion, NTSTATUS errors, file names.

use winfsp::FspError;

// Windows FILETIME epoch (1601-01-01) to Unix epoch, in seconds.
const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
const TICKS_PER_SEC: u64 = 10_000_000;

/// Convert Unix milliseconds to a Windows FILETIME (100 ns ticks since 1601).
pub fn unix_ms_to_filetime(ms: i64) -> u64 {
    if ms <= 0 {
        return 0;
    }
    ((ms as u64) / 1000 + EPOCH_DIFF_SECS) * TICKS_PER_SEC
}

/// Convert a Windows FILETIME to Unix milliseconds.
pub fn filetime_to_unix_ms(ft: u64) -> i64 {
    if ft == 0 {
        return 0;
    }
    let secs = ft / TICKS_PER_SEC;
    if secs <= EPOCH_DIFF_SECS {
        return 0;
    }
    ((secs - EPOCH_DIFF_SECS) * 1000) as i64
}

/// Current time as a Windows FILETIME.
pub fn now_filetime() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (now.as_secs() + EPOCH_DIFF_SECS) * TICKS_PER_SEC + (now.subsec_nanos() as u64 / 100)
}

/// Current time as Unix milliseconds.
pub fn now_unix_ms() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    now.as_millis() as i64
}

// --- NTSTATUS helpers -------------------------------------------------------

pub const STATUS_OBJECT_NAME_COLLISION: u32 = 0xC000_0035;
pub const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xC000_0034;
pub const STATUS_OBJECT_PATH_NOT_FOUND: u32 = 0xC000_003A;
pub const STATUS_OBJECT_PATH_SYNTAX_BAD: u32 = 0xC000_003B;
pub const STATUS_ACCESS_DENIED: u32 = 0xC000_0022;
pub const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
pub const STATUS_DIRECTORY_NOT_EMPTY: u32 = 0xC000_0101;
pub const STATUS_NOT_A_DIRECTORY: u32 = 0xC000_0103;
pub const STATUS_FILE_IS_A_DIRECTORY: u32 = 0xC000_00BA;
pub const STATUS_DISK_FULL: u32 = 0xC000_007F;
pub const STATUS_NOT_IMPLEMENTED: u32 = 0xC000_0002;
pub const STATUS_SHARING_VIOLATION: u32 = 0xC000_0043;
pub const STATUS_CANNOT_DELETE: u32 = 0xC000_0121;
pub const STATUS_NETWORK_UNAVAILABLE: u32 = 0xC000_023C;
pub const STATUS_UNEXPECTED_IO_ERROR: u32 = 0xC000_00E9;
pub const STATUS_END_OF_FILE: u32 = 0xC000_0011;

/// Build a WinFsp error from a raw NTSTATUS code.
pub fn nt(code: u32) -> FspError {
    FspError::NTSTATUS(code as i32)
}

/// Map an internal error to an NTSTATUS error, keeping the message in the log.
pub fn nt_from(err: &anyhow::Error) -> FspError {
    let text = format!("{err:#}");
    if text.contains("offline") {
        return nt(STATUS_NETWORK_UNAVAILABLE);
    }
    if text.contains("not found") || text.contains("404") {
        return nt(STATUS_OBJECT_NAME_NOT_FOUND);
    }
    if text.contains("denied") || text.contains("401") || text.contains("403") {
        return nt(STATUS_ACCESS_DENIED);
    }
    if text.contains("conflict") {
        return nt(STATUS_OBJECT_NAME_COLLISION);
    }
    tracing::warn!(error = %text, "filesystem operation failed");
    nt(STATUS_UNEXPECTED_IO_ERROR)
}

// --- File names -------------------------------------------------------------

const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validate a single path component. Returns the NTSTATUS code on failure.
pub fn validate_name(name: &str) -> Result<(), u32> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(STATUS_OBJECT_PATH_SYNTAX_BAD);
    }
    if name.chars().count() > 255 {
        return Err(STATUS_OBJECT_PATH_SYNTAX_BAD);
    }
    if name
        .chars()
        .any(|c| c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return Err(STATUS_OBJECT_PATH_SYNTAX_BAD);
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Err(STATUS_OBJECT_PATH_SYNTAX_BAD);
    }
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        return Err(STATUS_OBJECT_PATH_SYNTAX_BAD);
    }
    Ok(())
}

/// Split a WinFsp path (`\dir\file.txt`) into validated segments.
pub fn split_path(path: &str) -> Result<Vec<String>, u32> {
    let mut out = Vec::new();
    for part in path.split('\\') {
        if part.is_empty() {
            continue;
        }
        if part == "." || part == ".." {
            return Err(STATUS_OBJECT_PATH_SYNTAX_BAD);
        }
        out.push(part.to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_roundtrip() {
        let ms = 1_760_000_000_000;
        let ft = unix_ms_to_filetime(ms);
        assert_eq!(filetime_to_unix_ms(ft), ms);
    }

    #[test]
    fn rejects_bad_names() {
        assert!(validate_name("CON").is_err());
        assert!(validate_name("a:b").is_err());
        assert!(validate_name("normal.txt").is_ok());
    }

    #[test]
    fn rejects_traversal() {
        assert!(split_path("\\a\\..\\b").is_err());
        assert_eq!(split_path("\\a\\b").unwrap(), vec!["a", "b"]);
    }
}
