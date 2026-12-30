mod desktop;
mod mcp;
mod paths;
mod permissions;
mod server;
mod tools;
mod ui;

use std::{io::ErrorKind, process::ExitCode, sync::Arc};

use ladder_policy::{Gate, TrustStore};
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

/// Apps allowed to take the Controller role, if signed with our certificate.
const ALLOWED_HOSTS: &[&str] = &["com.byteboy.dozer"];

fn is_allowed_host(stream: &std::os::unix::net::UnixStream) -> bool {
    ALLOWED_HOSTS
        .iter()
        .any(|id| ladder_codesign::verify_peer(stream, id).is_ok())
}

fn serve() -> Result<(), String> {
    let dir = paths::state_dir().map_err(|e| e.to_string())?;
    let instance = match paths::prepare_socket(&dir.join("helper.sock")) {
        Ok(instance) => instance,
        Err(error) if error.kind() == ErrorKind::AddrInUse => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let mtm = MainThreadMarker::new().ok_or("serve must run on the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    // AppKit keeps the main thread; the daemon runs on the runtime's threads.
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let _guard = runtime.enter();
    let gate = Gate::new(
        TrustStore::load(dir.join("trust.json")),
        ui::approval::AppKitApprover::default(),
    );
    let helper = Arc::new(
        server::Helper::new(desktop::CuaDesktop::new()?, gate, is_allowed_host)
            .remember_stop_in(dir.join("stopped")),
    );
    let listener = instance.listener.try_clone().map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let listener = tokio::net::UnixListener::from_std(listener).map_err(|e| e.to_string())?;
    let _menu = ui::menu::install(mtm, helper.clone());
    runtime.spawn(server::run(listener, helper));
    app.run();
    Ok(())
}

/// Shows the confirmation window for a made-up app and prints the answer.
/// Grants nothing; for checking the window by hand (debug builds only).
#[cfg(debug_assertions)]
fn approval_demo() -> Result<(), String> {
    use ladder_policy::{AppIdentity, ApprovalAsk, Approver};
    let mtm = MainThreadMarker::new().ok_or("must run on the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.spawn(async {
        let ask = ApprovalAsk {
            app: AppIdentity {
                bundle_id: Some("com.example.demo".into()),
                signing: "demo".into(),
                name: "演示应用".into(),
            },
            claimed_client: "approval-demo".into(),
            claimed_cwd: None,
        };
        let choice = ui::approval::AppKitApprover::default().ask(ask).await;
        println!("choice: {choice:?}");
        std::process::exit(0);
    });
    app.run();
    Ok(())
}

/// Asks nothing of the system itself; `serve` does that.
fn mcp_proxy() -> Result<(), String> {
    let socket = paths::state_dir()
        .map_err(|e| e.to_string())?
        .join("helper.sock");
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(mcp::run(mcp::Proxy::new(socket, mcp::launch_own_bundle)))
}

fn main() -> ExitCode {
    // Inherited settings could make the driver write screenshots to disk.
    let inherited: Vec<_> = std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| name.to_string_lossy().starts_with("CUA_DRIVER_"))
        .collect();
    for name in inherited {
        // SAFETY: the process is still single-threaded.
        unsafe { std::env::remove_var(name) };
    }
    // The driver must not phone home. Set before any thread exists.
    // SAFETY: the process is still single-threaded.
    unsafe { std::env::set_var("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false") };
    let result = match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(),
        Some("mcp") => mcp_proxy(),
        #[cfg(debug_assertions)]
        Some("approval-demo") => approval_demo(),
        _ => Err("usage: ladder serve | mcp".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ladder: {error}");
            ExitCode::FAILURE
        }
    }
}
