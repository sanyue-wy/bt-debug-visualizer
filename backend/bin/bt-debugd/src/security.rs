//! R34 / V27 / AC-39: loopback-only binding, one-time token, Origin whitelist.

use errors::{ORIGIN_REJECTED, TOKEN_INVALID, ErrorDef, lookup};
use std::net::{IpAddr, SocketAddr};

/// 256 bits from the OS CSPRNG, hex encoded (≥128 bit required).
pub fn generate_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| format!("OS random source unavailable: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Compare secrets without early exit.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Refuse to bind anything but loopback. 0.0.0.0 and LAN addresses are rejected at startup.
pub fn validate_bind_addr(ip: IpAddr) -> Result<(), (&'static ErrorDef, String)> {
    if ip.is_loopback() {
        Ok(())
    } else {
        let def = lookup(errors::BIND_FAILED).expect("bind code exists");
        Err((def, format!("refusing to bind {ip}: only 127.0.0.1 is allowed (R34)")))
    }
}

/// Exact Origin whitelist for the bound port. Browsers always send Origin on WebSocket
/// handshakes; the CLI sends it explicitly so this check is never skipped.
pub fn origin_allowed(origin: Option<&str>, port: u16) -> bool {
    match origin {
        Some(o) => {
            let allowed = [format!("http://127.0.0.1:{port}"), format!("http://localhost:{port}")];
            allowed.iter().any(|a| a == o)
        }
        None => false,
    }
}

pub fn peer_is_loopback(addr: &SocketAddr) -> bool {
    addr.ip().is_loopback()
}

/// Full WS authorization: token + Origin (R34). Returns a structured code when rejected.
pub fn authorize_ws(token: Option<&str>, origin: Option<&str>, expected: &str, port: u16) -> Result<(), (u16, &'static str)> {
    let token_ok = matches!(token, Some(t) if constant_time_eq(t, expected));
    if !token_ok {
        return Err((TOKEN_INVALID, lookup(TOKEN_INVALID).unwrap().meaning));
    }
    if !origin_allowed(origin, port) {
        return Err((ORIGIN_REJECTED, lookup(ORIGIN_REJECTED).unwrap().meaning));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn token_is_long_random_hex() {
        let a = generate_token().unwrap();
        let b = generate_token().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert!(constant_time_eq(&a, &a));
        assert!(!constant_time_eq(&a, &b));
        assert!(!constant_time_eq(&a, &a[..63]));
    }

    #[test]
    fn only_loopback_may_bind() {
        assert!(validate_bind_addr(IpAddr::V4(Ipv4Addr::LOCALHOST)).is_ok());
        assert!(validate_bind_addr(IpAddr::V4(Ipv4Addr::UNSPECIFIED)).is_err());
        assert!(validate_bind_addr(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))).is_err());
        assert!(validate_bind_addr(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)).is_ok());
    }

    #[test]
    fn origin_whitelist_is_exact() {
        assert!(origin_allowed(Some("http://127.0.0.1:8765"), 8765));
        assert!(origin_allowed(Some("http://localhost:8765"), 8765));
        assert!(!origin_allowed(Some("http://127.0.0.1:9999"), 8765));
        assert!(!origin_allowed(Some("https://127.0.0.1:8765"), 8765));
        assert!(!origin_allowed(Some("http://evil.example"), 8765));
        assert!(!origin_allowed(None, 8765), "missing Origin must be rejected");
    }

    #[test]
    fn wrong_token_is_rejected_with_5001_and_wrong_origin_with_5002() {
        let token = "secret";
        assert!(authorize_ws(Some(token), Some("http://127.0.0.1:5000"), token, 5000).is_ok());
        assert_eq!(authorize_ws(Some("nope"), Some("http://127.0.0.1:5000"), token, 5000).unwrap_err().0, TOKEN_INVALID);
        assert_eq!(authorize_ws(Some(token), Some("http://evil"), token, 5000).unwrap_err().0, ORIGIN_REJECTED);
        assert_eq!(authorize_ws(None, Some("http://127.0.0.1:5000"), token, 5000).unwrap_err().0, TOKEN_INVALID);
    }
}