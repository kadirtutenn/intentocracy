//! The control plane as a launchd-style foreground process: `intentocracyd` serves on INTENTOCRACY_HOST:INTENTOCRACY_PORT
//! (default 127.0.0.1:7341) until it is killed, exactly like `intentocracy daemon run` in Python. The CLI (U9) wraps this.
fn main() {
    let settings = match intentocracy_core::config::load_settings() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("intentocracyd: {e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = intentocracy_core::daemon::serve(&settings, None, true) {
        eprintln!("intentocracyd: {e}");
        std::process::exit(1);
    }
}
