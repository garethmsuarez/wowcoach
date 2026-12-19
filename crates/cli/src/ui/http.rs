//! A minimal HTTP/1.1 server for the local UI: one request per connection
//! (`Connection: close`), bodies by `Content-Length` only. It only ever
//! listens on 127.0.0.1, and `serve` refuses requests whose `Host` isn't this
//! server (DNS rebinding) and POSTs that aren't JSON (cross-site form posts).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

/// Largest request body accepted (the UI only posts small JSON).
const MAX_BODY: usize = 1 << 20;
const MAX_HEADER_LINES: usize = 100;

#[derive(Debug, Default)]
pub struct Request {
    pub method: String,
    /// The path without the query string, percent-decoded.
    pub path: String,
    pub query: Vec<(String, String)>,
    /// Header names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn query(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl Response {
    pub fn html(body: impl Into<String>) -> Response {
        Response {
            status: 200,
            content_type: "text/html; charset=utf-8",
            body: body.into().into_bytes(),
        }
    }

    pub fn json(v: &serde_json::Value) -> Response {
        Response {
            status: 200,
            content_type: "application/json",
            body: v.to_string().into_bytes(),
        }
    }

    /// An error as JSON: `{"error": "..."}`.
    pub fn error(status: u16, msg: impl Into<String>) -> Response {
        Response {
            status,
            ..Response::json(&serde_json::json!({ "error": msg.into() }))
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        _ => "Internal Server Error",
    }
}

/// Decode `%XX` and (in queries) `+`. A malformed escape is kept as is.
pub fn percent_decode(s: &str, plus_is_space: bool) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let digit = |j: usize| b.get(j).and_then(|&c| hex(c));
                match (digit(i + 1), digit(i + 2)) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                        continue;
                    }
                    _ => out.push(b'%'),
                }
            }
            b'+' if plus_is_space => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Read one request. `Err` with a status for requests to refuse.
pub fn read_request<R: BufRead>(r: &mut R) -> Result<Request, u16> {
    let mut line = String::new();
    r.read_line(&mut line).map_err(|_| 400u16)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Err(400);
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut req = Request {
        method: method.to_string(),
        path: percent_decode(path, false),
        query: query
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (percent_decode(k, true), percent_decode(v, true))
            })
            .collect(),
        ..Request::default()
    };
    for _ in 0..MAX_HEADER_LINES {
        line.clear();
        r.read_line(&mut line).map_err(|_| 400u16)?;
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            req.headers
                .push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let len: usize = req
        .header("content-length")
        .map(|v| v.parse().map_err(|_| 400u16))
        .transpose()?
        .unwrap_or(0);
    if len > MAX_BODY {
        return Err(413);
    }
    req.body = vec![0; len];
    r.read_exact(&mut req.body).map_err(|_| 400u16)?;
    Ok(req)
}

/// Refuse requests not meant for this server: a foreign `Host` (a web page
/// that rebinds its domain to 127.0.0.1) or a POST that isn't JSON (a
/// cross-site form post, which browsers send without asking).
pub fn guard(req: &Request, port: u16) -> Result<(), u16> {
    let host = req.header("host").unwrap_or("");
    if host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}") {
        return Err(403);
    }
    if req.method == "POST"
        && !req
            .header("content-type")
            .is_some_and(|c| c.starts_with("application/json"))
    {
        return Err(415);
    }
    Ok(())
}

pub fn write_response<W: Write>(w: &mut W, resp: &Response) -> std::io::Result<()> {
    write!(
        w,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        resp.status,
        reason(resp.status),
        resp.content_type,
        resp.body.len()
    )?;
    w.write_all(&resp.body)?;
    w.flush()
}

fn handle_conn<F: Fn(&Request) -> Response>(stream: TcpStream, port: u16, handler: &F) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut w = match stream.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    let mut r = BufReader::new(stream);
    let resp = match read_request(&mut r).and_then(|req| guard(&req, port).map(|_| req)) {
        Ok(req) => handler(&req),
        Err(status) => Response::error(status, reason(status)),
    };
    let _ = write_response(&mut w, &resp);
}

/// Accept connections forever, each on its own thread.
pub fn serve<F>(listener: TcpListener, handler: F) -> std::io::Result<()>
where
    F: Fn(&Request) -> Response + Send + Sync + 'static,
{
    let port = listener.local_addr()?.port();
    let handler = Arc::new(handler);
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let h = Arc::clone(&handler);
        std::thread::spawn(move || handle_conn(stream, port, &*h));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(raw: &str) -> Result<Request, u16> {
        read_request(&mut raw.as_bytes())
    }

    #[test]
    fn parses_a_post() {
        let r = req("POST /api/x%20y?path=%2Fhome%2Fa+b&z HTTP/1.1\r\nHost: 127.0.0.1:9\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}").unwrap();
        assert_eq!((r.method.as_str(), r.path.as_str()), ("POST", "/api/x y"));
        assert_eq!(r.query("path"), Some("/home/a b"));
        assert_eq!(r.query("z"), Some(""));
        assert_eq!(r.body, b"{}");
        assert_eq!(guard(&r, 9), Ok(()));
    }

    #[test]
    fn guards() {
        let get = |host: &str| req(&format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n")).unwrap();
        assert_eq!(guard(&get("localhost:9"), 9), Ok(()));
        assert_eq!(guard(&get("evil.example:9"), 9), Err(403));
        assert_eq!(guard(&get("127.0.0.1:10"), 9), Err(403));
        let form = req(
            "POST /api/analyze HTTP/1.1\r\nHost: 127.0.0.1:9\r\nContent-Type: text/plain\r\n\r\n",
        )
        .unwrap();
        assert_eq!(guard(&form, 9), Err(415));
    }

    #[test]
    fn refuses_huge_bodies() {
        assert_eq!(
            req("POST / HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n").err(),
            Some(413)
        );
    }

    #[test]
    fn decodes() {
        assert_eq!(percent_decode("a%2Fb%zz%4", false), "a/b%zz%4");
        assert_eq!(percent_decode("a+b", true), "a b");
        assert_eq!(percent_decode("a+b", false), "a+b");
    }
}
