//! The gateway's launchd service (macOS): its labels and the plist `gateway install` writes.

use std::path::Path;

/// The launchd label this binary installs, then the one releases before the rename installed.
pub const GATEWAY_LAUNCHD_LABELS: [&str; 2] = [
    "com.reformed_agent.gateway",
    "com.hermes_agent_ultra.gateway",
];

fn plist_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The plist that runs `exe gateway run` on `home`. It names `home` in `HERMES_HOME`, so the
/// service keeps the home it was installed under whatever a later start would choose.
pub fn gateway_plist(exe: &Path, home: &Path) -> String {
    let logs = home.join("logs");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
  <dict>
    <key>Label</key><string>{label}</string>
    <key>ProgramArguments</key>
    <array>
      <string>{exe}</string>
      <string>gateway</string>
      <string>run</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
      <key>HERMES_HOME</key><string>{home}</string>
    </dict>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>StandardOutPath</key><string>{stdout}</string>
    <key>StandardErrorPath</key><string>{stderr}</string>
  </dict>
</plist>
"#,
        label = GATEWAY_LAUNCHD_LABELS[0],
        exe = plist_path(exe),
        home = plist_path(home),
        stdout = plist_path(&logs.join("gateway-service.log")),
        stderr = plist_path(&logs.join("gateway-service.err.log")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_xml_text_in_every_plist_field() {
        let plist = gateway_plist(Path::new("a<'b\">"), Path::new("R&D"));
        assert!(plist.contains("<string>a&lt;&apos;b&quot;&gt;</string>"));
        assert_eq!(plist.matches("R&amp;D").count(), 3);
        assert!(!plist.contains("R&D"));
    }

    #[test]
    fn the_service_runs_on_the_home_it_was_installed_under() {
        let home = Path::new("/Users/me/work profile");
        let plist = gateway_plist(Path::new("/opt/reformed"), home);
        let environment = "    <key>EnvironmentVariables</key>\n    <dict>\n      \
                           <key>HERMES_HOME</key><string>/Users/me/work profile</string>\n    \
                           </dict>\n";
        assert!(plist.contains(environment), "{plist}");
        let log = |name: &str| {
            format!(
                "<string>{}</string>",
                home.join("logs").join(name).display()
            )
        };
        for line in [
            "<key>Label</key><string>com.reformed_agent.gateway</string>".to_owned(),
            "<string>/opt/reformed</string>\n      <string>gateway</string>\n      <string>run</string>"
                .to_owned(),
            log("gateway-service.log"),
            log("gateway-service.err.log"),
        ] {
            assert!(plist.contains(&line), "{line} in {plist}");
        }
    }
}
