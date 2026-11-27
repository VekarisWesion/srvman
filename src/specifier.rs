use std::env;
use std::fs;

/// Expand the small, systemd-like specifier set used by service settings.
///
/// Unknown `%x` sequences are kept as-is so shell commands such as
/// `date +%s` continue to work. `%%` produces a literal `%`.
pub fn expand(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            output.push(ch);
            continue;
        }
        match chars.next() {
            Some('%') => output.push('%'),
            Some('h') => output.push_str(&home()),
            Some('u') => output.push_str(&user()),
            Some('U') => output.push_str(&uid()),
            Some('H') => output.push_str(&hostname()),
            Some('t') => output.push_str(&runtime_dir()),
            Some(other) => {
                output.push('%');
                output.push(other);
            }
            None => output.push('%'),
        }
    }
    output
}

fn home() -> String {
    env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| {
            if euid() == 0 {
                "/root".to_string()
            } else {
                "/".to_string()
            }
        })
}

fn user() -> String {
    for key in ["USER", "LOGNAME"] {
        if let Some(value) = env::var_os(key).filter(|value| !value.is_empty()) {
            return value.to_string_lossy().into_owned();
        }
    }
    if euid() == 0 {
        "root".to_string()
    } else {
        euid().to_string()
    }
}

fn uid() -> String {
    euid().to_string()
}

fn hostname() -> String {
    env::var_os("HOSTNAME")
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string_lossy().into_owned())
        .or_else(|| {
            fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "localhost".to_string())
}

fn runtime_dir() -> String {
    env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/run".to_string())
}

fn euid() -> u32 {
    unsafe { libc::geteuid() }
}
