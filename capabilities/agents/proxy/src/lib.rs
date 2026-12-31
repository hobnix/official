//! The only way out of a task VM (ADR 0055 V7): HTTPS `CONNECT` to a list of exact host names on port 443. It resolves the
//! names itself, refuses addresses that are not public, does not open TLS and logs host, source and bytes, never content.
//!
//! An allowed host can still carry data out: the list narrows where it goes (V8).

use std::io::{self, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs,
};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// The first list (V8). The project's binary cache is added in the settings.
pub const FIRST_HOSTS: [&str; 8] = [
    "api.anthropic.com",
    // signing in and renewing the sign-in (Claude Code, "Network access requirements")
    "platform.claude.com",
    "github.com",
    "codeload.github.com",
    "cache.nixos.org",
    "index.crates.io",
    "static.crates.io",
    "registry.npmjs.org",
];
const MAX_HEAD: usize = 8 * 1024;
const MAX_OPEN: usize = 256;
const HEAD_TIME: Duration = Duration::from_secs(20);
const CONNECT_TIME: Duration = Duration::from_secs(20);
/// A model answer can be quiet for minutes.
const IDLE_TIME: Duration = Duration::from_secs(600);

/// The host names of a file, one a line, `#` starts a comment; without a file the first list.
pub fn hosts(file: Option<&Path>) -> io::Result<Vec<String>> {
    let Some(file) = file else {
        return Ok(FIRST_HOSTS.map(str::to_string).to_vec());
    };
    let text = std::fs::read_to_string(file)?;
    let mut hosts = Vec::new();
    for line in text.lines() {
        let name = line
            .split('#')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        if !host_name(&name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("not a host name: {name}"),
            ));
        }
        hosts.push(name);
    }
    Ok(hosts)
}

/// Letters, digits and hyphens in labels, with a dot: never an address, a pattern or a single word.
fn host_name(name: &str) -> bool {
    let labels = name.split('.').count();
    name.len() <= 253
        && labels > 1
        && name.parse::<IpAddr>().is_err()
        && name.split('.').all(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
        && name.chars().any(|c| c.is_ascii_alphabetic())
}

fn public_v4(a: Ipv4Addr) -> bool {
    let [first, second, ..] = a.octets();
    !(a.is_private()
        || a.is_loopback()
        || a.is_link_local()
        || a.is_multicast()
        || a.is_broadcast()
        || a.is_documentation()
        || first == 0
        || first >= 240
        // shared address space: the tailnet
        || (first == 100 && (64..128).contains(&second))
        || (first == 198 && (18..20).contains(&second))
        || (first == 192 && second == 0))
}

fn public_v6(a: Ipv6Addr) -> bool {
    if let Some(v4) = a.to_ipv4_mapped() {
        return public_v4(v4);
    }
    let [first, second, ..] = a.segments();
    // only the global unicast range, without the ones that carry another address in them
    (first & 0xe000) == 0x2000
        && first != 0x2002
        && !(first == 0x2001 && (second == 0 || second == 0x0db8))
}

/// An address on the internet: not the server, the LAN, the tailnet or another instance.
pub fn public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(a) => public_v4(a),
        IpAddr::V6(a) => public_v6(a),
    }
}

/// What the proxy asks of the machine; a test gives its own.
pub struct Net {
    pub resolve: fn(&str) -> io::Result<Vec<SocketAddr>>,
    pub permitted: fn(IpAddr) -> bool,
}

impl Default for Net {
    fn default() -> Self {
        Self {
            resolve: |host| Ok((host, 443).to_socket_addrs()?.collect()),
            permitted: public,
        }
    }
}

/// The host of `CONNECT host:443 HTTP/1.1`; anything else is refused.
fn asked(head: &str) -> Option<String> {
    let mut words = head.lines().next()?.split(' ');
    let (method, target, version) = (words.next()?, words.next()?, words.next()?);
    let host = target.strip_suffix(":443")?.to_ascii_lowercase();
    (method == "CONNECT"
        && version.starts_with("HTTP/1.")
        && words.next().is_none()
        && host_name(&host))
    .then_some(host)
}

/// The request head, and what the client already sent after it.
fn head(client: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
    let mut data = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = data.split_off(end + 4);
            return Ok((String::from_utf8_lossy(&data).into_owned(), rest));
        }
        let n = client.read(&mut chunk)?;
        if n == 0 || data.len() + n > MAX_HEAD {
            return Err(io::ErrorKind::InvalidData.into());
        }
        data.extend_from_slice(chunk.get(..n).unwrap_or_default());
    }
}

fn pipe(mut from: TcpStream, mut to: TcpStream) -> u64 {
    let sent = io::copy(&mut from, &mut to).unwrap_or(0);
    let _ = to.shutdown(Shutdown::Write);
    sent
}

fn refuse(client: &mut TcpStream) {
    let _ = client
        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
}

/// One connection. The returned line is what is logged.
pub fn handle(mut client: TcpStream, hosts: &[String], net: &Net) -> io::Result<String> {
    let source = client.peer_addr()?.ip();
    client.set_read_timeout(Some(HEAD_TIME))?;
    let (head, early) = head(&mut client)?;
    let Some(host) = asked(&head) else {
        refuse(&mut client);
        return Ok(format!("refused from={source} reason=not-a-connect-to-443"));
    };
    if !hosts.contains(&host) {
        refuse(&mut client);
        return Ok(format!(
            "refused from={source} host={host} reason=not-listed"
        ));
    }
    // connected to the address that was checked: the name is not asked a second time
    let upstream = (net.resolve)(&host)?
        .into_iter()
        .filter(|a| (net.permitted)(a.ip()))
        .find_map(|a| TcpStream::connect_timeout(&a, CONNECT_TIME).ok());
    let Some(mut upstream) = upstream else {
        refuse(&mut client);
        return Ok(format!(
            "refused from={source} host={host} reason=no-public-address-answers"
        ));
    };
    client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
    upstream.write_all(&early)?;
    client.set_read_timeout(Some(IDLE_TIME))?;
    upstream.set_read_timeout(Some(IDLE_TIME))?;
    let (client_in, upstream_out) = (client.try_clone()?, upstream.try_clone()?);
    let up = std::thread::spawn(move || pipe(client_in, upstream_out));
    let down = pipe(upstream, client);
    let up = up.join().unwrap_or(0) + early.len() as u64;
    Ok(format!(
        "done from={source} host={host} up={up} down={down}"
    ))
}

/// Serves until the process ends.
pub fn serve(listen: &str, hosts: Vec<String>) -> io::Result<()> {
    let listener = TcpListener::bind(listen)?;
    let hosts = Arc::new(hosts);
    let open = Arc::new(AtomicUsize::new(0));
    for client in listener.incoming() {
        let Ok(client) = client else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if open.fetch_add(1, Ordering::SeqCst) >= MAX_OPEN {
            open.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let (hosts, open) = (Arc::clone(&hosts), Arc::clone(&open));
        std::thread::spawn(move || {
            if let Ok(line) = handle(client, &hosts, &Net::default()) {
                let _ = writeln!(io::stdout(), "{line}");
            }
            open.fetch_sub(1, Ordering::SeqCst);
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses() {
        for bad in [
            "10.1.2.3",
            "192.168.1.1",
            "172.16.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "100.100.1.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.0.8",
            "198.18.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "ff02::1",
            "::ffff:10.0.0.1",
            "64:ff9b::a00:1",
            "2002:a00:1::1",
            "2001:db8::1",
        ] {
            assert!(!public(bad.parse().expect("address")), "{bad}");
        }
        for good in [
            "140.82.112.4",
            "1.1.1.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert!(public(good.parse().expect("address")), "{good}");
        }
    }

    #[test]
    fn only_a_connect_to_443_of_a_name() {
        assert_eq!(
            asked("CONNECT GitHub.com:443 HTTP/1.1\r\n").as_deref(),
            Some("github.com")
        );
        for bad in [
            "GET http://github.com/ HTTP/1.1",
            "CONNECT github.com:22 HTTP/1.1",
            "CONNECT 10.0.0.1:443 HTTP/1.1",
            "CONNECT github.com.:443 HTTP/1.1",
            "CONNECT localhost:443 HTTP/1.1",
            "CONNECT github.com:443",
        ] {
            assert_eq!(asked(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_list_file_holds_names_only() {
        let file = std::env::temp_dir().join(format!("agents-proxy-{}", std::process::id()));
        std::fs::write(&file, "# mine\nExample.org\n\ncache.example.org # cache\n").expect("write");
        assert_eq!(
            hosts(Some(&file)).expect("read"),
            vec!["example.org", "cache.example.org"]
        );
        std::fs::write(&file, "*.example.org\n").expect("write");
        assert!(hosts(Some(&file)).is_err());
        let _ = std::fs::remove_file(&file);
    }

    /// A far side that answers "pong" to "ping", and one connection through the proxy to it.
    fn through(request: &str, net: Net) -> (String, String) {
        let far = TcpListener::bind("127.0.0.1:0").expect("port");
        FAR.with(|f| f.set(far.local_addr().expect("address").port()));
        let port = far.local_addr().expect("address").port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = far.accept() {
                let mut got = [0; 4];
                if s.read_exact(&mut got).is_ok() && &got == b"ping" {
                    let _ = s.write_all(b"pong");
                }
            }
        });
        let proxy = TcpListener::bind("127.0.0.1:0").expect("port");
        let mut client = TcpStream::connect(proxy.local_addr().expect("address")).expect("connect");
        let request = request.replace("PORT", &port.to_string());
        client.write_all(request.as_bytes()).expect("write");
        let (accepted, _) = proxy.accept().expect("accept");
        client.shutdown(Shutdown::Write).expect("half close");
        let line = handle(accepted, &["github.com".to_string()], &net).expect("handled");
        let mut answer = String::new();
        client.read_to_string(&mut answer).expect("read");
        (line, answer)
    }

    thread_local!(static FAR: std::cell::Cell<u16> = const { std::cell::Cell::new(0) });

    fn local() -> Net {
        Net {
            resolve: |_| {
                Ok(vec![SocketAddr::from((
                    [127, 0, 0, 1],
                    FAR.with(std::cell::Cell::get),
                ))])
            },
            permitted: |_| true,
        }
    }

    #[test]
    fn a_listed_host_is_relayed_with_what_was_sent_early() {
        let (line, answer) = through(
            "CONNECT github.com:443 HTTP/1.1\r\nHost: x\r\n\r\nping",
            local(),
        );
        assert!(
            answer.starts_with("HTTP/1.1 200") && answer.ends_with("pong"),
            "{answer}"
        );
        assert!(line.contains("host=github.com up=4 down=4"), "{line}");
    }

    #[test]
    fn an_unlisted_host_and_a_private_address_are_refused() {
        let (line, answer) = through("CONNECT example.org:443 HTTP/1.1\r\n\r\n", local());
        assert!(answer.starts_with("HTTP/1.1 403") && line.contains("not-listed"));
        // the name is listed and leads to this machine
        let net = Net {
            permitted: public,
            ..local()
        };
        let (line, answer) = through("CONNECT github.com:443 HTTP/1.1\r\n\r\n", net);
        assert!(answer.starts_with("HTTP/1.1 403") && line.contains("no-public-address"));
    }
}
