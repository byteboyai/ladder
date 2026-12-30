mod desktop;
mod paths;
mod permissions;
mod server;
mod tools;

use std::{io::ErrorKind, process::ExitCode, sync::Arc};

use ladder_policy::{ApprovalAsk, ApprovalChoice, Approver, Gate, TrustStore};

/// Apps allowed to take the Controller role, if signed with our certificate.
const ALLOWED_HOSTS: &[&str] = &["com.byteboy.dozer"];

/// Stands in until the confirmation window exists: nothing gets approved.
struct DenyAll;

impl Approver for DenyAll {
    async fn ask(&self, _ask: ApprovalAsk) -> ApprovalChoice {
        ApprovalChoice::Deny
    }
}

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
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let gate = Gate::new(TrustStore::load(dir.join("trust.json")), DenyAll);
        let helper = server::Helper::new(desktop::CuaDesktop::new()?, gate, is_allowed_host);
        let listener = instance.listener.try_clone().map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let listener = tokio::net::UnixListener::from_std(listener).map_err(|e| e.to_string())?;
        server::run(listener, Arc::new(helper)).await;
        Ok(())
    })
}

fn main() -> ExitCode {
    // The driver must not phone home. Set before any thread exists.
    // SAFETY: the process is still single-threaded.
    unsafe { std::env::set_var("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false") };
    let result = match std::env::args().nth(1).as_deref() {
        Some("serve") => serve(),
        _ => Err("usage: ladder serve".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ladder: {error}");
            ExitCode::FAILURE
        }
    }
}
