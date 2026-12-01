//! The mock provider: chat completions by session, 404 for anything else.

use serde_json::{json, Value};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MODEL: &str = "mock";
pub(super) const REPLY: &str = "ok";

/// Requests the mock provider has seen.
#[derive(Default)]
pub(super) struct Requests {
    /// Chat requests by session index.
    pub(super) chats: Vec<u64>,
    pub(super) other: u64,
    /// Chat requests awaiting their reply, by session index.
    pub(super) in_flight: Vec<u64>,
    pub(super) peak_in_flight: u64,
}

impl Requests {
    /// No requests yet from `sessions` sessions.
    pub(super) fn new(sessions: usize) -> Self {
        Self {
            chats: vec![0; sessions],
            in_flight: vec![0; sessions],
            ..Self::default()
        }
    }

    /// The sessions with a chat request awaiting its reply, by index.
    pub(super) fn busy(&self) -> impl Iterator<Item = usize> + '_ {
        self.in_flight
            .iter()
            .enumerate()
            .filter(|&(_, &count)| count > 0)
            .map(|(index, _)| index)
    }
}

pub(super) struct Mock {
    pub(super) delay: Duration,
    pub(super) requests: Mutex<Requests>,
}

impl Mock {
    pub(super) fn requests(&self) -> MutexGuard<'_, Requests> {
        self.requests.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(super) async fn serve(listener: TcpListener, mock: Arc<Mock>) {
    while let Ok((stream, _)) = listener.accept().await {
        tokio::spawn(answer(stream, mock.clone()));
    }
}

async fn answer(mut stream: TcpStream, mock: Arc<Mock>) -> io::Result<()> {
    let (head, body) = read_request(&mut stream).await?;
    let session = chat_session(&head, mock.requests().chats.len());
    let Some(session) = session else {
        mock.requests().other += 1;
        return stream
            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
    };
    {
        let mut guard = mock.requests();
        let requests = &mut *guard;
        requests.chats[session] += 1;
        requests.in_flight[session] += 1;
        let total = requests.in_flight.iter().sum();
        requests.peak_in_flight = requests.peak_in_flight.max(total);
    }
    tokio::time::sleep(mock.delay).await;
    mock.requests().in_flight[session] -= 1;
    let (kind, text) = reply(&body);
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    );
    stream.write_all(response.as_bytes()).await
}

/// The session index of a `POST /s<index>/.../chat/completions`; none for any other request.
pub(super) fn chat_session(head: &str, sessions: usize) -> Option<usize> {
    let mut request_line = head.split_whitespace();
    let (method, target) = (request_line.next()?, request_line.next()?);
    let path = target.split('?').next()?;
    let index: usize = path.strip_prefix("/s")?.split_once('/')?.0.parse().ok()?;
    (method == "POST" && path.ends_with("/chat/completions") && index < sessions).then_some(index)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Reads more of the request into `buffer`; the stream ending first is an error.
async fn fill(input: &mut (impl AsyncRead + Unpin), buffer: &mut Vec<u8>) -> io::Result<()> {
    let mut chunk = [0; 8192];
    let read = input.read(&mut chunk).await?;
    if read == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    buffer.extend_from_slice(&chunk[..read]);
    Ok(())
}

/// Where the line starting at `at` ends, reading more as needed.
async fn line_end(
    input: &mut (impl AsyncRead + Unpin),
    buffer: &mut Vec<u8>,
    at: usize,
) -> io::Result<usize> {
    loop {
        if let Some(end) = buffer.get(at..).and_then(|rest| find(rest, b"\r\n")) {
            return Ok(at + end);
        }
        fill(input, buffer).await?;
    }
}

/// The request head and its body, read as far as `content-length` says or decoded from
/// `transfer-encoding: chunked`, trailers included, so nothing is left unread.
pub(super) async fn read_request(
    mut input: impl AsyncRead + Unpin,
) -> io::Result<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let end = loop {
        if let Some(end) = find(&buffer, b"\r\n\r\n") {
            break end;
        }
        fill(&mut input, &mut buffer).await?;
    };
    let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
    let mut rest = buffer.split_off(end + 4);
    let chunked = header(&head, "transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    if !chunked {
        let length = header(&head, "content-length")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        while rest.len() < length {
            fill(&mut input, &mut rest).await?;
        }
        rest.truncate(length);
        return Ok((head, rest));
    }
    let bad_size = || io::Error::new(io::ErrorKind::InvalidData, "bad chunk size");
    let (mut body, mut at) = (Vec::new(), 0);
    loop {
        let end = line_end(&mut input, &mut rest, at).await?;
        let size = std::str::from_utf8(&rest[at..end])
            .ok()
            .and_then(|line| usize::from_str_radix(line.split(';').next()?.trim(), 16).ok())
            .ok_or_else(bad_size)?;
        at = end + 2;
        if size == 0 {
            break;
        }
        let next = at
            .checked_add(size)
            .and_then(|end| end.checked_add(2))
            .ok_or_else(bad_size)?;
        while rest.len() < next {
            fill(&mut input, &mut rest).await?;
        }
        body.extend_from_slice(&rest[at..at + size]);
        at = next;
    }
    // Trailer lines, then the empty line that ends the request.
    loop {
        let end = line_end(&mut input, &mut rest, at).await?;
        if end == at {
            return Ok((head, body));
        }
        at = end + 2;
    }
}

/// The value of the header `name` in a request head.
pub(super) fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

/// Content type and body of a chat completion, streamed when the request asks for it.
pub(super) fn reply(body: &[u8]) -> (&'static str, String) {
    let message = json!({"role": "assistant", "content": REPLY});
    let streamed =
        serde_json::from_slice::<Value>(body).is_ok_and(|request| request["stream"] == true);
    if !streamed {
        let completion = json!({
            "id": "mock", "object": "chat.completion", "created": 0, "model": MODEL,
            "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        });
        return ("application/json", completion.to_string());
    }
    let chunk = |delta: Value, finish: Value| {
        json!({
            "id": "mock", "object": "chat.completion.chunk", "created": 0, "model": MODEL,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        })
    };
    let first = chunk(message, Value::Null);
    let last = chunk(json!({}), json!("stop"));
    (
        "text/event-stream",
        format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n"),
    )
}

#[cfg(test)]
mod tests;
