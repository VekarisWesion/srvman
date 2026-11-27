use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::mem;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};

use crate::config::{Command as ServiceCommand, Config, RestartPolicy, ServiceConfig};
use crate::socket;

#[derive(Clone, Copy, Debug)]
enum State {
    Stopped,
    Running { pid: i32 },
    Pending { at: Instant },
}

struct Service {
    config: ServiceConfig,
    state: State,
    stop_requested: bool,
    restart_on_exit: bool,
    stop_deadline: Option<Instant>,
    started_once: bool,
    restarts: u32,
    last_exit: Option<String>,
}

#[derive(Serialize)]
struct ServiceStatus {
    name: String,
    state: &'static str,
    pid: Option<i32>,
    restarts: u32,
    last_exit: Option<String>,
    autostart: bool,
    restart: &'static str,
    pending_in_ms: Option<u64>,
}

struct Signals {
    fd: RawFd,
}

impl Signals {
    fn new() -> io::Result<Self> {
        unsafe {
            let mut mask: libc::sigset_t = mem::zeroed();
            libc::sigemptyset(&mut mask);
            for signal in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGQUIT] {
                libc::sigaddset(&mut mask, signal);
            }
            if libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { fd })
        }
    }

    fn pollfd(&self) -> libc::pollfd {
        libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        }
    }

    fn read(&self) -> io::Result<Vec<i32>> {
        let mut signals = Vec::new();
        loop {
            let mut info: libc::signalfd_siginfo = unsafe { mem::zeroed() };
            let size = mem::size_of::<libc::signalfd_siginfo>();
            let read =
                unsafe { libc::read(self.fd, &mut info as *mut _ as *mut libc::c_void, size) };
            if read < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if read == 0 {
                break;
            }
            signals.push(info.ssi_signo as i32);
        }
        Ok(signals)
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

struct Supervisor {
    services: Vec<Service>,
    index: HashMap<String, usize>,
    by_pid: HashMap<i32, usize>,
    boot_order: Vec<usize>,
    listener: UnixListener,
    signals: Signals,
    socket_path: PathBuf,
    shutting_down: bool,
    shutdown_requested: bool,
}

impl Supervisor {
    fn new(services: Vec<ServiceConfig>, socket_paths: Vec<PathBuf>) -> io::Result<Self> {
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        let (listener, socket_path) = bind_first(&socket_paths)?;
        let signals = Signals::new()?;
        let services = services
            .into_iter()
            .map(|config| Service {
                config,
                state: State::Stopped,
                stop_requested: false,
                restart_on_exit: false,
                stop_deadline: None,
                started_once: false,
                restarts: 0,
                last_exit: None,
            })
            .collect::<Vec<_>>();
        let index = services
            .iter()
            .enumerate()
            .map(|(index, service)| (service.config.name.clone(), index))
            .collect();

        Ok(Self {
            services,
            index,
            by_pid: HashMap::new(),
            boot_order: Vec::new(),
            listener,
            signals,
            socket_path,
            shutting_down: false,
            shutdown_requested: false,
        })
    }

    fn run(&mut self, order: &[usize]) -> i32 {
        println!(
            "[srvman] running as pid {}, socket {}",
            process::id(),
            self.socket_path.display()
        );
        self.boot(order);

        loop {
            self.start_due();
            self.enforce_stop_deadlines();
            let mut fds = [
                self.signals.pollfd(),
                libc::pollfd {
                    fd: self.listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let result = unsafe {
                libc::poll(
                    fds.as_mut_ptr(),
                    fds.len() as libc::nfds_t,
                    self.next_timeout_ms(),
                )
            };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                eprintln!("[srvman] poll failed: {error}");
                return 1;
            }
            if result == 0 {
                continue;
            }

            if fds[0].revents & libc::POLLIN != 0 {
                if let Err(error) = self.handle_signals() {
                    eprintln!("[srvman] signal handling failed: {error}");
                    return 1;
                }
            }
            if fds[1].revents & libc::POLLIN != 0 {
                self.accept_clients();
            }
            if self.shutdown_requested {
                self.shutdown();
                break;
            }
        }

        let _ = fs::remove_file(&self.socket_path);
        println!("[srvman] exited");
        0
    }

    fn boot(&mut self, order: &[usize]) {
        self.boot_order = order.to_vec();
        let now = Instant::now();
        let mut start_at: Vec<Option<Instant>> = vec![None; self.services.len()];
        for &index in order {
            if !self.services[index].config.autostart {
                continue;
            }
            let mut at = now;
            for dependency in &self.services[index].config.depends_on {
                if let Some(&dependency_index) = self.index.get(dependency) {
                    if let Some(dependency_at) = start_at[dependency_index] {
                        at = at.max(dependency_at);
                    }
                }
            }
            let at = at + Duration::from_millis(self.services[index].config.start_delay_ms);
            let delay = at.saturating_duration_since(now).as_millis() as u64;
            start_at[index] = Some(at);
            self.services[index].state = State::Pending { at };
            if delay > 0 {
                println!(
                    "[srvman] {} starts in {delay} ms",
                    self.services[index].config.name
                );
            }
        }
    }

    fn start_due(&mut self) {
        let now = Instant::now();
        let due = self
            .boot_order
            .iter()
            .copied()
            .filter(
                |&index| matches!(self.services[index].state, State::Pending { at } if at <= now),
            )
            .collect::<Vec<_>>();
        for index in due {
            let _ = self.start_direct(index);
        }
    }

    fn enforce_stop_deadlines(&mut self) {
        let now = Instant::now();
        let expired = self
            .services
            .iter()
            .enumerate()
            .filter_map(|(index, service)| {
                let State::Running { pid } = service.state else {
                    return None;
                };
                service
                    .stop_deadline
                    .filter(|deadline| *deadline <= now)
                    .map(|_| (index, pid))
            })
            .collect::<Vec<_>>();
        for (index, pid) in expired {
            self.services[index].stop_deadline = None;
            println!(
                "[srvman] {} did not stop in time, killing",
                self.services[index].config.name
            );
            send_signal(pid, libc::SIGKILL);
        }
    }

    fn next_timeout_ms(&self) -> i32 {
        let now = Instant::now();
        let next = self
            .services
            .iter()
            .filter_map(|service| match service.state {
                State::Pending { at } => Some(at),
                State::Running { .. } => service.stop_deadline,
                State::Stopped => None,
            })
            .min();
        match next {
            Some(at) => at
                .saturating_duration_since(now)
                .as_millis()
                .min(60_000)
                .min(i32::MAX as u128) as i32,
            None => -1,
        }
    }

    fn handle_signals(&mut self) -> io::Result<()> {
        for signal in self.signals.read()? {
            match signal {
                libc::SIGCHLD => self.reap_children(),
                libc::SIGTERM | libc::SIGINT | libc::SIGQUIT => {
                    if !self.shutdown_requested {
                        println!("[srvman] received signal {signal}, shutting down");
                    }
                    self.shutdown_requested = true;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn reap_children(&mut self) {
        loop {
            let mut status: libc::c_int = 0;
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid == 0 {
                break;
            }
            if pid < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let pid = pid as i32;
            let Some(&index) = self.by_pid.get(&pid) else {
                println!("[srvman] reaped orphan pid {pid}");
                continue;
            };
            self.by_pid.remove(&pid);
            send_signal(pid, libc::SIGKILL);

            {
                let service = &mut self.services[index];
                service.state = State::Stopped;
                service.stop_deadline = None;
                service.last_exit = Some(exit_description(status));
            }
            let service = &self.services[index];
            let name = service.config.name.clone();
            let description = service.last_exit.clone().unwrap_or_default();
            let success = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
            let restart_on_exit = service.restart_on_exit;
            let stop_requested = service.stop_requested;
            println!("[srvman] {name} exited ({description})");

            if self.shutting_down {
                continue;
            }
            if restart_on_exit {
                self.services[index].stop_requested = false;
                let _ = self.start_direct(index);
            } else if stop_requested {
                self.services[index].stop_requested = false;
            } else {
                self.schedule_restart(index, success);
            }
        }
    }

    fn schedule_restart(&mut self, index: usize, success: bool) {
        if self.shutting_down {
            self.services[index].state = State::Stopped;
            return;
        }
        let policy = self.services[index].config.restart;
        if policy == RestartPolicy::Always || (policy == RestartPolicy::OnFailure && !success) {
            let delay = self.services[index].config.restart_delay_ms;
            self.services[index].stop_deadline = None;
            self.services[index].state = State::Pending {
                at: Instant::now() + Duration::from_millis(delay),
            };
            println!(
                "[srvman] {} restarts in {delay} ms",
                self.services[index].config.name
            );
        } else {
            self.services[index].state = State::Stopped;
        }
    }

    fn start_with_dependencies(&mut self, index: usize) -> Result<(), String> {
        let dependencies = self.services[index].config.depends_on.clone();
        let mut first_error = None;
        for dependency in dependencies {
            let Some(&dependency_index) = self.index.get(&dependency) else {
                continue;
            };
            if let Err(error) = self.start_direct(dependency_index) {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        match self.start_direct(index) {
            Ok(()) => first_error.map_or(Ok(()), Err),
            Err(error) => Err(error),
        }
    }

    fn start_direct(&mut self, index: usize) -> Result<(), String> {
        let service = &self.services[index];
        if service.stop_requested {
            return Err(format!("service '{}' is stopping", service.config.name));
        }
        if matches!(service.state, State::Running { .. }) {
            return Ok(());
        }
        match self.spawn_process(index) {
            Ok(()) => Ok(()),
            Err(error) => {
                eprintln!("[srvman] {error}");
                self.services[index].last_exit = Some(error.clone());
                self.services[index].state = State::Stopped;
                self.schedule_restart(index, false);
                Err(error)
            }
        }
    }

    fn spawn_process(&mut self, index: usize) -> Result<(), String> {
        let config = self.services[index].config.clone();
        let pid = spawn_child(&config)
            .map_err(|error| format!("failed to start '{}': {error}", config.name))?;
        let service = &mut self.services[index];
        service.state = State::Running { pid };
        service.stop_requested = false;
        service.restart_on_exit = false;
        service.stop_deadline = None;
        if service.started_once {
            service.restarts = service.restarts.saturating_add(1);
        }
        service.started_once = true;
        self.by_pid.insert(pid, index);
        println!("[srvman] started {} (pid {pid})", config.name);
        Ok(())
    }

    fn stop_direct(&mut self, index: usize) -> Result<(), String> {
        self.services[index].restart_on_exit = false;
        if self.services[index].stop_requested {
            return Ok(());
        }
        let service = &mut self.services[index];
        match service.state {
            State::Stopped => Ok(()),
            State::Pending { .. } => {
                service.state = State::Stopped;
                service.stop_deadline = None;
                println!("[srvman] cancelled start of {}", service.config.name);
                Ok(())
            }
            State::Running { pid } => {
                service.stop_requested = true;
                service.restart_on_exit = false;
                service.stop_deadline =
                    Some(Instant::now() + Duration::from_millis(service.config.stop_timeout_ms));
                println!("[srvman] stopping {}", service.config.name);
                send_signal(pid, libc::SIGTERM);
                Ok(())
            }
        }
    }

    fn restart_direct(&mut self, index: usize) -> Result<(), String> {
        if self.services[index].stop_requested {
            self.services[index].restart_on_exit = true;
            return Ok(());
        }
        match self.services[index].state {
            State::Running { pid } => {
                self.services[index].stop_requested = true;
                self.services[index].restart_on_exit = true;
                self.services[index].stop_deadline = Some(
                    Instant::now()
                        + Duration::from_millis(self.services[index].config.stop_timeout_ms),
                );
                println!("[srvman] restarting {}", self.services[index].config.name);
                send_signal(pid, libc::SIGTERM);
                Ok(())
            }
            State::Pending { .. } | State::Stopped => {
                self.services[index].state = State::Stopped;
                self.services[index].stop_deadline = None;
                self.start_direct(index)
            }
        }
    }

    fn accept_clients(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => self.serve(stream),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    eprintln!("[srvman] accept failed: {error}");
                    break;
                }
            }
        }
    }

    fn serve(&mut self, mut stream: UnixStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let mut request = String::new();
        let response = {
            let mut reader = BufReader::new(&stream);
            match reader.read_line(&mut request) {
                Ok(0) => json!({"ok": false, "error": "empty request"}),
                Ok(_) => match self.command(request.trim()) {
                    Ok(data) => json!({"ok": true, "data": data}),
                    Err(error) => json!({"ok": false, "error": error}),
                },
                Err(error) => json!({"ok": false, "error": format!("read failed: {error}")}),
            }
        };
        let mut text = response.to_string();
        text.push('\n');
        let _ = stream.write_all(text.as_bytes());
    }

    fn command(&mut self, line: &str) -> Result<Value, String> {
        let mut parts = line.split_whitespace();
        let command = parts.next().ok_or("missing command")?;
        let name = parts.next();
        if parts.next().is_some() {
            return Err("too many arguments".to_string());
        }

        match command {
            "list" => {
                if name.is_some() {
                    return Err("list takes no arguments".to_string());
                }
                Ok(json!(self.snapshots()))
            }
            "status" => {
                let index = self.lookup(name)?;
                Ok(json!(self.snapshot(index)))
            }
            "start" => {
                let index = self.lookup(name)?;
                self.start_with_dependencies(index)?;
                Ok(json!(self.snapshot(index)))
            }
            "stop" => {
                let index = self.lookup(name)?;
                self.stop_direct(index)?;
                Ok(json!(self.snapshot(index)))
            }
            "restart" => {
                let index = self.lookup(name)?;
                self.restart_direct(index)?;
                Ok(json!(self.snapshot(index)))
            }
            _ => Err(format!("unknown command '{command}'")),
        }
    }

    fn lookup(&self, name: Option<&str>) -> Result<usize, String> {
        let name = name.ok_or("missing service name")?;
        self.index
            .get(name)
            .copied()
            .ok_or_else(|| format!("unknown service '{name}'"))
    }

    fn snapshots(&self) -> Vec<ServiceStatus> {
        (0..self.services.len())
            .map(|index| self.snapshot(index))
            .collect()
    }

    fn snapshot(&self, index: usize) -> ServiceStatus {
        let service = &self.services[index];
        let (state, pid, pending_in_ms) = match service.state {
            State::Stopped => ("stopped", None, None),
            State::Running { pid } => ("running", Some(pid), None),
            State::Pending { at } => (
                "pending",
                None,
                Some(at.saturating_duration_since(Instant::now()).as_millis() as u64),
            ),
        };
        let state = if service.stop_requested && matches!(service.state, State::Running { .. }) {
            "stopping"
        } else {
            state
        };
        ServiceStatus {
            name: service.config.name.clone(),
            state,
            pid,
            restarts: service.restarts,
            last_exit: service.last_exit.clone(),
            autostart: service.config.autostart,
            restart: service.config.restart.as_str(),
            pending_in_ms,
        }
    }

    fn shutdown(&mut self) {
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;
        println!("[srvman] stopping services");
        let mut deadline = Instant::now();
        for service in &mut self.services {
            match service.state {
                State::Running { pid } => {
                    service.stop_requested = true;
                    send_signal(pid, libc::SIGTERM);
                    let service_deadline =
                        Instant::now() + Duration::from_millis(service.config.stop_timeout_ms);
                    if service_deadline > deadline {
                        deadline = service_deadline;
                    }
                }
                State::Pending { .. } | State::Stopped => service.state = State::Stopped,
            }
        }

        while !self.by_pid.is_empty() && Instant::now() < deadline {
            let timeout = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(i32::MAX as u128) as i32;
            self.wait_for_signal(timeout);
            self.reap_children();
        }

        let remaining = self.by_pid.keys().copied().collect::<Vec<_>>();
        if !remaining.is_empty() {
            println!("[srvman] killing {} stubborn service(s)", remaining.len());
            for pid in remaining {
                send_signal(pid, libc::SIGKILL);
            }
            let kill_deadline = Instant::now() + Duration::from_secs(1);
            while !self.by_pid.is_empty() && Instant::now() < kill_deadline {
                self.reap_children();
                if !self.by_pid.is_empty() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        println!("[srvman] all services stopped");
    }

    fn wait_for_signal(&mut self, timeout_ms: i32) {
        let mut fd = self.signals.pollfd();
        let result = unsafe { libc::poll(&mut fd, 1, timeout_ms) };
        if result > 0 && fd.revents & libc::POLLIN != 0 {
            let _ = self.signals.read();
        }
    }
}

fn bind_first(paths: &[PathBuf]) -> io::Result<(UnixListener, PathBuf)> {
    let mut errors = Vec::new();
    for path in paths {
        match bind_socket(path) {
            Ok(listener) => return Ok((listener, path.clone())),
            Err(error) => errors.push(format!("{}: {error}", path.display())),
        }
    }
    let message = if errors.is_empty() {
        "no socket paths configured".to_string()
    } else {
        format!("no usable socket ({})", errors.join("; "))
    };
    Err(io::Error::new(io::ErrorKind::Other, message))
}

fn bind_socket(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let old_umask = unsafe { libc::umask(0o077) };
    let bound = UnixListener::bind(path);
    unsafe {
        libc::umask(old_umask);
    }
    let listener = bound?;
    listener.set_nonblocking(true)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn spawn_child(config: &ServiceConfig) -> io::Result<i32> {
    let mut command = match &config.command {
        ServiceCommand::Shell(line) => {
            let mut command = Command::new("/bin/sh");
            command.arg("-c").arg(line);
            command
        }
        ServiceCommand::Argv(argv) => {
            let mut command = Command::new(&argv[0]);
            command.args(&argv[1..]);
            command
        }
    };
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if let Some(directory) = &config.working_dir {
        command.current_dir(directory);
    }
    for (key, value) in &config.env {
        command.env(key, value);
    }

    unsafe {
        command.pre_exec(|| {
            let mut mask: libc::sigset_t = mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigprocmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
            for signal in [
                libc::SIGCHLD,
                libc::SIGTERM,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGPIPE,
            ] {
                libc::signal(signal, libc::SIG_DFL);
            }
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = command.spawn()?;
    Ok(child.id() as i32)
}

fn send_signal(pid: i32, signal: i32) {
    let result = unsafe { libc::kill(-pid, signal) };
    if result != 0 {
        unsafe {
            libc::kill(pid, signal);
        }
    }
}

fn exit_description(status: libc::c_int) -> String {
    if libc::WIFEXITED(status) {
        format!("exit {}", libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        format!("signal {}", libc::WTERMSIG(status))
    } else {
        format!("status {status}")
    }
}

pub fn run(args: Vec<String>) -> i32 {
    let mut config_path = env::var_os("SRVMAN_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/srvman.yaml"));
    let mut socket_override = env::var_os("SRVMAN_SOCKET").map(PathBuf::from);

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-c" | "--config" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("srvman: --config needs a path");
                    return 2;
                };
                config_path = PathBuf::from(value);
            }
            "--socket" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    eprintln!("srvman: --socket needs a path");
                    return 2;
                };
                socket_override = Some(PathBuf::from(value));
            }
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            "-V" | "--version" => {
                println!("srvman {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            argument => {
                eprintln!("srvman: unknown argument '{argument}'");
                print_usage();
                return 2;
            }
        }
        index += 1;
    }

    let config = match Config::load(&config_path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("srvman: {error}");
            return 1;
        }
    };
    let order = match config.boot_order() {
        Ok(order) => order,
        Err(error) => {
            eprintln!("srvman: {error}");
            return 1;
        }
    };
    let socket_paths = socket_override.map_or_else(socket::candidates, |path| vec![path]);
    let mut supervisor = match Supervisor::new(config.services, socket_paths) {
        Ok(supervisor) => supervisor,
        Err(error) => {
            eprintln!("srvman: cannot start: {error}");
            return 1;
        }
    };
    supervisor.run(&order)
}

fn print_usage() {
    println!(
        "usage: srvman [--config PATH] [--socket PATH]\n\
         \n\
         The process reads a YAML service file and supervises its services.\n\
         Default config: $SRVMAN_CONFIG or /etc/srvman.yaml\n\
         Default socket: $SRVMAN_SOCKET, else /run/srvman.sock,\n\
         else $XDG_RUNTIME_DIR/srvman.sock\n\
         \n\
         Control a running srvman with: srvman ctl <command> [name]\n\
         Commands: list, status NAME, start NAME, stop NAME, restart NAME"
    );
}
