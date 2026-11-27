use std::env;
use std::path::PathBuf;

/// Socket paths to try, in order, when none was given explicitly.
pub fn candidates() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from("/run/srvman.sock")];
    if let Some(dir) = env::var_os("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            let path = PathBuf::from(dir).join("srvman.sock");
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}
