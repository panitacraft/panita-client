//! Network connectivity and API result notes for the session log.
//!
//! Call sites pass fixed service and route labels, never a URL, so serials, poll
//! secrets, tokens and query strings cannot reach the log. Only transitions of the
//! connectivity state are written, plus one line per API call.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

use crate::session_log::Level;

type Sink = Box<dyn Fn(Level, &str) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();
static STATE: AtomicU8 = AtomicU8::new(UNKNOWN);

const UNKNOWN: u8 = 0;
const ONLINE: u8 = 1;
const OFFLINE: u8 = 2;

/// Route network notes to the session log. Only the first call has an effect.
pub fn install(sink: impl Fn(Level, &str) + Send + Sync + 'static) {
    let _ = SINK.set(Box::new(sink));
}

/// Record one free-text diagnostic from the core. The caller guarantees the text is
/// fixed vocabulary plus identifiers; the sink redacts and bounds it again.
pub fn note(level: Level, text: &str) {
    emit(level, text);
}

fn emit(level: Level, text: &str) {
    if let Some(sink) = SINK.get() {
        sink(level, text);
    }
}

/// Fixed class of a failed request; never the error text, which may hold a URL.
pub fn transport_kind(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else if error.is_redirect() {
        "redirect"
    } else if error.is_body() || error.is_decode() {
        "body"
    } else {
        "request"
    }
}

/// Why a request failed, reduced to fixed vocabulary. `os` is the operating
/// system's own error number when the error chain holds one (a Windows firewall
/// block on connect is typically `10013`; an untrusted certificate is an HRESULT).
#[derive(Debug, PartialEq, Eq)]
pub struct Cause {
    pub class: &'static str,
    pub os: Option<i32>,
}

/// Classify a failed request from its error chain. The error text is only searched,
/// never written, because the outermost message carries the request URL.
pub fn transport_cause(error: &reqwest::Error) -> Cause {
    classify(std::iter::successors(
        Some(error as &(dyn std::error::Error + 'static)),
        |error| error.source(),
    ))
}

fn classify<'a>(chain: impl Iterator<Item = &'a (dyn std::error::Error + 'static)>) -> Cause {
    use std::io::ErrorKind;
    let (mut dns, mut certificate, mut tls) = (false, false, false);
    let (mut kind, mut os) = (None, None);
    // The first link is the request error whose text names the URL.
    for error in chain.skip(1) {
        let text = error.to_string().to_ascii_lowercase();
        dns |= text.contains("dns error") || text.contains("failed to lookup address");
        certificate |= text.contains("certificate");
        tls |= text.contains("tls") || text.contains("handshake");
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            os = os.or(io.raw_os_error());
            kind = kind.or(Some(io.kind()));
        }
    }
    let class = if certificate {
        "tls_certificate"
    } else if tls {
        "tls"
    } else if dns {
        "dns"
    } else {
        match kind {
            Some(ErrorKind::PermissionDenied) => "access_denied",
            Some(ErrorKind::ConnectionRefused) => "refused",
            Some(
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe,
            ) => "reset",
            Some(ErrorKind::TimedOut) => "timeout",
            Some(
                ErrorKind::NetworkUnreachable
                | ErrorKind::HostUnreachable
                | ErrorKind::NetworkDown
                | ErrorKind::AddrNotAvailable,
            ) => "unreachable",
            _ => "unknown",
        }
    };
    Cause { class, os }
}

/// Negative codes are Windows HRESULTs, which read better in hexadecimal.
fn os_label(code: i32) -> String {
    if code < 0 {
        format!("0x{:08x}", code as u32)
    } else {
        code.to_string()
    }
}

const LINES_PER_HOST: u32 = 5;
const TRACKED_HOSTS: usize = 32;
static NOISE: std::sync::Mutex<Vec<(String, u32)>> = std::sync::Mutex::new(Vec::new());

#[derive(Debug, PartialEq, Eq)]
enum Admission {
    Line,
    Notice,
    Skip,
}

/// A blocked host fails once per file and attempt; keep the first lines for each
/// host, then say once that the rest are not written.
fn admit(host: &str) -> Admission {
    let Ok(mut seen) = NOISE.lock() else {
        return Admission::Skip;
    };
    let index = match seen.iter().position(|(name, _)| name == host) {
        Some(index) => index,
        None if seen.len() < TRACKED_HOSTS => {
            seen.push((host.to_owned(), 0));
            seen.len() - 1
        }
        None => return Admission::Skip,
    };
    let count = &mut seen[index].1;
    *count = count.saturating_add(1);
    match *count {
        n if n <= LINES_PER_HOST => Admission::Line,
        n if n == LINES_PER_HOST + 1 => Admission::Notice,
        _ => Admission::Skip,
    }
}

/// The host of a request that already passed its module's allowlist, or `other`.
/// Hosts are public and carry no query, credentials or path.
fn host_label(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .filter(|host| {
            host.len() <= 64
                && host
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        })
        .unwrap_or_else(|| "other".to_owned())
}

fn download_line(url: &str, line: impl FnOnce(&str) -> String) {
    let host = host_label(url);
    match admit(&host) {
        Admission::Line => emit(Level::Warn, &line(&host)),
        Admission::Notice => emit(
            Level::Warn,
            &format!("download {host} further failures are not logged"),
        ),
        Admission::Skip => (),
    }
}

/// Record a download request that failed in transport. Downloads are not API calls
/// and do not change the connectivity state; they exist to show which host failed
/// and why when the API itself is reachable.
pub fn download_failed(url: &str, error: &reqwest::Error) {
    let cause = transport_cause(error);
    let kind = transport_kind(error);
    download_line(url, |host| {
        let os = cause
            .os
            .map(|code| format!(" os={}", os_label(code)))
            .unwrap_or_default();
        format!(
            "download {host} failed kind={kind} cause={}{os}",
            cause.class
        )
    });
}

/// Record a download answered with an unexpected status, such as a block page.
pub fn download_status(url: &str, status: u16) {
    download_line(url, |host| format!("download {host} status={status}"));
}

/// Record one finished request. `log_success` is false for frequent polls so only
/// their failures and connectivity changes appear.
pub fn api_result(
    service: &str,
    method: &str,
    route: &str,
    started: Instant,
    outcome: Result<u16, &reqwest::Error>,
    log_success: bool,
) {
    let millis = started.elapsed().as_millis();
    match outcome {
        Ok(status) => {
            connectivity(true, service, route, "");
            let level = if status >= 500 || status == 429 {
                Level::Warn
            } else {
                Level::Info
            };
            if log_success || status >= 400 {
                emit(
                    level,
                    &format!("api {service} {method} {route} status={status} elapsed_ms={millis}"),
                );
            }
        }
        Err(error) => {
            let kind = transport_kind(error);
            connectivity(false, service, route, kind);
            emit(
                Level::Warn,
                &format!("api {service} {method} {route} failed kind={kind} elapsed_ms={millis}"),
            );
        }
    }
}

/// An HTTP answer, of any status, proves connectivity; a transport failure
/// suggests none. Only a change of state is written.
fn connectivity(reachable: bool, service: &str, route: &str, kind: &str) {
    let next = if reachable { ONLINE } else { OFFLINE };
    let previous = STATE.swap(next, Ordering::Relaxed);
    if previous == next {
        return;
    }
    match (previous, reachable) {
        (OFFLINE, true) => emit(
            Level::Info,
            &format!("network restored service={service} route={route}"),
        ),
        (UNKNOWN, true) => emit(Level::Info, "network online"),
        (_, false) => emit(
            Level::Warn,
            &format!("network unreachable service={service} route={route} kind={kind}"),
        ),
        _ => (),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct Plain(&'static str);

    impl std::fmt::Display for Plain {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.0)
        }
    }

    impl std::error::Error for Plain {}

    fn cause_of(links: Vec<Box<dyn std::error::Error + 'static>>) -> Cause {
        classify(links.iter().map(|link| link.as_ref()))
    }

    fn request() -> Box<dyn std::error::Error + 'static> {
        // The outermost link names the URL; a path containing "tls" must not count.
        Box::new(Plain("error sending request for url (https://host/tls/x)"))
    }

    #[test]
    fn a_blocked_connect_is_access_denied_with_its_os_number() {
        let io = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "blocked");
        let cause = cause_of(vec![
            request(),
            Box::new(Plain("client error (Connect)")),
            Box::new(io),
        ]);
        assert_eq!(
            cause,
            Cause {
                class: "access_denied",
                os: None
            }
        );
        let raw = std::io::Error::from_raw_os_error(5);
        assert_eq!(cause_of(vec![request(), Box::new(raw)]).os, Some(5));
    }

    #[test]
    fn connection_failures_have_distinct_classes() {
        let class =
            |kind| cause_of(vec![request(), Box::new(std::io::Error::new(kind, "x"))]).class;
        use std::io::ErrorKind;
        assert_eq!(class(ErrorKind::ConnectionRefused), "refused");
        assert_eq!(class(ErrorKind::ConnectionReset), "reset");
        assert_eq!(class(ErrorKind::TimedOut), "timeout");
        assert_eq!(class(ErrorKind::HostUnreachable), "unreachable");
        assert_eq!(class(ErrorKind::Other), "unknown");
    }

    #[test]
    fn dns_and_tls_failures_are_recognized_from_the_chain() {
        let dns = cause_of(vec![
            request(),
            Box::new(Plain("dns error: failed to lookup address information")),
        ]);
        assert_eq!(dns.class, "dns");
        let certificate = cause_of(vec![
            request(),
            Box::new(Plain("invalid peer certificate: UnknownIssuer")),
        ]);
        assert_eq!(certificate.class, "tls_certificate");
        let closed = cause_of(vec![
            request(),
            Box::new(Plain(
                "peer closed connection without sending TLS close_notify",
            )),
        ]);
        assert_eq!(closed.class, "tls");
    }

    #[test]
    fn a_url_in_the_request_error_is_never_classified() {
        assert_eq!(cause_of(vec![request()]).class, "unknown");
    }

    #[test]
    fn negative_os_codes_are_written_as_hex() {
        assert_eq!(os_label(10013), "10013");
        assert_eq!(os_label(-2146893019), "0x80090325");
    }

    #[test]
    fn host_labels_keep_only_plain_hosts() {
        assert_eq!(
            host_label("https://Piston-Data.Mojang.com/v1/x?token=secret"),
            "piston-data.mojang.com"
        );
        assert_eq!(host_label("not a url"), "other");
        assert_eq!(host_label("https://[::1]/x"), "other");
    }

    #[test]
    fn each_host_logs_a_few_lines_then_one_notice() {
        let host = "admit-test.example";
        for _ in 0..LINES_PER_HOST {
            assert_eq!(admit(host), Admission::Line);
        }
        assert_eq!(admit(host), Admission::Notice);
        assert_eq!(admit(host), Admission::Skip);
        assert_eq!(admit("other-admit-test.example"), Admission::Line);
    }

    #[test]
    fn only_connectivity_changes_are_written() {
        // The state is process-wide, so assert transitions within one test.
        static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
        STATE.store(UNKNOWN, Ordering::Relaxed);
        install(|_, text| {
            if let Ok(mut lines) = LINES.lock() {
                lines.push(text.to_owned());
            }
        });
        connectivity(true, "svc", "/a", "");
        connectivity(true, "svc", "/a", "");
        connectivity(false, "svc", "/a", "connect");
        connectivity(false, "svc", "/b", "timeout");
        connectivity(true, "svc", "/a", "");
        let lines = LINES.lock().map(|lines| lines.clone()).unwrap_or_default();
        // The sink is shared with other tests only if they installed first; accept either.
        if lines.is_empty() {
            return;
        }
        assert_eq!(
            lines,
            [
                "network online",
                "network unreachable service=svc route=/a kind=connect",
                "network restored service=svc route=/a",
            ]
        );
    }
}
