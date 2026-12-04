# Gateway adapter conformance

Every messaging adapter in `crates/hermes-gateway/src/platforms` implements `PlatformAdapter` (`crates/hermes-core/src/traits.rs`). The gateway relies on the same behaviour from each of them: lifecycle state, exact text delivery, splitting or truncation of long output, capability defaults, and errors that classify into a `SendErrorKind` so dead-target marking and stream edit backoff work. This page states that contract. `crates/hermes-gateway/src/conformance.rs` checks it.

## Running an adapter under the suite

In the adapter's test module, implement `conformance::Subject` and call `conformance::run`:

1. `capabilities()` declares what the adapter does. When a capability is off, the suite requires the trait's quiet default instead (for example, no request at all for an edit).
2. `adapter(base_url)` builds the adapter with its HTTP transport pointed at `base_url`. The suite passes a local fake server, and an unreachable address for E4.
3. `ok_response` and `error_response` answer requests in the platform's own response shape. `error_response` must not hide the HTTP status: E1 to E3 check that the status alone decides the error kind.
4. `delivered_text` reads the delivered text from one captured request, or returns `None` for requests that are not text sends.
5. `run::<YourSubject>(&[])` runs the suite. If the adapter breaks a rule that cannot be fixed yet, list the rule id there (for example `&["E1"]`) with a comment naming the defect. The run fails if a listed rule passes, so a fix forces the list to shrink.

## Rules

| Id | Rule | Applies |
| --- | --- | --- |
| L1 | `platform_name()` is lower case and equals the platform name the subject declares. | always |
| L2 | Not running before `start`, running after it, stopped after `stop`; a second `stop` succeeds. The send rules run between `start` and `stop`. | always |
| S1 | `send_message` with plain text makes exactly one send carrying the exact text, addressed to the chat. | always |
| S2 | Non-ASCII text (accents, CJK, emoji) arrives unchanged. | always |
| S3 | Long text, 3 times the declared limit (`max_text_chars`, the platform's own cap): every part sent is within the limit, no non-space character is lost and the order is kept. An adapter that declares no limit must still lose nothing. | always |
| S4 | `send_image_url` sends the URL and caption natively (`native_image_url`) or, by the trait default, as one text of caption, newline and URL. | always |
| C1 | `edit_message` sends the new text (`edits`), or returns `Ok` without a request. | always |
| C2 | `delete_message` returns `Ok(true)` after a request (`deletes`), or `Ok(false)` without one. | always |
| C3 | `add_reaction` and `remove_reaction` each make a request (`reactions`), or return `Ok` without one. | always |
| E1 | HTTP 429 is classified `RateLimited`, whatever the body says. | always |
| E2 | HTTP 403 is classified `Forbidden`. | always |
| E3 | HTTP 503 is classified `Transient`. | always |
| E4 | A refused connection is classified `Transient`: nothing left the machine, so a retry is safe. | always |
| E5 | No error from E1 to E4 or E6 contains the adapter's credential. | always |
| E6 | A failure after the request was read (the server closes the connection without replying) is an error that is not `Transient`, because the provider may have acted on it. | always |
| I1 | A plain text inbound event normalises to an `IncomingMessage` with the adapter's platform name and the chat id, sender id, message id and text unchanged. | `inbound` |
| I2 | An inbound event with no text and no media is dropped or given a placeholder, never routed as empty text. | `inbound` |

Not yet covered: typing indicators (not part of the trait), local file uploads, threaded sends and status messages that are edited in place.
