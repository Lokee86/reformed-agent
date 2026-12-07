/// The launchd service `gateway status`, `stop` and `uninstall` act on, and what `install`
/// does, for each selected home and each set of installed plists. The earlier release's service
/// runs on the earlier home, so only that home acts on it or refuses a second service beside
/// it; from any other home it is never chosen, and choosing touches no plist.
#[test]
fn the_gateway_launchd_service_follows_the_selected_home() {
    const OWN: &str = "com.reformed_agent.gateway";
    const EARLIER: &str = "com.hermes_agent_ultra.gateway";
    // (selected home, installed plists, label status/stop/uninstall act on, install refuses)
    type Row = (&'static str, &'static [&'static str], &'static str, bool);
    let rows: [Row; 10] = [
        ("earlier", &[], OWN, false),
        ("earlier", &[OWN], OWN, false),
        ("earlier", &[EARLIER], EARLIER, true),
        ("earlier", &[OWN, EARLIER], OWN, true),
        ("earlier spelt with a trailing separator", &[EARLIER], EARLIER, true),
        ("own", &[], OWN, false),
        ("own", &[OWN], OWN, false),
        ("own", &[EARLIER], OWN, false),
        ("own", &[OWN, EARLIER], OWN, false),
        ("a profile inside the earlier home", &[EARLIER], OWN, false),
    ];
    let linked: &[Row] = if cfg!(unix) {
        &[("a link to the earlier home", &[EARLIER], EARLIER, true)]
    } else {
        &[]
    };
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (home, installed, want_label, want_refusal) in rows.into_iter().chain(linked.iter().copied()) {
        let root = tempfile::tempdir().expect("tempdir");
        let agents = root.path().join("LaunchAgents");
        let earlier_home = root.path().join(".hermes-agent-ultra");
        std::fs::create_dir_all(earlier_home.join("profiles/work")).unwrap();
        std::fs::create_dir_all(&agents).unwrap();
        let selected = match home {
            "earlier" => earlier_home.clone(),
            "earlier spelt with a trailing separator" => {
                PathBuf::from(format!("{}{}", earlier_home.display(), std::path::MAIN_SEPARATOR))
            }
            "own" => root.path().join(".reformed-agent"),
            "a profile inside the earlier home" => earlier_home.join("profiles/work"),
            _ => {
                let link = root.path().join("linked");
                #[cfg(unix)]
                std::os::unix::fs::symlink(&earlier_home, &link).unwrap();
                link
            }
        };
        let plist = |label: &str| agents.join(format!("{label}.plist"));
        for label in installed {
            std::fs::write(plist(label), label).unwrap();
        }
        let refusal_names_earlier = |e: String| e.contains(&plist(EARLIER).display().to_string());
        got.push((
            home,
            installed,
            installed_gateway_launchd(&agents, &selected, &earlier_home),
            gateway_launchd_install_plist(&agents, &selected, &earlier_home).map_err(refusal_names_earlier),
            [OWN, EARLIER].map(|label| std::fs::read_to_string(plist(label)).ok()),
        ));
        want.push((
            home,
            installed,
            (plist(want_label), want_label),
            if want_refusal { Err(true) } else { Ok(plist(OWN)) },
            [OWN, EARLIER].map(|label| installed.contains(&label).then(|| label.to_string())),
        ));
    }
    assert_eq!(got, want);
}
