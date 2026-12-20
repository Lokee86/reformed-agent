const API_MAX_HEADER_BYTES: usize = 16 * 1024;
const API_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const API_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const API_BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

const HTTP_REQUEST_TIMEOUT: HttpStatus = HttpStatus {
    code: 408,
    reason: "Request Timeout",
};
const HTTP_PAYLOAD_TOO_LARGE: HttpStatus = HttpStatus {
    code: 413,
    reason: "Payload Too Large",
};
const HTTP_REQUEST_HEADER_FIELDS_TOO_LARGE: HttpStatus = HttpStatus {
    code: 431,
    reason: "Request Header Fields Too Large",
};

#[derive(Clone, Copy)]
struct HttpReadLimits {
    max_header_bytes: usize,
    max_body_bytes: usize,
    header_timeout: Duration,
    body_timeout: Duration,
}

const DEFAULT_HTTP_READ_LIMITS: HttpReadLimits = HttpReadLimits {
    max_header_bytes: API_MAX_HEADER_BYTES,
    max_body_bytes: API_MAX_BODY_BYTES,
    header_timeout: API_HEADER_READ_TIMEOUT,
    body_timeout: API_BODY_READ_TIMEOUT,
};

struct ParsedHttpRequest {
    method: String,
    raw_path: String,
    headers: crate::platforms::webhook_auth::ParsedHeaders,
    header_text: String,
    body: Vec<u8>,
}

struct HttpRejection {
    status: HttpStatus,
    message: &'static str,
    error_type: &'static str,
}

enum ReadHttpOutcome {
    Empty,
    Rejected(HttpRejection),
    Request(Box<ParsedHttpRequest>),
}

enum HeadReadOutcome {
    Ready { buf: Vec<u8>, header_end: usize },
    Stopped(ReadHttpOutcome),
}

fn is_valid_bearer_auth(auth_header: Option<&str>, expected: &str) -> bool {
    auth_header
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| {
            crate::platforms::webhook_auth::constant_time_eq(t.as_bytes(), expected.as_bytes())
        })
}

fn http_rejection(
    status: HttpStatus,
    message: &'static str,
    error_type: &'static str,
) -> HttpRejection {
    HttpRejection {
        status,
        message,
        error_type,
    }
}

fn rejected_headers_too_large() -> ReadHttpOutcome {
    ReadHttpOutcome::Rejected(http_rejection(
        HTTP_REQUEST_HEADER_FIELDS_TOO_LARGE,
        "Request headers too large",
        "invalid_request_error",
    ))
}

fn empty_or_incomplete_head(is_empty: bool) -> ReadHttpOutcome {
    if is_empty {
        ReadHttpOutcome::Empty
    } else {
        ReadHttpOutcome::Rejected(http_rejection(
            HTTP_BAD_REQUEST,
            "Invalid HTTP request",
            "invalid_request_error",
        ))
    }
}

async fn read_http_head(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    limits: HttpReadLimits,
) -> Result<HeadReadOutcome, Box<dyn std::error::Error + Send + Sync>> {
    use tokio::io::AsyncReadExt;

    let deadline = tokio::time::Instant::now() + limits.header_timeout;
    let head_cap = limits.max_header_bytes.saturating_add(4);
    let mut buf = Vec::with_capacity(4096.min(head_cap));
    let mut chunk = [0_u8; 4096];
    let mut scan_from = 0_usize;
    loop {
        if let Some(rel_pos) = find_bytes(&buf[scan_from..], b"\r\n\r\n") {
            return Ok(HeadReadOutcome::Ready {
                buf,
                header_end: scan_from + rel_pos,
            });
        }
        let remaining = head_cap.saturating_sub(buf.len());
        if remaining == 0 {
            return Ok(HeadReadOutcome::Stopped(rejected_headers_too_large()));
        }
        let cap = remaining.min(chunk.len());
        let Ok(read) = tokio::time::timeout_at(deadline, reader.read(&mut chunk[..cap])).await
        else {
            return Ok(HeadReadOutcome::Stopped(ReadHttpOutcome::Rejected(
                http_rejection(
                    HTTP_REQUEST_TIMEOUT,
                    "Request header timeout",
                    "timeout_error",
                ),
            )));
        };
        let n = read?;
        if n == 0 {
            return Ok(HeadReadOutcome::Stopped(empty_or_incomplete_head(
                buf.is_empty(),
            )));
        }
        let prev_len = buf.len();
        buf.extend_from_slice(&chunk[..n]);
        scan_from = prev_len.saturating_sub(3);
    }
}

fn resolve_content_length(
    headers: &crate::platforms::webhook_auth::ParsedHeaders,
    max_body_bytes: usize,
) -> Result<usize, HttpRejection> {
    let declared = headers.strict_content_length().map_err(|_| {
        http_rejection(
            HTTP_BAD_REQUEST,
            "Invalid Content-Length header",
            "invalid_request_error",
        )
    })?;
    // Transfer-Encoding was rejected by parse_strict. Without a length the
    // request has no body, regardless of which bytes arrived with its headers.
    let len = declared.unwrap_or(0);
    if len > max_body_bytes {
        return Err(http_rejection(
            HTTP_PAYLOAD_TOO_LARGE,
            "Request payload too large",
            "invalid_request_error",
        ));
    }
    Ok(len)
}

async fn read_http_body(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    buf: &mut Vec<u8>,
    body_start: usize,
    content_len: usize,
    body_timeout: Duration,
) -> Result<Option<HttpRejection>, Box<dyn std::error::Error + Send + Sync>> {
    use tokio::io::AsyncReadExt;

    let deadline = tokio::time::Instant::now() + body_timeout;
    let mut chunk = [0_u8; 8192];
    // This server handles one request per connection. Never dispatch bytes
    // beyond its declared frame, even when the header read included them.
    buf.truncate(body_start + content_len);
    while buf.len().saturating_sub(body_start) < content_len {
        let remaining = content_len - buf.len().saturating_sub(body_start);
        let cap = remaining.min(chunk.len());
        let Ok(read) = tokio::time::timeout_at(deadline, reader.read(&mut chunk[..cap])).await
        else {
            return Ok(Some(http_rejection(
                HTTP_REQUEST_TIMEOUT,
                "Request body timeout",
                "timeout_error",
            )));
        };
        let n = read?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    if buf.len().saturating_sub(body_start) != content_len {
        return Ok(Some(http_rejection(
            HTTP_BAD_REQUEST,
            "Request body length mismatch",
            "invalid_request_error",
        )));
    }
    Ok(None)
}

async fn read_http_request_with_limits(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    limits: HttpReadLimits,
) -> Result<ReadHttpOutcome, Box<dyn std::error::Error + Send + Sync>> {
    let (mut buf, header_end) = match read_http_head(reader, limits).await? {
        HeadReadOutcome::Ready { buf, header_end } => (buf, header_end),
        HeadReadOutcome::Stopped(outcome) => return Ok(outcome),
    };
    let Ok((method, raw_path, headers)) =
        crate::platforms::webhook_auth::ParsedHeaders::parse_strict(&buf[..header_end])
    else {
        return Ok(ReadHttpOutcome::Rejected(http_rejection(
            HTTP_BAD_REQUEST,
            "Invalid HTTP request",
            "invalid_request_error",
        )));
    };
    let body_start = header_end + 4;
    let content_len = match resolve_content_length(&headers, limits.max_body_bytes) {
        Ok(len) => len,
        Err(rej) => return Ok(ReadHttpOutcome::Rejected(rej)),
    };
    if let Some(rej) = read_http_body(
        reader,
        &mut buf,
        body_start,
        content_len,
        limits.body_timeout,
    )
    .await?
    {
        return Ok(ReadHttpOutcome::Rejected(rej));
    }
    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let body = buf.split_off(body_start);
    Ok(ReadHttpOutcome::Request(Box::new(ParsedHttpRequest {
        method,
        raw_path,
        headers,
        header_text,
        body,
    })))
}

async fn read_or_reject_request(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    limits: HttpReadLimits,
) -> Result<Option<ParsedHttpRequest>, Box<dyn std::error::Error + Send + Sync>> {
    match read_http_request_with_limits(reader, limits).await? {
        ReadHttpOutcome::Empty => Ok(None),
        ReadHttpOutcome::Rejected(rej) => {
            write_json(
                writer,
                rej.status,
                &api_error(rej.message, rej.error_type, rej.status.code),
            )
            .await?;
            Ok(None)
        }
        ReadHttpOutcome::Request(req) => Ok(Some(*req)),
    }
}
