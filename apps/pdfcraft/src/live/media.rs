//! Copied from WordCraft fa7c9f402 apps/wordcraft/src/live/media.rs (D593).
//!
//! A live room's media (D520): `PUT` and `GET {origin}/api/docs/{doc}/live-media/{sha256}`, beside
//! the `base_url` DriveCraft's answer named (so on the launch's server), with the room pass as the
//! bearer: the browser page's `putMedia` and `getMedia` (`web/live-host.js`). Both block, so each
//! runs on a transfer thread of its own.

use std::sync::OnceLock;

use super::pipe::Secret;
use super::transfer::{self, TransferError};

/// The largest picture sent or taken, as the room keeps them.
pub const MAX_MEDIA_BYTES: usize = pdfcraft_live::media::MAX_MEDIA_BYTES;

/// Why a picture was not sent or fetched; never carries a body or a header value.
pub type MediaError = TransferError;

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(transfer::agent)
}

/// The picture's address, when `base_url` is a live base's and `sha256` is 64 lowercase hex digits.
pub fn media_url(base_url: &str, sha256: &str) -> Option<String> {
    let doc = base_url.strip_suffix("/live-base")?;
    let hex = sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    hex.then(|| format!("{doc}/live-media/{sha256}"))
}

/// Keeps a picture for the room. One over [`MAX_MEDIA_BYTES`] is refused before anything is sent.
pub fn put(base_url: &str, sha256: &str, mime: &str, bytes: &[u8], pass: &Secret) -> Result<(), MediaError> {
    if bytes.len() > MAX_MEDIA_BYTES {
        return Err(MediaError::TooLarge);
    }
    let url = media_url(base_url, sha256).ok_or(MediaError::Status(0))?;
    let mut response =
        agent().put(&url).header("Authorization", pass.bearer()).header("content-type", mime).send(bytes).map_err(|_| MediaError::Network)?;
    match response.status().as_u16() {
        200..=299 => Ok(()),
        _ => Err(transfer::refusal(&mut response)),
    }
}

/// A picture the room keeps, or `None` when it keeps none by that name.
pub fn get(base_url: &str, sha256: &str, pass: &Secret) -> Result<Option<Vec<u8>>, MediaError> {
    let url = media_url(base_url, sha256).ok_or(MediaError::Status(0))?;
    let mut response = agent().get(&url).header("Authorization", pass.bearer()).call().map_err(|_| MediaError::Network)?;
    match response.status().as_u16() {
        200 => transfer::read_limited(response.body_mut(), MAX_MEDIA_BYTES as u64).map(Some),
        404 => Ok(None),
        _ => Err(transfer::refusal(&mut response)),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::time::Duration;

    use super::super::pipe::Secret;
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const PASS: &str = "rp_MEDIAPASS";

    fn pass() -> Secret {
        Secret::new(PASS.to_string())
    }

    /// A loopback server answering one request with `status` and `body`; hands back the request.
    fn serve(status: &'static str, body: &'static [u8]) -> (String, std::thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/api/docs/d1/live-base", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut request = Vec::new();
            let mut buf = [0_u8; 4096];
            loop {
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                    let length = head.lines().find_map(|line| line.strip_prefix("content-length:")).map_or(0, |v| v.trim().parse().unwrap());
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "the request was cut off");
                request.extend_from_slice(&buf[..n]);
            }
            write!(stream, "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len()).unwrap();
            stream.write_all(body).unwrap();
            request
        });
        (base, server)
    }

    #[test]
    fn media_url_is_derived_from_base_url() {
        assert_eq!(
            media_url("https://s.example:8443/api/docs/d1/live-base", SHA),
            Some(format!("https://s.example:8443/api/docs/d1/live-media/{SHA}"))
        );
        assert_eq!(media_url("https://s.example/api/docs/d1/other", SHA), None);
        let upper = SHA.to_ascii_uppercase();
        for bad in ["", "../x", &SHA[1..], upper.as_str()] {
            assert_eq!(media_url("https://s.example/api/docs/d1/live-base", bad), None, "{bad}");
        }
    }

    #[test]
    fn media_put_sends_mime_and_bearer() {
        let (base, server) = serve("204 No Content", b"");
        assert_eq!(put(&base, SHA, "image/png", b"picture bytes", &pass()), Ok(()));
        let request = String::from_utf8(server.join().unwrap()).unwrap();
        assert!(request.starts_with(&format!("PUT /api/docs/d1/live-media/{SHA} HTTP/1.1\r\n")), "{request}");
        let lower = request.to_ascii_lowercase();
        assert!(lower.contains("\r\ncontent-type: image/png\r\n"), "{request}");
        assert!(request.contains(&format!("Bearer {PASS}\r\n")), "the pass is the bearer");
        assert!(request.ends_with("\r\n\r\npicture bytes"), "{request}");
    }

    #[test]
    fn media_get_404_is_none() {
        let (base, server) = serve("404 Not Found", b"{}");
        assert_eq!(get(&base, SHA, &pass()), Ok(None));
        let request = String::from_utf8(server.join().unwrap()).unwrap();
        assert!(request.starts_with(&format!("GET /api/docs/d1/live-media/{SHA} HTTP/1.1\r\n")), "{request}");
        assert!(request.contains(&format!("Bearer {PASS}\r\n")));

        let (base, server) = serve("200 OK", b"kept");
        assert_eq!(get(&base, SHA, &pass()), Ok(Some(b"kept".to_vec())));
        server.join().unwrap();
    }

    #[test]
    fn a_refused_picture_names_sync_off_or_the_status() {
        let (base, server) = serve("403 Forbidden", br#"{"error":"sync_off"}"#);
        assert_eq!(get(&base, SHA, &pass()), Err(MediaError::SyncOff));
        server.join().unwrap();
        let (base, server) = serve("507 Insufficient Storage", b"{}");
        assert_eq!(put(&base, SHA, "image/png", b"x", &pass()), Err(MediaError::Status(507)));
        server.join().unwrap();
    }

    #[test]
    fn media_over_32_mib_is_refused_before_sending() {
        assert_eq!(MAX_MEDIA_BYTES, 32 << 20);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}/api/docs/d1/live-base", listener.local_addr().unwrap());
        let bytes = vec![0_u8; MAX_MEDIA_BYTES + 1];
        assert_eq!(put(&base, SHA, "image/png", &bytes, &pass()), Err(MediaError::TooLarge));
        assert_eq!(listener.accept().err().map(|e| e.kind()), Some(std::io::ErrorKind::WouldBlock), "nothing was sent");
    }
}
