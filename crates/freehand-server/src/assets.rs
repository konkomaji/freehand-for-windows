//! Static frontend assets from `assets/web/` embedded into the native Windows binary.

pub fn lookup(path: &str) -> Option<(&'static [u8], &'static str)> {
    match path {
        "/" | "/index.html" => Some((include_bytes!("../../../assets/web/index.html"), "text/html; charset=utf-8")),
        "/app.css" => Some((include_bytes!("../../../assets/web/app.css"), "text/css; charset=utf-8")),
        "/app.js" => Some((include_bytes!("../../../assets/web/app.js"), "text/javascript; charset=utf-8")),
        "/auth.js" => Some((include_bytes!("../../../assets/web/auth.js"), "text/javascript; charset=utf-8")),
        "/favicon.svg" => Some((include_bytes!("../../../assets/web/favicon.svg"), "image/svg+xml")),
        "/file-icons.css" => Some((include_bytes!("../../../assets/web/file-icons.css"), "text/css; charset=utf-8")),
        "/file-icons.js" => Some((include_bytes!("../../../assets/web/file-icons.js"), "text/javascript; charset=utf-8")),
        "/i18n.js" => Some((include_bytes!("../../../assets/web/i18n.js"), "text/javascript; charset=utf-8")),
        "/logo-on-dark.svg" => Some((include_bytes!("../../../assets/web/logo-on-dark.svg"), "image/svg+xml")),
        "/logo-on-light.svg" => Some((include_bytes!("../../../assets/web/logo-on-light.svg"), "image/svg+xml")),
        "/md.js" => Some((include_bytes!("../../../assets/web/md.js"), "text/javascript; charset=utf-8")),
        "/panels.css" => Some((include_bytes!("../../../assets/web/panels.css"), "text/css; charset=utf-8")),
        "/panels.js" => Some((include_bytes!("../../../assets/web/panels.js"), "text/javascript; charset=utf-8")),
        "/pen.js" => Some((include_bytes!("../../../assets/web/pen.js"), "text/javascript; charset=utf-8")),
        "/splash.js" => Some((include_bytes!("../../../assets/web/splash.js"), "text/javascript; charset=utf-8")),
        "/splash.svg" => Some((include_bytes!("../../../assets/web/splash.svg"), "image/svg+xml")),
        "/state.js" => Some((include_bytes!("../../../assets/web/state.js"), "text/javascript; charset=utf-8")),
        "/suggestions.js" => Some((include_bytes!("../../../assets/web/suggestions.js"), "text/javascript; charset=utf-8")),
        "/terminal.js" => Some((include_bytes!("../../../assets/web/terminal.js"), "text/javascript; charset=utf-8")),
        "/timeline.js" => Some((include_bytes!("../../../assets/web/timeline.js"), "text/javascript; charset=utf-8")),
        "/welcome-motion.js" => Some((include_bytes!("../../../assets/web/welcome-motion.js"), "text/javascript; charset=utf-8")),
        "/welcome-tagline.svg" => Some((include_bytes!("../../../assets/web/welcome-tagline.svg"), "image/svg+xml")),
        "/workbench.css" => Some((include_bytes!("../../../assets/web/workbench.css"), "text/css; charset=utf-8")),
        "/workbench.js" => Some((include_bytes!("../../../assets/web/workbench.js"), "text/javascript; charset=utf-8")),
        _ => None,
    }
}
