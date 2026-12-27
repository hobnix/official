//! The calls to GitHub. In the trial: one unauthenticated request that shows that the static program can speak HTTPS.

use std::time::Duration;

/// Says how many requests are left for this address; it needs no login and does not count against the limit.
pub const RATE_LIMIT_URL: &str = "https://api.github.com/rate_limit";
/// GitHub refuses a request without a user agent. A fixed name: nothing about the server or its owner.
const USER_AGENT: &str = concat!("hobnix-agents/", env!("CARGO_PKG_VERSION"));
const TIMEOUT: Duration = Duration::from_secs(15);

/// The HTTP status of `url` (HTTPS only), or why there is no answer.
pub fn status_of(url: &str) -> Result<u16, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .https_only(true)
        .http_status_as_error(false)
        .user_agent(USER_AGENT)
        .build()
        .into();
    agent
        .get(url)
        .call()
        .map(|response| response.status().as_u16())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    /// Reaches the C code of the TLS library without a network (CONTRIBUTING.md: a crate with C code needs such a test): the client hello
    /// needs the random numbers and key exchange of aws-lc-rs. The local peer then answers with something that is no TLS.
    #[test]
    fn starts_a_tls_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
        let address = listener.local_addr().expect("its address");
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("a connection");
            let mut first = [0u8; 1];
            stream.read_exact(&mut first).expect("the first byte");
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            first[0]
        });
        assert!(status_of(&format!("https://{address}/")).is_err());
        assert_eq!(
            peer.join().expect("the peer"),
            0x16,
            "a TLS handshake record"
        );
    }
}
