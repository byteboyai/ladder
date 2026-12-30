use crate::AppIdentity;

/// Bundle ids no approval can unlock. Operating them would let an agent press
/// "approve" itself, read secrets, or run arbitrary commands.
const FORBIDDEN: &[&str] = &[
    // System settings, secrets and permission dialogs.
    "com.apple.systempreferences",
    "com.apple.keychainaccess",
    "com.apple.SecurityAgent",
    "com.apple.loginwindow",
    "com.apple.coreautha",
    "com.apple.LocalAuthentication.UIAgent",
    "com.apple.UserNotificationCenter",
    "com.apple.coreservices.uiagent",
    "com.apple.accessibility.universalAccessAuthWarn",
    "com.apple.CoreLocationAgent",
    // Run arbitrary code.
    "com.apple.ScriptEditor2",
    "com.apple.Automator",
    // Terminals and terminal-centred agent shells.
    "com.apple.Terminal",
    "com.googlecode.iterm2",
    "com.googlecode.iterm2.iTermAI",
    "dev.warp.Warp-Stable",
    "com.mitchellh.ghostty",
    "net.kovidgoyal.kitty",
    "org.alacritty",
    "io.alacritty",
    "com.github.wez.wezterm",
    "dev.commandline.waveterm",
    "co.zeit.hyper",
    "org.tabby",
    "com.netcatty.app",
    "app.crynta.terax",
    "com.iamcorey.kooky",
    "com.stablyai.orca",
    // Password managers.
    "com.apple.Passwords",
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.bitwarden.desktop",
    "org.keepassxc.keepassxc",
];

/// Own products: the id itself and everything under it (helper processes).
const FORBIDDEN_FAMILIES: &[&str] = &[
    "com.byteboy.dozer",
    "ai.byteboy.digger",
    "com.byteboy.ladder",
];

pub fn is_forbidden(app: &AppIdentity) -> bool {
    // An app that cannot be named cannot be judged.
    let Some(id) = app.bundle_id.as_deref() else {
        return true;
    };
    let id = id.to_ascii_lowercase();
    FORBIDDEN.iter().any(|f| f.eq_ignore_ascii_case(&id))
        || FORBIDDEN_FAMILIES.iter().any(|f| {
            id.strip_prefix(f)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app;

    #[test]
    fn forbids_terminals_password_managers_system_settings_dozer_and_self() {
        for id in [
            "com.apple.Terminal",
            "com.googlecode.iterm2",
            "com.googlecode.iterm2.iTermAI",
            "com.stablyai.orca",
            "com.apple.systempreferences",
            "com.apple.keychainaccess",
            "com.apple.SecurityAgent",
            "com.apple.ScriptEditor2",
            "com.1password.1password",
            "com.byteboy.dozer",
            "com.byteboy.dozer.cef-helper.gpu",
            "com.byteboy.ladder",
            "ai.byteboy.digger",
            "COM.APPLE.TERMINAL",
        ] {
            assert!(is_forbidden(&app(id, "s")), "{id}");
        }
        let mut nameless = app("x", "s");
        nameless.bundle_id = None;
        assert!(is_forbidden(&nameless));
    }

    #[test]
    fn allows_ordinary_apps_including_look_alike_ids() {
        for id in [
            "com.apple.TextEdit",
            "com.byteboy.dozerfan",
            "com.apple.dt.Devices",
        ] {
            assert!(!is_forbidden(&app(id, "s")), "{id}");
        }
    }

    #[test]
    fn forbids_the_system_dialogs_that_can_show_up_as_modal_windows() {
        for id in [
            "com.apple.coreservices.uiagent",
            "com.apple.accessibility.universalAccessAuthWarn",
            "com.apple.CoreLocationAgent",
        ] {
            assert!(is_forbidden(&app(id, "s")), "{id}");
        }
    }
}
