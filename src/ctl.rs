use std::env;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use crate::socket;

pub fn run(args: Vec<String>) -> i32 {
    let mut socket_override = env::var_os("SRVMAN_SOCKET").map(PathBuf::from);
    let mut words = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--socket" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("srvman ctl: --socket needs a path");
                    return 2;
                };
                socket_override = Some(PathBuf::from(value));
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            word => words.push(word.to_string()),
        }
        index += 1;
    }

    let request = match words.as_slice() {
        [command] if command.as_str() == "list" => "list".to_string(),
        [command, name] if matches!(command.as_str(), "status" | "start" | "stop" | "restart") => {
            format!("{command} {name}")
        }
        _ => {
            print_usage();
            return 2;
        }
    };

    let socket_paths = socket_override.map_or_else(socket::candidates, |path| vec![path]);
    let mut stream = match connect_first(&socket_paths) {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("srvman ctl: {error}");
            return 1;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    if let Err(error) = writeln!(stream, "{request}") {
        eprintln!("srvman ctl: write failed: {error}");
        return 1;
    }
    let _ = stream.flush();

    let mut response = String::new();
    if let Err(error) = stream.read_to_string(&mut response) {
        eprintln!("srvman ctl: read failed: {error}");
        return 1;
    }
    let value: Value = match serde_json::from_str(&response) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("srvman ctl: invalid response: {error}");
            return 1;
        }
    };
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        if let Some(data) = value.get("data") {
            match serde_json::to_string_pretty(data) {
                Ok(text) => println!("{text}"),
                Err(_) => println!("{data}"),
            }
        }
        0
    } else {
        eprintln!(
            "{}",
            value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("request failed")
        );
        1
    }
}

fn connect_first(paths: &[PathBuf]) -> Result<UnixStream, String> {
    let mut errors = Vec::new();
    for path in paths {
        match UnixStream::connect(path) {
            Ok(stream) => return Ok(stream),
            Err(error) => errors.push(format!("{}: {error}", path.display())),
        }
    }
    let message = if errors.is_empty() {
        "no socket paths configured".to_string()
    } else {
        format!("cannot connect to any socket ({})", errors.join("; "))
    };
    Err(message)
}

fn print_usage() {
    println!(
        "usage: srvman ctl [--socket PATH] <command> [name]\n\
         \n\
         commands:\n\
           list             list all services\n\
           status NAME      show one service\n\
           start NAME       start a service and its stopped dependencies\n\
           stop NAME        stop a service\n\
           restart NAME     restart a service\n\
         \n\
         default socket: $SRVMAN_SOCKET, else /run/srvman.sock,\n\
         else $XDG_RUNTIME_DIR/srvman.sock"
    );
}
