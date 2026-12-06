// xAI Imagine storage: the `storage_options` request field and the storage
// notice, from `image_gen.xai.storage` in the effective configuration (upstream
// `plugins/image_gen/xai/storage.py`).

/// xAI's documented minimum for `storage_options.expires_after` (1 hour).
const XAI_STORAGE_MIN_EXPIRES_AFTER_SECS: u64 = 60 * 60;
const XAI_STORAGE_MAX_EXPIRES_AFTER_SECS: u64 = 30 * 24 * 60 * 60;
const XAI_STORAGE_FILE_OUTPUT_KEYS: [&str; 5] = [
    "filename",
    "expires_at",
    "public_url_expires_at",
    "public_url_error",
    "storage_error",
];

/// Whether xAI keeps generated images and serves them at a public URL, from
/// `image_gen.xai.storage` in the effective configuration (config.yaml unless
/// ignored, under the managed config). The settings are read once, when tools
/// are registered, so a change applies after a restart.
///
/// Off by default, unlike upstream: with no settings the request carries no
/// `storage_options`, so xAI keeps nothing at our request and makes no public
/// link. `public_url: true` turns storage on with a public link;
/// `enabled: true` alone stores privately; `enabled: false` keeps storage off.
/// Both take a YAML boolean or the words true/false, yes/no, on/off or
/// enabled/disabled (any case, surrounding spaces ignored). With storage on,
/// `expires_after` must choose the retention: whole seconds from 3600 to
/// 2592000, or exactly `never` for no expiry. A setting that is present but
/// not one of its accepted forms, or a `storage` that is not a mapping,
/// refuses every call before anything is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XaiImagineStorage {
    /// `Ok(None)` when storage is off; an error names the setting to fix.
    plan: Result<Option<XaiStoragePlan>, String>,
}

/// What a request asks xAI to keep, with storage on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct XaiStoragePlan {
    public_url: bool,
    /// Seconds; `None` keeps the file with no expiry (`never`).
    expires_after: Option<u64>,
}

impl XaiImagineStorage {
    /// From the effective configuration, as the shared loader builds it:
    /// config.yaml unless `--ignore-user-config`, with the managed config laid
    /// over it, so an 'off' in either wins. A managed config that cannot be
    /// read refuses every call rather than leave the user's settings standing.
    fn from_effective_config() -> Self {
        let path = hermes_config::paths::config_path();
        let read = || hermes_config::load_effective_config_yaml_value(&path);
        let layers = match hermes_config::managed_scope_dir() {
            Some(dir) => {
                hermes_config::managed_config::with_managed_config(&dir, read).and_then(|root| {
                    Ok((root, hermes_config::managed_config::managed_config_yaml(&dir)?))
                })
            }
            None => Ok((read(), None)),
        };
        match layers {
            Ok((effective, managed)) => {
                let user = (!hermes_config::user_config_ignored())
                    .then(load_config_yaml_root)
                    .flatten();
                Self::from_layers(effective, [user, managed])
            }
            Err(problem) => Self {
                plan: Err(format!(
                    "image_gen.xai.storage cannot be read: {problem}. Nothing was sent."
                )),
            },
        }
    }

    /// The storage the effective configuration asks for, unless a layer that
    /// applies is unclear as YAML: the loader reads through JSON, which turns
    /// `.nan` and `.inf` into null, that is, left out.
    fn from_layers(
        effective: Option<serde_json::Value>,
        layers: [Option<serde_yaml::Value>; 2],
    ) -> Self {
        for layer in layers.iter().flatten() {
            let checked = Self::from_image_gen_config(yaml_get(layer, "image_gen"));
            if checked.plan.is_err() {
                return checked;
            }
        }
        let image_gen =
            effective.and_then(|root| serde_yaml::to_value(root.get("image_gen")?).ok());
        Self::from_image_gen_config(image_gen.as_ref())
    }

    fn from_image_gen_config(image_gen: Option<&serde_yaml::Value>) -> Self {
        let storage = image_gen
            .and_then(|section| yaml_get(section, "xai"))
            .and_then(|xai| yaml_get(xai, "storage"))
            .filter(|storage| !storage.is_null());
        if storage.is_some_and(|storage| !storage.is_mapping()) {
            return Self {
                plan: Err("image_gen.xai.storage must be a mapping of enabled, public_url and \
                           expires_after, or left out. Nothing was sent."
                    .to_string()),
            };
        }
        let field = |key| storage.and_then(|storage| yaml_get(storage, key));
        Self {
            plan: xai_storage_plan(
                field("enabled"),
                field("public_url"),
                field("expires_after"),
            ),
        }
    }

    /// The storage to request, `None` when storage is off, or the refusal of
    /// an unclear setting, before anything is sent.
    fn plan(&self) -> Result<Option<&XaiStoragePlan>, ToolError> {
        self.plan
            .as_ref()
            .map(Option::as_ref)
            .map_err(|message| ToolError::ExecutionFailed(message.clone()))
    }
}

impl XaiStoragePlan {
    /// The `storage_options` request field.
    fn request_options(&self) -> Value {
        let stamp = jiff::Timestamp::now().strftime("%Y%m%d-%H%M%S");
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut options = json!({
            "filename": format!("hermes-xai-image-{stamp}-{}.png", &id[..8]),
            "public_url": self.public_url,
        });
        if let Some(seconds) = self.expires_after {
            options["expires_after"] = json!(seconds);
        }
        options
    }

    /// What the request asks xAI to keep: logged before each request and
    /// returned with each stored image.
    fn notice_text(&self) -> String {
        let retention = match self.expires_after {
            Some(seconds) => {
                let days = seconds as f64 / 86_400.0;
                let plural = if days == 1.0 { "" } else { "s" };
                format!("Kept for about {} day{plural}.", short_number(days))
            }
            None => "Kept with no expiry, as `image_gen.xai.storage.expires_after: never` asks."
                .to_string(),
        };
        let (kept, billed, no_link) = if self.public_url {
            (
                "and give it a public link that anyone with the link can open",
                "stored files and public links",
                "`image_gen.xai.storage.public_url: false` for no public link, or ",
            )
        } else {
            (
                "in your xAI file storage, with no public link",
                "stored files",
                "",
            )
        };
        format!(
            "This request asks xAI to keep the image {kept}. {retention} xAI may bill for \
             {billed}. Set {no_link}`image_gen.xai.storage.enabled: false` and restart to \
             stop storing images."
        )
    }
}

fn xai_storage_plan(
    enabled: Option<&serde_yaml::Value>,
    public_url: Option<&serde_yaml::Value>,
    expires_after: Option<&serde_yaml::Value>,
) -> Result<Option<XaiStoragePlan>, String> {
    let public_url = yaml_flag("public_url", public_url)?.unwrap_or(false);
    let enabled = yaml_flag("enabled", enabled)?.unwrap_or(public_url);
    let expires_after = xai_storage_expires_after(expires_after)?;
    if !enabled {
        return Ok(None);
    }
    let expires_after = expires_after.ok_or_else(|| {
        format!(
            "image_gen.xai.storage.expires_after must be set when storage is on: a number of \
             seconds from {XAI_STORAGE_MIN_EXPIRES_AFTER_SECS} (1 hour) to \
             {XAI_STORAGE_MAX_EXPIRES_AFTER_SECS} (30 days), or `never` to keep images with no \
             expiry. Nothing was sent."
        )
    })?;
    Ok(Some(XaiStoragePlan {
        public_url,
        expires_after,
    }))
}

/// A YAML boolean, or one of the words for one; `None` when absent or null.
/// Anything else, numbers included, is refused rather than read as a default.
fn yaml_flag(key: &str, value: Option<&serde_yaml::Value>) -> Result<Option<bool>, String> {
    let word = match value {
        None | Some(serde_yaml::Value::Null) => return Ok(None),
        Some(serde_yaml::Value::Bool(flag)) => return Ok(Some(*flag)),
        Some(serde_yaml::Value::String(text)) => text.trim().to_lowercase(),
        Some(_) => String::new(),
    };
    match word.as_str() {
        "true" | "yes" | "on" | "enabled" => Ok(Some(true)),
        "false" | "no" | "off" | "disabled" => Ok(Some(false)),
        _ => Err(format!(
            "image_gen.xai.storage.{key} must be true or false (yes/no, on/off and \
             enabled/disabled also work), or left out. Nothing was sent."
        )),
    }
}

/// `None` when absent or null, `Some(None)` for exactly `never`, else whole
/// seconds within xAI's range: a YAML integer, or the same digits quoted with
/// no sign, spaces or leading zero. Anything else is refused, not replaced by
/// a default or clamped into range.
fn xai_storage_expires_after(
    value: Option<&serde_yaml::Value>,
) -> Result<Option<Option<u64>>, String> {
    let seconds = match value {
        None | Some(serde_yaml::Value::Null) => return Ok(None),
        Some(serde_yaml::Value::String(text)) if text == "never" => return Ok(Some(None)),
        Some(serde_yaml::Value::Number(number)) => number.as_u64(),
        Some(serde_yaml::Value::String(text))
            if !text.starts_with('0') && text.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            text.parse().ok()
        }
        Some(_) => None,
    };
    match seconds {
        Some(seconds)
            if (XAI_STORAGE_MIN_EXPIRES_AFTER_SECS..=XAI_STORAGE_MAX_EXPIRES_AFTER_SECS)
                .contains(&seconds) =>
        {
            Ok(Some(Some(seconds)))
        }
        _ => Err(format!(
            "image_gen.xai.storage.expires_after must be a whole number of seconds from \
             {XAI_STORAGE_MIN_EXPIRES_AFTER_SECS} (1 hour) to {XAI_STORAGE_MAX_EXPIRES_AFTER_SECS} \
             (30 days), with no sign, spaces or decimal point, or exactly `never` to keep images \
             with no expiry. Nothing was sent."
        )),
    }
}

/// Python's `{:g}` for a day count between 1 hour and 30 days: 6 significant
/// digits, trailing zeros dropped.
fn short_number(value: f64) -> String {
    let decimals = (5 - value.log10().floor() as i32).max(0) as usize;
    format!("{value:.decimals$}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}
