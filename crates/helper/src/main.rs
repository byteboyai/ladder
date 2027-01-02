mod act;
mod actions;
mod activity;
mod capture;
mod desktop;
mod focus;
mod identity_cache;
mod journal;
mod mcp;
mod origin;
mod paths;
mod permissions;
mod publish;
mod server;
mod tools;
mod tree;
mod ui;

use std::{io::ErrorKind, process::ExitCode, sync::Arc};

use ladder_policy::Gate;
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
    journal::init(dir.join("logs/helper.log"));
    journal::record(concat!("started version ", env!("CARGO_PKG_VERSION")));
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    let _guard = runtime.enter();
    let gate = Gate::new(ui::approval::AppKitApprover::default());
    let helper = Arc::new(
        server::Helper::new(
            desktop::CuaDesktop::new()?,
            gate,
            is_allowed_host,
            Arc::new(capture::ScreenCapture),
        )
        .remember_stop_in(dir.join("stopped"))
        .quit_with(|| {
            journal::record("quit, asked by the host");
            std::process::exit(0);
        }),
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
            access: ladder_policy::Access::Operate,
            app: AppIdentity {
                bundle_id: Some("com.example.demo".into()),
                signing: "demo".into(),
                name: "演示应用".into(),
            },
            claimed_client: "approval-demo".into(),
            host_alias: None,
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

const USAGE: &str = "usage: ladder serve | mcp";

#[derive(Debug, PartialEq)]
enum Mode {
    Serve,
    Proxy,
    ApprovalDemo,
    Usage,
}

/// Opening the app gives no argument. That only means "serve" when launchd
/// started it: run by hand, the helper would act with the terminal's
/// permissions instead of its own.
fn mode(argument: Option<&str>, in_bundle: bool, parent_pid: u32) -> Mode {
    match argument {
        Some("serve") => Mode::Serve,
        Some("mcp") => Mode::Proxy,
        Some("approval-demo") => Mode::ApprovalDemo,
        None if in_bundle && parent_pid == 1 => Mode::Serve,
        _ => Mode::Usage,
    }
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
    let in_bundle = std::env::current_exe().is_ok_and(|exe| {
        exe.ancestors()
            .any(|p| p.extension().is_some_and(|e| e == "app"))
    });
    let argument = std::env::args().nth(1);
    let result = match mode(
        argument.as_deref(),
        in_bundle,
        std::os::unix::process::parent_id(),
    ) {
        Mode::Serve => serve(),
        Mode::Proxy => mcp_proxy(),
        #[cfg(debug_assertions)]
        Mode::ApprovalDemo => approval_demo(),
        #[cfg(not(debug_assertions))]
        Mode::ApprovalDemo => Err(USAGE.into()),
        Mode::Usage => Err(USAGE.into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            journal::record(&error);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_the_app_starts_the_helper() {
        // launchd (pid 1) is the parent of an app opened from Finder.
        assert_eq!(mode(None, true, 1), Mode::Serve);
        // Run by hand, it would borrow the terminal's permissions.
        assert_eq!(mode(None, true, 500), Mode::Usage);
        assert_eq!(mode(None, false, 1), Mode::Usage);
        assert_eq!(mode(Some("serve"), false, 500), Mode::Serve);
        assert_eq!(mode(Some("mcp"), true, 500), Mode::Proxy);
        assert_eq!(mode(Some("nonsense"), true, 1), Mode::Usage);
    }
}
