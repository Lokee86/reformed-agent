//! Thin binary entrypoint: parses CLI flags before Tauri initializes GTK or WebView2.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use reformed_desktop_tauri::LaunchPlan;
use reformed_desktop_tauri::ipc;
use reformed_desktop_tauri::owned;
use reformed_desktop_tauri::prepare_launch;
use reformed_desktop_tauri::state::select_home_override;

fn main() -> ExitCode {
    let env_home = select_home_override(
        env::var_os("HERMES_HOME"),
        env::var_os("REFORMED_AGENT_HOME"),
        env::var_os("HERMES_AGENT_ULTRA_HOME"),
    );
    let fallback_home = ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(env::var_os)
        .find(|home| !home.is_empty())
        .map(PathBuf::from);

    let args: Vec<_> = env::args_os().collect();
    let (state, _lock) = match prepare_launch(&args, env_home, fallback_home) {
        Ok(LaunchPlan::DisplayAndExit(output)) => {
            print!("{output}");
            return ExitCode::SUCCESS;
        }
        Ok(LaunchPlan::Launch { state, lock }) => (state, lock),
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(err.exit_code());
        }
    };

    let app = match ipc::configure_builder(tauri::Builder::default(), state)
        .setup(|app| {
            owned::start_owned_for_app(app.handle());
            Ok(())
        })
        .build(tauri::generate_context!())
    {
        Ok(app) => app,
        Err(err) => {
            eprintln!("Couldn't open the window: {err}");
            return ExitCode::FAILURE;
        }
    };

    app.run(|app_handle, event| {
        if matches!(event, tauri::RunEvent::Exit) {
            owned::shutdown(app_handle);
        }
    });
    ExitCode::SUCCESS
}
