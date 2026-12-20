struct OpenVikingPrefetch {
    st: VikingState,
    q: String,
    session_id: String,
    recall: OpenVikingRecallConfig,
}

/// Recall keys the OpenViking Hermes plugin reads as an item's summary, in order
/// (OpenViking `e855796c`, `_RECALL_SUMMARY_KEYS`).
const RECALL_SUMMARY_KEYS: [&str; 4] = ["abstract", "overview", "text", "content"];

#[derive(Debug, Clone)]
struct OpenVikingRecallItem {
    uri: String,
    summary: Option<String>,
    category: String,
    score: f64,
    leaf: bool,
}

impl OpenVikingRecallItem {
    /// The summary, else the URI (`_recall_abstract`).
    fn abstract_text(&self) -> &str {
        self.summary.as_deref().unwrap_or(&self.uri)
    }

    /// Score plus the boost for a level 2 (leaf) hit. No query-token overlap
    /// boost: upstream removed it because it buried cross-language hits.
    fn rank(&self) -> f64 {
        self.score + if self.leaf { 0.12 } else { 0.0 }
    }
}

impl OpenVikingPrefetch {
    fn run(self) -> Result<String, ()> {
        let h = viking_headers(&self.st);
        let deadline = Instant::now() + self.recall.timeout;
        let search = if self.session_id.trim().is_empty() {
            self.post_recall(&h, deadline, "find")
        } else {
            self.post_recall(&h, deadline, "search")
                .or_else(|_| self.post_recall(&h, deadline, "find"))
        }?;
        let mut items = extract_recall_items(&search, self.recall.include_resources);
        select_recall_items(&mut items, self.recall.score_threshold);
        let mut entries: Vec<String> = Vec::new();
        let mut used_chars = 0usize;
        let mut full_reads = 0usize;
        for item in items.into_iter().take(self.recall.limit) {
            let has_summary = item.summary.is_some();
            let mut content = item.abstract_text().to_string();
            let needs_full_read = !(self.recall.prefer_abstract && has_summary)
                && (item.leaf || !has_summary)
                && full_reads < self.recall.full_read_limit;
            let timeout = needs_full_read
                .then(|| remaining_timeout(deadline, self.recall.request_timeout).ok())
                .flatten();
            if let Some(timeout) = timeout {
                full_reads += 1;
                if let Some(text) =
                    read_openviking_uri(&self.st, &h, &item.uri, "full", Some(timeout))
                        .ok()
                        .and_then(|value| recall_content_text(&value))
                {
                    content = text;
                }
            }
            let category = if item.category.is_empty() {
                "memory"
            } else {
                &item.category
            };
            let mut entry = format!("- [{category}]\n  <uri>{}</uri>", item.uri);
            for line in content.lines() {
                entry.push_str("\n  ");
                entry.push_str(line);
            }
            let projected = used_chars + usize::from(!entries.is_empty()) + entry.chars().count();
            if projected <= self.recall.max_injected_chars {
                used_chars = projected;
                entries.push(entry);
            }
        }
        if entries.is_empty() {
            Err(())
        } else {
            Ok(entries.join("\n"))
        }
    }

    /// `search/search` (session-aware) or `search/find`, with the Python plugin's
    /// payload: it over-fetches `max(limit * 4, 20)` candidates to rank locally.
    fn post_recall(
        &self,
        headers: &reqwest::header::HeaderMap,
        deadline: Instant,
        endpoint: &str,
    ) -> Result<Value, ()> {
        let url = format!("{}/api/v1/search/{endpoint}", self.st.endpoint);
        let context_type = if self.recall.include_resources {
            json!(["memory", "resource"])
        } else {
            json!("memory")
        };
        let mut body = json!({
            "query": self.q,
            "limit": (self.recall.limit * 4).max(20),
            "score_threshold": 0,
            "context_type": context_type,
        });
        if endpoint == "search" {
            body["session_id"] = json!(self.session_id.trim());
        }
        let resp = self
            .st
            .client
            .post(&url)
            .headers(headers.clone())
            .timeout(remaining_timeout(deadline, self.recall.request_timeout)?)
            .json(&body)
            .send()
            .map_err(|_| ())?;
        if !resp.status().is_success() {
            return Err(());
        }
        resp.json::<Value>().map_err(|_| ())
    }
}

fn derive_openviking_user_text(query: &str) -> String {
    query
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn remaining_timeout(deadline: Instant, request_timeout: Duration) -> Result<Duration, ()> {
    let remaining = deadline.checked_duration_since(Instant::now()).ok_or(())?;
    if remaining <= RECALL_MIN_TIMEOUT {
        Err(())
    } else {
        Ok(remaining.min(request_timeout))
    }
}

fn extract_recall_items(value: &Value, include_resources: bool) -> Vec<OpenVikingRecallItem> {
    let mut out = Vec::new();
    for key in ["results", "memories"] {
        collect_recall_items_from_array(value, key, &mut out);
        if let Some(result) = value.get("result") {
            collect_recall_items_from_array(result, key, &mut out);
        }
    }
    if include_resources {
        collect_recall_items_from_array(value, "resources", &mut out);
        if let Some(result) = value.get("result") {
            collect_recall_items_from_array(result, "resources", &mut out);
        }
    }
    out
}

fn collect_recall_items_from_array(value: &Value, key: &str, out: &mut Vec<OpenVikingRecallItem>) {
    let Some(items) = value.get(key).and_then(Value::as_array) else {
        return;
    };
    for item in items {
        let uri = python_str(item.get("uri"));
        let uri = uri.trim();
        if uri.is_empty() {
            continue;
        }
        let summary = RECALL_SUMMARY_KEYS
            .iter()
            .filter_map(|key| item.get(*key).and_then(Value::as_str))
            .map(str::trim)
            .find(|text| !text.is_empty())
            .map(ToOwned::to_owned);
        out.push(OpenVikingRecallItem {
            uri: uri.to_string(),
            summary,
            category: python_str(item.get("category")).trim().to_string(),
            score: clamp_score(item.get("score")),
            leaf: item.get("level").and_then(Value::as_f64) == Some(2.0),
        });
    }
}

/// Python's `str(value or "")` for a recall field: a number or `true` becomes its
/// text; 0, `false`, null, arrays and objects count as missing.
fn python_str(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) if number.as_f64() != Some(0.0) => number.to_string(),
        Some(Value::Bool(true)) => "True".to_string(),
        _ => String::new(),
    }
}

/// `_clamp_score`: Python's `float()` of a number, bool or numeric string, held to
/// 0..=1 (NaN gives 1, as `max(0.0, min(1.0, nan))` does); anything else counts as 0.
/// A numeric string is read as Rust's `f64` parser reads it, which is narrower than Python's
/// `float()`: a string with digit-group underscores (`"0_5"`) or non-ASCII digits counts as 0.
fn clamp_score(value: Option<&Value>) -> f64 {
    let score = match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::Bool(flag)) => Some(f64::from(u8::from(*flag))),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    score.map_or(0.0, |score| {
        if score.is_nan() {
            1.0
        } else {
            score.clamp(0.0, 1.0)
        }
    })
}

/// `_select_recall_candidates`: drop items under the threshold, keep the first of
/// each URI and of each category and normalised summary (event and case URIs stay
/// distinct), then rank. The sort is stable, so ties keep the server's order.
fn select_recall_items(items: &mut Vec<OpenVikingRecallItem>, score_threshold: f64) {
    let mut seen = HashSet::new();
    items.retain(|item| {
        if item.score < score_threshold || seen.contains(&format!("uri:{}", item.uri)) {
            return false;
        }
        let uri = item.uri.to_lowercase();
        let key = if uri.contains("/events/") || uri.contains("/cases/") {
            format!("uri:{}", item.uri)
        } else {
            let category = item.category.to_lowercase();
            let category = if category.is_empty() {
                "unknown"
            } else {
                &category
            };
            let summary = item.abstract_text().to_lowercase();
            format!(
                "abstract:{category}:{}",
                summary.split_whitespace().collect::<Vec<_>>().join(" ")
            )
        };
        if !seen.insert(key) {
            return false;
        }
        seen.insert(format!("uri:{}", item.uri));
        true
    });
    items.sort_by(|a, b| b.rank().total_cmp(&a.rank()));
}

fn read_openviking_uri(
    st: &VikingState,
    headers: &reqwest::header::HeaderMap,
    uri: &str,
    level: &str,
    timeout: Option<Duration>,
) -> Result<Value, String> {
    let path = match level {
        "abstract" => "/api/v1/content/abstract",
        "full" => "/api/v1/content/read",
        _ => "/api/v1/content/overview",
    };
    let url = format!("{}{}", st.endpoint, path);
    let mut request = st
        .client
        .get(&url)
        .headers(headers.clone())
        .query(&[("uri", uri)]);
    if let Some(timeout) = timeout {
        request = request.timeout(timeout);
    }
    match request.send() {
        Ok(resp) if resp.status().is_success() => resp
            .json::<Value>()
            .map_err(|e| format!("OpenViking read JSON: {e}")),
        Ok(resp) => Err(format!("HTTP {}", resp.status())),
        Err(e) => Err(e.to_string()),
    }
}

/// `_extract_text_content(strict=True)`: the unwrapped body when it is text, else
/// its first non-blank `content` or `text` string, trimmed.
fn recall_content_text(value: &Value) -> Option<String> {
    let body = value.get("result").unwrap_or(value);
    let text = match body {
        Value::String(text) => Some(text.as_str()),
        _ => ["content", "text"]
            .iter()
            .filter_map(|key| body.get(*key).and_then(Value::as_str))
            .find(|text| !text.trim().is_empty()),
    };
    text.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}
