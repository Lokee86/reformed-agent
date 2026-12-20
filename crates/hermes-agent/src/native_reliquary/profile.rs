use hermes_config::loader::atomic_write_owner_only;
use hermes_core::AgentError;
use reliquary_memory::{
    ActivePhyRecall, ConfiguredRuntime, EgoWorkerHandle, Gateway, HostAdmissionAdapter,
    HostCredentialBinding, Instance, OwnerGrant, OwnerId, PhyPerceptionWorker, Phylactery, Rel,
    ReliquaryConfig, TrustedHostAdmission,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, Weak},
};
use uuid::Uuid;

pub(super) const PROFILE_FILE: &str = "reliquary.json";
const DISABLED_MARKER: &str = ".memory_disabled";
const SWITCHBOARD_FILE: &str = "reliquary.cfg";

#[derive(Clone, Default)]
pub enum Caller {
    #[default]
    Local,
    Workspace(String),
    Gateway {
        platform: String,
        conversation: String,
        thread: Option<String>,
        user: String,
        logical_session: String,
        is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    },
    Ineligible,
}

impl Caller {
    pub fn workspace(path: &Path) -> Self {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        Self::Workspace(path.to_string_lossy().into_owned())
    }

    pub(super) fn is_current(&self) -> bool {
        match self {
            Self::Gateway { is_current, .. } => is_current(),
            Self::Ineligible => false,
            _ => true,
        }
    }

    pub(super) fn source_session<'a>(&'a self, host_session: &'a str) -> &'a str {
        match self {
            Self::Gateway {
                logical_session, ..
            } => logical_session,
            _ => host_session,
        }
    }

    fn scope_key(&self, settings: &Settings) -> Option<String> {
        if !self.is_current() {
            return None;
        }
        match self {
            Self::Local => Some("local".into()),
            Self::Workspace(workspace) => {
                let key = format!("workspace:{workspace}");
                Some(if settings.scopes.contains_key(&key) {
                    key
                } else {
                    "local".into()
                })
            }
            Self::Gateway {
                platform,
                conversation,
                thread,
                user,
                logical_session,
                ..
            } => {
                if [platform, conversation, user, logical_session]
                    .iter()
                    .any(|value| value.trim().is_empty())
                {
                    return None;
                }
                let key = serde_json::json!([platform, conversation, thread, user]).to_string();
                let key = format!("gateway:{key}");
                settings.scopes.contains_key(&key).then_some(key)
            }
            Self::Ineligible => None,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OwnerPaths {
    rel: PathBuf,
    phy: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    related_rels: Vec<PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    version: u32,
    pub(super) profile_id: Uuid,
    pub(super) enabled: bool,
    local: OwnerPaths,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    scopes: BTreeMap<String, OwnerPaths>,
    #[serde(default = "enabled_by_default")]
    pub(super) memory_context_enabled: bool,
    #[serde(default)]
    pub(super) ego_enabled: bool,
    #[serde(default)]
    pub(super) phy_perception_enabled: bool,
}

fn enabled_by_default() -> bool {
    true
}

pub(super) fn config_error(error: impl std::fmt::Display) -> AgentError {
    AgentError::Config(format!("Reliquary: {error}"))
}

/// Enroll this profile using the default pair or two explicitly selected owners.
pub fn enroll(home: &Path, rel: Option<PathBuf>, phy: Option<PathBuf>) -> Result<(), AgentError> {
    fs::create_dir_all(home)?;
    let registration = home.join(PROFILE_FILE);
    if registration.try_exists()? {
        let _ = read_settings(home)?;
        return Err(config_error("this profile is already enrolled"));
    }
    let directory = home.join("reliquary");
    fs::create_dir_all(&directory)?;
    let rel = rel.unwrap_or_else(|| directory.join("general.rel"));
    let phy = phy.unwrap_or_else(|| directory.join("active.phy"));
    if rel == phy {
        return Err(config_error("REL and PHY must be separate owner files"));
    }
    if rel.try_exists()? {
        Rel::verify(&rel).map_err(config_error)?;
    } else {
        Rel::create(&rel).map_err(config_error)?;
    }
    if phy.try_exists()? {
        Phylactery::verify(&phy).map_err(config_error)?;
    } else {
        Phylactery::create(&phy).map_err(config_error)?;
    }
    let settings = Settings {
        version: 1,
        profile_id: Uuid::new_v4(),
        enabled: true,
        local: OwnerPaths {
            rel: rel.canonicalize()?,
            phy: phy.canonicalize()?,
            related_rels: Vec::new(),
        },
        scopes: BTreeMap::new(),
        memory_context_enabled: true,
        ego_enabled: false,
        phy_perception_enabled: false,
    };
    let bytes = serde_json::to_vec_pretty(&settings).map_err(config_error)?;
    atomic_write_owner_only(&registration, &bytes).map_err(config_error)
}

/// Whether the profile has opted into native memory; this does not authorize recall.
pub fn enabled_at(home: &Path) -> bool {
    !home.join(DISABLED_MARKER).exists()
        && read_settings(home)
            .is_ok_and(|settings| settings.is_some_and(|(settings, _)| settings.enabled))
}

pub(crate) fn selected_at(home: &Path, caller: &Caller) -> bool {
    !home.join(DISABLED_MARKER).exists()
        && read_settings(home).is_ok_and(|settings| {
            settings.is_some_and(|(settings, _)| {
                settings.enabled && caller.scope_key(&settings).is_some()
            })
        })
}

fn read_settings(home: &Path) -> Result<Option<(Settings, [u8; 32])>, AgentError> {
    let bytes = match fs::read(home.join(PROFILE_FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let settings: Settings = serde_json::from_slice(&bytes).map_err(config_error)?;
    if settings.version != 1
        || settings.profile_id.is_nil()
        || settings.scopes.contains_key("local")
    {
        return Err(config_error("invalid profile registration"));
    }
    Ok(Some((settings, profile_stamp(home, &bytes)?)))
}

fn profile_stamp(home: &Path, registry: &[u8]) -> Result<[u8; 32], AgentError> {
    let mut digest = Sha256::new();
    digest.update(Sha256::digest(registry));
    match fs::read(home.join(SWITCHBOARD_FILE)) {
        Ok(routes) => digest.update(Sha256::digest(routes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(digest.finalize().into())
}

pub(super) struct Scope {
    pub key: String,
    pub instance: Instance,
    pub rel: OwnerId,
    pub phy: OwnerId,
    pub active_phy: ActivePhyRecall,
    pub related: Vec<OwnerId>,
    pub rel_labels: BTreeMap<OwnerId, String>,
}

pub(super) struct Profile {
    pub home: PathBuf,
    pub settings: Settings,
    stamp: [u8; 32],
    scopes: BTreeMap<String, Arc<Scope>>,
    pub runtime: Option<Arc<ConfiguredRuntime>>,
    pub writer: Mutex<()>,
    pub admission: HostAdmissionAdapter,
    _ego: Vec<EgoWorkerHandle>,
    _phy_perception: Vec<PhyPerceptionWorker>,
    _gateway: Gateway,
    // Last so a new mount waits for the gateway and all its file leases.
    _registration: Registration,
}

static PROFILES: Mutex<BTreeMap<PathBuf, Weak<Profile>>> = Mutex::new(BTreeMap::new());
static UNMOUNTED: Condvar = Condvar::new();

struct Registration(PathBuf);

impl Drop for Registration {
    fn drop(&mut self) {
        if let Ok(mut profiles) = PROFILES.lock() {
            profiles.remove(&self.0);
        }
        UNMOUNTED.notify_all();
    }
}

impl Profile {
    pub(super) fn load(
        home: &Path,
        capture_enabled: bool,
    ) -> Result<Option<Arc<Self>>, AgentError> {
        Self::load_with_runtime(home, capture_enabled, None)
    }

    pub(super) fn load_with_runtime(
        home: &Path,
        capture_enabled: bool,
        runtime: Option<Arc<ConfiguredRuntime>>,
    ) -> Result<Option<Arc<Self>>, AgentError> {
        loop {
            let Some((settings, stamp)) = read_settings(home)? else {
                return Ok(None);
            };
            if capture_enabled && (!settings.enabled || home.join(DISABLED_MARKER).try_exists()?) {
                return Ok(None);
            }
            let home = home.canonicalize()?;
            let unavailable = |_| config_error("profile runtime is unavailable");
            let mut profiles = PROFILES.lock().map_err(unavailable)?;
            let Some(mounted) = profiles.get(&home) else {
                let opened = Arc::new(Self::open(home.clone(), settings, stamp, runtime)?);
                profiles.insert(home, Arc::downgrade(&opened));
                return Ok(Some(opened));
            };
            let Some(existing) = mounted.upgrade() else {
                // The final Arc is gone, but its destructor may still own the files.
                drop(UNMOUNTED.wait(profiles).map_err(unavailable)?);
                continue;
            };
            drop(profiles);
            if existing.stamp != stamp {
                for scope in existing.scopes.values() {
                    scope.active_phy.invalidate();
                }
                return Err(config_error("profile owners changed while mounted"));
            }
            return Ok(Some(existing));
        }
    }

    fn open(
        home: PathBuf,
        settings: Settings,
        stamp: [u8; 32],
        runtime: Option<Arc<ConfiguredRuntime>>,
    ) -> Result<Self, AgentError> {
        let gateway = Gateway::new();
        let paths = std::iter::once(("local", &settings.local)).chain(
            settings
                .scopes
                .iter()
                .map(|(key, paths)| (key.as_str(), paths)),
        );
        let mut scopes = BTreeMap::new();
        let mut credentials = Vec::new();
        let mut mounted: BTreeMap<PathBuf, (bool, OwnerId)> = BTreeMap::new();
        for (_, paths) in paths.clone() {
            for (path, is_rel) in [(&paths.rel, true), (&paths.phy, false)] {
                let path = absolute_owner(&home, path)?;
                match mounted.entry(path.clone()) {
                    std::collections::btree_map::Entry::Occupied(entry) => {
                        if entry.get().0 != is_rel {
                            return Err(config_error("REL and PHY must be separate owner files"));
                        }
                    }
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let owner = if is_rel {
                            gateway.mount_rel(&Rel::open(&path).map_err(config_error)?, true)
                        } else {
                            gateway.mount_phylactery(
                                &Phylactery::open(&path).map_err(config_error)?,
                                true,
                            )
                        }
                        .map_err(config_error)?;
                        entry.insert((is_rel, owner));
                    }
                }
            }
        }
        for (key, paths) in paths {
            let rel = mounted[&absolute_owner(&home, &paths.rel)?].1;
            let phy = mounted[&absolute_owner(&home, &paths.phy)?].1;
            let mut related = Vec::new();
            let mut labels = BTreeMap::from([(rel, owner_label(&paths.rel))]);
            for path in &paths.related_rels {
                let path = absolute_owner(&home, path)?;
                let owner = match mounted.get(&path).copied() {
                    Some((true, owner)) => owner,
                    Some((false, _)) => return Err(config_error("a related owner must be a REL")),
                    None => {
                        let owner = gateway
                            .mount_rel(&Rel::open(&path).map_err(config_error)?, false)
                            .map_err(config_error)?;
                        mounted.insert(path.clone(), (true, owner));
                        owner
                    }
                };
                if owner != rel && !related.contains(&owner) {
                    related.push(owner);
                    labels.insert(owner, owner_label(&path));
                }
            }
            let token = format!("{}{}", Uuid::new_v4(), Uuid::new_v4());
            let principal = principal(&settings.profile_id.to_string(), key);
            let grants = [
                OwnerGrant::OperateRel(rel),
                OwnerGrant::OperatePhylactery(phy),
            ]
            .into_iter()
            .chain(related.iter().copied().map(OwnerGrant::ViewRel));
            credentials.push(HostCredentialBinding::new(principal, &token, grants));
            scopes.insert(key.to_owned(), (rel, phy, related, labels, token));
        }
        let (admission, _) = TrustedHostAdmission::new(credentials)
            .install(&gateway)
            .map_err(config_error)?;
        let scopes = scopes
            .into_iter()
            .map(|(key, (rel, phy, related, labels, token))| {
                let instance = admission.authenticate(&token).map_err(config_error)?;
                Ok((
                    key.clone(),
                    Arc::new(Scope {
                        key,
                        instance,
                        rel,
                        phy,
                        active_phy: ActivePhyRecall::new(phy),
                        related,
                        rel_labels: labels,
                    }),
                ))
            })
            .collect::<Result<BTreeMap<_, _>, AgentError>>()?;

        let config = home.join(SWITCHBOARD_FILE);
        let runtime = if runtime.is_some() {
            runtime
        } else if config.try_exists()? {
            match ReliquaryConfig::open(config).and_then(|config| config.configured_runtime()) {
                Ok(runtime) => Some(Arc::new(runtime)),
                Err(_) => {
                    tracing::warn!("Reliquary Switchboard routes are unavailable");
                    None
                }
            }
        } else {
            None
        };
        gateway
            .set_runtime(runtime.as_deref())
            .map_err(config_error)?;
        let mut workers = Vec::new();
        let mut perceptions = Vec::new();
        if settings.enabled && !home.join(DISABLED_MARKER).exists() {
            let mut active_phys = std::collections::BTreeSet::new();
            for scope in scopes.values() {
                if !active_phys.insert(scope.phy) {
                    continue;
                }
                if let Some(runtime) = &runtime {
                    if settings.ego_enabled {
                        let owners: Vec<_> =
                            scope.related.iter().copied().chain([scope.rel]).collect();
                        match scope.instance.start_ego_worker(
                            scope.phy,
                            &owners,
                            &home.join("reliquary"),
                            runtime,
                            |text| (text.len() as u64).div_ceil(4),
                        ) {
                            Ok(worker) => workers.push(worker),
                            Err(error) => {
                                tracing::debug!(%error, "Reliquary Ego worker unavailable")
                            }
                        }
                    }
                    if settings.phy_perception_enabled {
                        match scope.instance.start_phy_perception(scope.phy) {
                            Ok(worker) => perceptions.push(worker),
                            Err(error) => {
                                tracing::debug!(%error, "Reliquary PHY Perception unavailable")
                            }
                        }
                    }
                }
            }
        }
        Ok(Self {
            _registration: Registration(home.clone()),
            home,
            settings,
            stamp,
            scopes,
            runtime,
            writer: Mutex::new(()),
            admission,
            _ego: workers,
            _phy_perception: perceptions,
            _gateway: gateway,
        })
    }

    pub(super) fn check_current(&self) -> Result<(), AgentError> {
        let registry = fs::read(self.home.join(PROFILE_FILE))?;
        let digest = profile_stamp(&self.home, &registry)?;
        if self.stamp != digest {
            for scope in self.scopes.values() {
                scope.active_phy.invalidate();
            }
            return Err(config_error(
                "profile authority changed during the operation",
            ));
        }
        Ok(())
    }

    pub(super) fn capture_enabled(&self) -> bool {
        self.settings.enabled && !self.home.join(DISABLED_MARKER).exists()
    }

    pub(super) fn admit(&self, caller: &Caller) -> Option<Arc<Scope>> {
        caller
            .scope_key(&self.settings)
            .and_then(|key| self.scope(&key))
    }

    pub(super) fn scope(&self, key: &str) -> Option<Arc<Scope>> {
        self.scopes.get(key).cloned()
    }
}

fn owner_label(path: &Path) -> String {
    path.file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("REL")
        .to_owned()
}

fn absolute_owner(home: &Path, path: &Path) -> Result<PathBuf, AgentError> {
    Ok(home.join(path).canonicalize()?)
}

pub(super) fn principal(profile: &str, scope: &str) -> String {
    format!("reformed:{profile}:{:x}", Sha256::digest(scope.as_bytes()))
}

#[test]
fn native_reliquary_starts_optional_workers_once_per_shared_phy() {
    use serde_json::{json, Value};

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    enroll(home, None, None).unwrap();
    let path = home.join("reliquary.json");
    let mut settings: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    settings["scopes"] = json!({"workspace:shared": settings["local"].clone()});
    settings["ego_enabled"] = json!(true);
    settings["phy_perception_enabled"] = json!(true);
    std::fs::write(path, settings.to_string()).unwrap();
    let profile = Profile::load_with_runtime(home, true, Some(super::tests::runtime()))
        .unwrap()
        .unwrap();
    let local = profile.scope("local").unwrap();
    assert_eq!(profile.scope("workspace:shared").unwrap().phy, local.phy);
    assert_eq!(profile._ego.len(), 1);
    assert_eq!(profile._phy_perception.len(), 1);
}
