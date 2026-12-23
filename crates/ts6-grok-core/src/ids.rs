//! Cryptographic TeamSpeak identity helpers.
//!
//! Routing and isolation key off `ts_user_uid` / `ts_server_uid` only.
//! Nicknames are display metadata and never authenticate a caller.

/// Returns true when `uid` is a non-empty TeamSpeak unique identifier.
/// Nickname-shaped strings are not rejected here; the caller must pass
/// the UID from the protocol event, never a nickname field.
pub fn is_present_uid(uid: &str) -> bool {
    !uid.trim().is_empty()
}

/// Constant-time equality for UID strings of equal length. Length
/// mismatch returns false without comparing bytes.
pub fn uid_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    subtle::ConstantTimeEq::ct_eq(a.as_bytes(), b.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_uid_is_absent() {
        assert!(!is_present_uid(""));
        assert!(!is_present_uid("   "));
        assert!(is_present_uid("abc="));
    }

    #[test]
    fn uid_eq_is_exact() {
        assert!(uid_eq("uid-a=", "uid-a="));
        assert!(!uid_eq("uid-a=", "uid-b="));
        assert!(!uid_eq("short", "longer"));
    }
}
