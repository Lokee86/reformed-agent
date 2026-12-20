use super::*;

// ---------------------------------------------------------------------------
// ServerStdioTransport — server-side stdio (reads own stdin, writes own stdout)
// ---------------------------------------------------------------------------

/// Server-side stdio transport that reads from the process's own stdin
/// and writes to stdout. Used when hermes itself acts as an MCP server
/// (e.g. `hermes mcp serve`).
///
/// It answers in the framing the client uses, judged from the first message:
/// one JSON message per line, as the MCP specification's stdio transport
/// sends it, or Content-Length headers, as older Hermes clients send it.
pub struct ServerStdioTransport {
    started: bool,
    // `get_mut` reaches each through `&mut self`, so the locks never block;
    // they only make the transport `Sync` over a `Send` stream.
    input: std::sync::Mutex<BufReader<Box<dyn tokio::io::AsyncRead + Send + Unpin>>>,
    output: std::sync::Mutex<Box<dyn tokio::io::AsyncWrite + Send + Unpin>>,
    pending_line: Vec<u8>,
    /// `Some(true)` for Content-Length framing, once the first message shows it.
    content_length_framing: Option<bool>,
}

impl ServerStdioTransport {
    pub fn new() -> Self {
        Self::with_io(tokio::io::stdin(), tokio::io::stdout())
    }

    /// A server transport over the given streams in place of the process's
    /// own stdin and stdout.
    pub(crate) fn with_io(
        input: impl tokio::io::AsyncRead + Send + Unpin + 'static,
        output: impl tokio::io::AsyncWrite + Send + Unpin + 'static,
    ) -> Self {
        let input: Box<dyn tokio::io::AsyncRead + Send + Unpin> = Box::new(input);
        Self {
            started: false,
            input: std::sync::Mutex::new(BufReader::new(input)),
            output: std::sync::Mutex::new(Box::new(output)),
            pending_line: Vec::new(),
            content_length_framing: None,
        }
    }
}

impl Default for ServerStdioTransport {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl McpTransport for ServerStdioTransport {
    async fn start(&mut self) -> Result<(), McpError> {
        if self.started {
            return Err(McpError::ConnectionError(
                "Transport already started".to_string(),
            ));
        }
        self.started = true;
        Ok(())
    }

    async fn send(&mut self, message: Value) -> Result<(), McpError> {
        let body = message.to_string();
        let max_message_bytes = max_message_bytes_from_env();
        enforce_message_size(body.len(), max_message_bytes)?;
        let frame = if self.content_length_framing == Some(true) {
            format!("Content-Length: {}\r\n\r\n{body}", body.len())
        } else {
            format!("{body}\n")
        };

        let stdout = self
            .output
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        write_framed_message(stdout, frame.as_bytes()).await
    }

    async fn receive(&mut self) -> Result<Value, McpError> {
        let limit = max_message_bytes_from_env();
        let reader = self
            .input
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let content_length = match self.content_length_framing {
            Some(framing) => framing,
            None => {
                let framing = sniff_content_length_framing(reader)
                    .await?
                    .ok_or(McpError::ConnectionClosed)?;
                self.content_length_framing = Some(framing);
                framing
            }
        };
        if content_length {
            read_content_length_message(reader, limit).await
        } else {
            read_stdio_line(reader, &mut self.pending_line, limit).await
        }
    }

    async fn close(&mut self) -> Result<(), McpError> {
        self.started = false;
        Ok(())
    }
}
