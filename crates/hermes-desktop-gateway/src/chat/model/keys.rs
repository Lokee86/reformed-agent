//! Runtime key-override tracking and `.env` snapshot readers for `chat::model`.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use hermes_config::loader::{
    dotenv_assignment, env_name_key, env_value_round_trips, managed_config_skipped, strip_quotes,
};
use hermes_config::managed_config::managed_config_yaml;

/// The project `.env`'s folder: the working folder, as start-up reads it.
pub(super) const PROJECT: &str = "";

/// Key variables changed since start-up by `model.save_key`, `model.disconnect` or
/// `reload.env`, names as [`env_name_key`] gives them; `None` for a removed one. A turn and the
/// picker read these before the process environment, which only start-up sets.
#[derive(Default)]
pub(in crate::chat) struct Keys {
    pub(super) changed: Mutex<HashMap<String, Option<String>>>,
    /// The names this gateway has seen in the home `.env` (at start-up, on a save or a reload),
    /// as [`env_name_key`] gives them. Not the project `.env`: a reload reads that one only to
    /// fill gaps, so a key it holds may be missing from what a reload reads.
    pub(super) from_file: Mutex<BTreeSet<String>>,
    /// The names in the home `.env` at start-up, as [`env_name_key`] gives them.
    pub(super) started_in_home_file: BTreeSet<String>,
    /// The names in the project `.env` (the working folder's) at start-up, likewise.
    pub(super) started_in_project_file: BTreeSet<String>,
    /// Each provider entry's `api_key` as `config.yaml` writes it (trimmed, not empty), read
    /// from the file at start-up, before start-up expands it or sets it from the environment.
    pub(super) config_keys: HashMap<String, String>,
    /// Whether start-up skipped the managed `config.yaml` ([`managed_config_skipped`]), read
    /// once here: a later load in the process, such as a turn's, overwrites the loader's record.
    pub(super) managed_config_skipped: bool,
}

/// The assignments in `dir`'s `.env` as start-up's fill-only project read takes them (the
/// first of 2 lines), names as [`env_name_key`] gives them: none for a missing file, `None`
/// for one that cannot be read.
pub(super) fn env_file_values(dir: &Path) -> Option<HashMap<String, String>> {
    match std::fs::read_to_string(dir.join(".env")) {
        Ok(contents) => {
            let mut values = HashMap::new();
            for (name, value) in contents.lines().filter_map(dotenv_assignment) {
                values
                    .entry(env_name_key(name))
                    .or_insert_with(|| strip_quotes(value.trim()).to_string());
            }
            Some(values)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(HashMap::new()),
        Err(_) => None,
    }
}

/// The keys `dir`'s managed `config.yaml` sets as it now stands, read once: each provider entry's
/// name, `api_key` (trimmed, expanded) and `api_key_env` (trimmed, not empty). `None` when it does
/// not load for a key change: one [`managed_config_yaml`] refuses, or one naming a provider
/// (`llm_providers`) when start-up skipped the file (`skipped`), whose keys are back once it is
/// repaired.
pub(super) fn managed_config_keys(
    dir: &Path,
    skipped: bool,
) -> Option<Vec<(String, String, Option<String>)>> {
    let Some(overlay) = managed_config_yaml(dir).ok()? else {
        return Some(Vec::new());
    };
    let Some(providers) = overlay.get("llm_providers") else {
        return Some(Vec::new());
    };
    if skipped {
        return None;
    }
    let entries = providers.as_mapping().into_iter().flatten();
    Some(
        entries
            .filter_map(|(name, entry)| {
                let field = |name: &str| entry.get(name).and_then(|v| v.as_str()).map(str::trim);
                let env = field("api_key_env").filter(|env| !env.is_empty());
                Some((
                    name.as_str()?.to_string(),
                    field("api_key").unwrap_or_default().to_string(),
                    env.map(str::to_string),
                ))
            })
            .collect(),
    )
}

/// `var`'s value in the process environment, if set and not blank.
pub(super) fn env_value(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.trim().is_empty())
}

/// The names in `home`'s `.env`, as [`env_file_values`] gives them.
pub(super) fn home_env_names(home: &Path) -> Option<BTreeSet<String>> {
    env_file_values(home).map(|values| values.into_keys().collect())
}

/// Each provider entry's `api_key` text in `dir`'s `config.yaml`, unexpanded; none when the
/// file cannot be read.
pub(super) fn config_keys(dir: &Path) -> HashMap<String, String> {
    let config = hermes_config::load_user_config_file(&dir.join("config.yaml"));
    let providers = config
        .map(|config| config.llm_providers)
        .unwrap_or_default();
    providers
        .into_iter()
        .filter_map(|(name, provider)| {
            let key = provider.api_key?.trim().to_string();
            (!key.is_empty()).then_some((name, key))
        })
        .collect()
}

impl Keys {
    /// No changes yet; the names in `home`'s `.env` as it stands.
    pub(in crate::chat) fn at_start_up(home: &Path) -> Self {
        let names = home_env_names(home).unwrap_or_default();
        Self {
            changed: Mutex::default(),
            from_file: Mutex::new(names.clone()),
            started_in_home_file: names,
            started_in_project_file: home_env_names(Path::new(PROJECT)).unwrap_or_default(),
            config_keys: config_keys(home),
            managed_config_skipped: managed_config_skipped(),
        }
    }

    /// Provider entry `name`'s `api_key` as `config.yaml` writes it, if it does.
    pub(super) fn config_key(&self, name: &str) -> Option<&str> {
        self.config_keys.get(name).map(String::as_str)
    }

    /// The changes made so far and the `config.yaml` keys, for one turn to read one generation
    /// of keys whilst a save, a disconnect or a reload goes on.
    pub(super) fn snapshot(&self) -> Self {
        Self {
            changed: Mutex::new(self.lock().clone()),
            config_keys: self.config_keys.clone(),
            ..Self::default()
        }
    }

    fn names_from_file(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.from_file.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records `names` as seen in the home `.env`.
    pub(super) fn saw_in_home_file(&self, names: impl IntoIterator<Item = String>) {
        self.names_from_file().extend(names);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Option<String>>> {
        // A map updated one entry at a time: a poisoned lock is still safe to use.
        self.changed.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether this gateway has seen `var` in the home `.env`.
    pub(super) fn came_from_home_file(&self, var: &str) -> bool {
        self.names_from_file().contains(&env_name_key(var))
    }

    /// `var`'s value now, if set and not blank: a change since start-up, else the environment's.
    pub(super) fn value(&self, var: &str) -> Option<String> {
        match self.lock().get(&env_name_key(var)) {
            Some(changed) => changed.clone().filter(|v| !v.trim().is_empty()),
            None => env_value(var),
        }
    }

    /// Whether `var` was changed since start-up.
    pub(super) fn changed(&self, var: &str) -> bool {
        self.lock().contains_key(&env_name_key(var))
    }

    /// Sets `var` to `value` (`None` removes it); whether its value changed.
    pub(super) fn set(&self, var: &str, value: Option<String>) -> bool {
        let value = value.filter(|v| !v.trim().is_empty());
        let changed = self.value(var) != value;
        self.lock().insert(env_name_key(var), value);
        changed
    }

    /// Drops `var`'s value from the home `.env`, whose line is gone, as a fresh start would
    /// read it: the shell's start-up value when the shell set it, else the project `.env`'s
    /// value now (`project`, `None` when it cannot be read; start-up's project value when it
    /// cannot be read or its value would not read back as itself), else removed. A disconnect
    /// stays. Whether its value changed.
    pub(super) fn drop_home_value(
        &self,
        var: &str,
        project: Option<&HashMap<String, String>>,
    ) -> bool {
        let key = env_name_key(var);
        if matches!(self.lock().get(&key), Some(None)) {
            return false;
        }
        let in_project = self.started_in_project_file.contains(&key);
        let in_home = self.started_in_home_file.contains(&key);
        if !in_project && !in_home && std::env::var_os(var).is_some() {
            return self.back_to_start_up(var);
        }
        match project.map(|values| values.get(&key)) {
            Some(Some(value)) if env_value_round_trips(var, value) => {
                self.set(var, Some(value.clone()))
            }
            Some(None) => self.set(var, None),
            _ if in_project && !in_home => self.back_to_start_up(var),
            _ => self.set(var, None),
        }
    }

    /// Forgets `var`'s change, so its start-up value applies; whether its value changed.
    fn back_to_start_up(&self, var: &str) -> bool {
        let before = self.value(var);
        self.lock().remove(&env_name_key(var));
        self.value(var) != before
    }
}

/// Held across each `.env` change in this process, so 2 key methods at once cannot lose one's
/// change.
pub(super) fn env_write() -> MutexGuard<'static, ()> {
    static WRITE: Mutex<()> = Mutex::new(());
    WRITE.lock().unwrap_or_else(|e| e.into_inner())
}
