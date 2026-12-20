async fn write_json(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    status: HttpStatus,
    body: &serde_json::Value,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use tokio::io::AsyncWriteExt;
    let resp = json_http_response(status, body)?;
    writer.write_all(resp.as_bytes()).await?;
    Ok(())
}

async fn handle_connection(
    stream: tokio::net::TcpStream,
    _peer: SocketAddr,
    runtime: ApiServerRuntime,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use tokio::io::AsyncWriteExt;

    let (mut reader, mut writer) = stream.into_split();
    let raw = read_http_request(&mut reader).await?;
    if raw.is_empty() {
        return Ok(());
    }

    let Some(header_end) = find_bytes(&raw, b"\r\n\r\n") else {
        write_json(
            &mut writer,
            HTTP_BAD_REQUEST,
            &api_error("Invalid HTTP request", "invalid_request_error", 400),
        )
        .await?;
        return Ok(());
    };

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let body_bytes = &raw[(header_end + 4).min(raw.len())..];
    let first_line = header_text.lines().next().unwrap_or("");
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    let method = parts.first().copied().unwrap_or("GET");
    let raw_path = parts.get(1).copied().unwrap_or("/");
    let (path, query) = split_path_query(raw_path);

    // Extract Authorization header
    let auth_header = header_text
        .lines()
        .find(|l| l.to_lowercase().starts_with("authorization:"))
        .map(|l| {
            l.split_once(':')
                .map_or("", |(_, value)| value)
                .trim()
                .to_string()
        });
    let chronos_fire_route = method == "POST" && path == "/api/cron/fire";

    if let Some(expected) = runtime
        .auth_token
        .as_deref()
        .filter(|_| !chronos_fire_route)
    {
        let valid = auth_header
            .as_deref()
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|t| {
                crate::platforms::webhook_auth::constant_time_eq(t.as_bytes(), expected.as_bytes())
            })
            .unwrap_or(false);
        if !valid {
            write_json(
                &mut writer,
                HTTP_UNAUTHORIZED,
                &api_error("Unauthorized", "auth_error", 401),
            )
            .await?;
            return Ok(());
        }
    }

    if method == "POST" {
        if let Some(run_id) = parse_stop_run_path(path) {
            handle_stop_run(&mut writer, &runtime, run_id).await?;
            return Ok(());
        }
    }

    match (method, path) {
        ("GET", "/health") | ("GET", "/") => {
            let body = serde_json::json!({"status":"ok","adapter":"api-server"});
            let resp = json_http_response(HTTP_OK, &body)?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("GET", "/health/detailed") | ("GET", "/v1/health") => {
            let body = serde_json::json!({
                "status": "ok",
                "adapter": "api-server",
                "features": capabilities_response_body()["features"].clone(),
            });
            let resp = json_http_response(HTTP_OK, &body)?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("GET", "/v1/models") => {
            let resp = json_http_response(HTTP_OK, &models_response_body())?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("GET", "/v1/capabilities") => {
            let resp = json_http_response(HTTP_OK, &capabilities_response_body())?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("GET", "/v1/skills") => {
            let _category_filter = query_param(query, "category");
            let resp = json_http_response(HTTP_OK, &skills_response_body())?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("GET", "/v1/toolsets") => {
            let _enabled_filter = query_param(query, "enabled");
            let resp = json_http_response(HTTP_OK, &toolsets_response_body())?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("GET", _) if path.starts_with("/v1/responses/") => {
            let response_id = path.trim_start_matches("/v1/responses/");
            let stored = runtime.response_store.write().await.get(response_id);
            if let Some(stored) = stored {
                let resp = json_http_response(HTTP_OK, &stored.response)?;
                writer.write_all(resp.as_bytes()).await?;
            } else {
                write_json(
                    &mut writer,
                    HTTP_NOT_FOUND,
                    &api_error("Response not found", "not_found", 404),
                )
                .await?;
            }
        }
        ("DELETE", _) if path.starts_with("/v1/responses/") => {
            let response_id = path.trim_start_matches("/v1/responses/");
            let deleted = runtime.response_store.write().await.delete(response_id);
            if deleted {
                let body = serde_json::json!({
                    "id": response_id,
                    "object": "response.deleted",
                    "deleted": true,
                });
                let resp = json_http_response(HTTP_OK, &body)?;
                writer.write_all(resp.as_bytes()).await?;
            } else {
                write_json(
                    &mut writer,
                    HTTP_NOT_FOUND,
                    &api_error("Response not found", "not_found", 404),
                )
                .await?;
            }
        }
        ("GET", "/api/jobs") => {
            let (status, body) = api_jobs_list_response(
                runtime.cron_scheduler.clone(),
                boolish_query_param(query, "include_disabled"),
            )
            .await;
            let resp = json_http_response(status, &body)?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("POST", "/api/jobs") => {
            let (status, body) =
                api_jobs_create_response(runtime.cron_scheduler.clone(), body_bytes).await;
            let resp = json_http_response(status, &body)?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("GET", _) if parse_api_job_path(path).is_some() => {
            let job_id = parse_api_job_path(path).expect("guard checked path");
            let (status, body) = api_jobs_get_response(
                runtime.cron_scheduler.clone(),
                job_id,
                Some(ApiJobRequestContext {
                    method,
                    raw_path,
                    headers: &header_text,
                }),
            )
            .await;
            let resp = json_http_response(status, &body)?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("PATCH", _) if parse_api_job_path(path).is_some() => {
            let job_id = parse_api_job_path(path).expect("guard checked path");
            let (status, body) = api_jobs_update_response(
                runtime.cron_scheduler.clone(),
                job_id,
                body_bytes,
                Some(ApiJobRequestContext {
                    method,
                    raw_path,
                    headers: &header_text,
                }),
            )
            .await;
            let resp = json_http_response(status, &body)?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("DELETE", _) if parse_api_job_path(path).is_some() => {
            let job_id = parse_api_job_path(path).expect("guard checked path");
            let (status, body) = api_jobs_delete_response(
                runtime.cron_scheduler.clone(),
                job_id,
                Some(ApiJobRequestContext {
                    method,
                    raw_path,
                    headers: &header_text,
                }),
            )
            .await;
            let resp = json_http_response(status, &body)?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("POST", _) if parse_api_job_action_path(path).is_some() => {
            let (job_id, action) = parse_api_job_action_path(path).expect("guard checked path");
            let (status, body) = api_jobs_action_response(
                runtime.cron_scheduler.clone(),
                job_id,
                action,
                Some(ApiJobRequestContext {
                    method,
                    raw_path,
                    headers: &header_text,
                }),
            )
            .await;
            let resp = json_http_response(status, &body)?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("POST", "/api/cron/fire") => {
            let (status, body) = api_cron_fire_response(
                runtime.cron_scheduler.clone(),
                auth_header.as_deref(),
                body_bytes,
            )
            .await;
            let resp = json_http_response(status, &body)?;
            writer.write_all(resp.as_bytes()).await?;
        }
        ("POST", "/v1/runs") => {
            handle_post_runs(&mut writer, &runtime, body_bytes).await?;
        }
        ("GET", _) if parse_run_events_path(path).is_some() => {
            let run_id = parse_run_events_path(path).expect("guard checked path");
            let record = wait_for_run_event_snapshot(runtime.run_store.clone(), run_id).await;
            if let Some(record) = record {
                let header = sse_http_header();
                writer.write_all(header.as_bytes()).await?;
                let data = run_events_sse_body(&record);
                writer.write_all(data.as_bytes()).await?;
            } else {
                write_json(
                    &mut writer,
                    HTTP_NOT_FOUND,
                    &api_error("Run not found", "not_found", 404),
                )
                .await?;
            }
        }
        ("GET", _) if parse_get_run_path(path).is_some() => {
            let run_id = parse_get_run_path(path).expect("guard checked path");
            let record = runtime.run_store.read().await.get(run_id);
            if let Some(record) = record {
                let resp = json_http_response(HTTP_OK, &run_response_body(&record))?;
                writer.write_all(resp.as_bytes()).await?;
            } else {
                write_json(
                    &mut writer,
                    HTTP_NOT_FOUND,
                    &api_error("Run not found", "not_found", 404),
                )
                .await?;
            }
        }
        ("POST", _) if parse_run_approval_path(path).is_some() => {
            let run_id = parse_run_approval_path(path).expect("guard checked path");
            handle_run_approval(&mut writer, &runtime, run_id, body_bytes).await?;
        }
        ("POST", "/v1/chat/completions") => {
            handle_post_chat_completions(&mut writer, &runtime, body_bytes).await?;
        }
        ("POST", "/v1/responses") => {
            handle_post_responses(&mut writer, &runtime, body_bytes).await?;
        }
        _ => {
            let resp =
                json_http_response(HTTP_NOT_FOUND, &api_error("Not found", "not_found", 404))?;
            writer.write_all(resp.as_bytes()).await?;
        }
    }

    Ok(())
}

fn build_prompt_from_messages(messages: &[ChatMessage]) -> Option<String> {
    if messages.is_empty() {
        return None;
    }

    let has_user_message = messages
        .iter()
        .any(|m| m.role.trim().eq_ignore_ascii_case("user"));
    if !has_user_message {
        return None;
    }

    if messages.len() == 1 {
        return Some(messages[0].content.clone());
    }

    let mut prompt = String::new();
    for (idx, msg) in messages.iter().enumerate() {
        let role = msg.role.trim();
        let role_upper = role.to_ascii_uppercase();
        if idx > 0 {
            prompt.push_str("\n\n");
        }
        prompt.push('[');
        prompt.push_str(if role.is_empty() {
            "MESSAGE"
        } else {
            role_upper.as_str()
        });
        prompt.push_str("]\n");
        prompt.push_str(&msg.content);
    }

    Some(prompt)
}

fn parse_stop_run_path(path: &str) -> Option<&str> {
    let run_id = path.strip_prefix("/v1/runs/")?.strip_suffix("/stop")?;
    if run_id.is_empty() {
        None
    } else {
        Some(run_id)
    }
}

fn parse_run_events_path(path: &str) -> Option<&str> {
    let run_id = path.strip_prefix("/v1/runs/")?.strip_suffix("/events")?;
    if run_id.is_empty() || run_id.contains('/') {
        None
    } else {
        Some(run_id)
    }
}

fn parse_run_approval_path(path: &str) -> Option<&str> {
    let run_id = path.strip_prefix("/v1/runs/")?.strip_suffix("/approval")?;
    if run_id.is_empty() || run_id.contains('/') {
        None
    } else {
        Some(run_id)
    }
}

fn parse_get_run_path(path: &str) -> Option<&str> {
    let run_id = path.strip_prefix("/v1/runs/")?;
    if run_id.is_empty() || run_id.contains('/') {
        None
    } else {
        Some(run_id)
    }
}

fn parse_api_job_action_path(path: &str) -> Option<(&str, &str)> {
    let tail = path.strip_prefix("/api/jobs/")?;
    let (job_id, action) = tail.split_once('/')?;
    if job_id.is_empty() || action.contains('/') {
        None
    } else {
        Some((job_id, action))
    }
}

fn parse_api_job_path(path: &str) -> Option<&str> {
    let job_id = path.strip_prefix("/api/jobs/")?;
    if job_id.is_empty() || job_id.contains('/') {
        None
    } else {
        Some(job_id)
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_content_length(headers: &str) -> usize {
    headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

async fn read_http_request(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::with_capacity(16 * 1024);
    let mut chunk = [0_u8; 8192];
    let mut expected_total: Option<usize> = None;

    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 2 * 1024 * 1024 {
            break;
        }

        if expected_total.is_none() {
            if let Some(header_end) = find_bytes(&buf, b"\r\n\r\n") {
                let header_text = String::from_utf8_lossy(&buf[..header_end]);
                let body_len = parse_content_length(&header_text);
                expected_total = Some(header_end + 4 + body_len);
            }
        }
        if let Some(total) = expected_total {
            if buf.len() >= total {
                break;
            }
        }
    }

    Ok(buf)
}
