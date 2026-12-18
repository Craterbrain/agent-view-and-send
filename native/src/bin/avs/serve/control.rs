//! Owner-only control channel, never routed through the phone API or Cloudflare.
use super::{Shared, relay};
use avs_chat::store::{self, Config};
use std::{
    io::{self, Read, Write},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    rc::Rc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UnixListener},
    task::JoinHandle,
};

fn path() -> PathBuf {
    store::config_path().with_extension("control.sock")
}
fn device_command(cmd: &str) -> bool {
    cmd == "devices" || cmd.starts_with("pair ") || cmd.starts_with("revoke ")
}
pub fn request(command: &str) -> Result<String, String> {
    let mut s = match std::os::unix::net::UnixStream::connect(path()) {
        Ok(s) => s,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) && device_command(command) =>
        {
            let _lock = super::devices::writer_lock().map_err(|_| "Device registry is busy")?;
            let cfg = store::load_config(false);
            return super::devices::Devices::load(&cfg)
                .map_err(|e| e.to_string())?
                .command(&cfg, command);
        }
        Err(e) => return Err(format!("Cannot reach AVS control socket: {e}")),
    };
    s.set_read_timeout(Some(Duration::from_secs(180)))
        .map_err(|e| e.to_string())?;
    s.write_all(command.as_bytes()).map_err(|e| e.to_string())?;
    s.shutdown(std::net::Shutdown::Write)
        .map_err(|e| e.to_string())?;
    let mut result = String::new();
    s.read_to_string(&mut result).map_err(|e| e.to_string())?;
    result
        .strip_prefix("OK ")
        .map(str::to_owned)
        .ok_or_else(|| {
            if result.is_empty() {
                "Control connection closed".into()
            } else {
                result
            }
        })
}

pub fn bind() -> io::Result<UnixListener> {
    let p = path();
    if p.exists() {
        if std::os::unix::net::UnixStream::connect(&p).is_ok() {
            return Err(io::Error::other("Another AVS daemon is running"));
        }
        if !std::os::unix::fs::FileTypeExt::is_socket(&std::fs::symlink_metadata(&p)?.file_type()) {
            return Err(io::Error::other("Unexpected control socket file"));
        }
        std::fs::remove_file(&p)?;
    }
    let listener = UnixListener::bind(&p)?;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[derive(Default)]
pub struct Runtime {
    listeners: Vec<(Rc<TcpListener>, JoinHandle<()>)>,
    tunnel: Option<JoinHandle<()>>,
}
impl Runtime {
    // Retain bound sockets across accept-loop replacement. An invalid certificate or a
    // busy new port must leave the previous acceptors and all existing sessions intact.
    pub async fn network(&mut self, app: &Shared, cfg: &Config) -> io::Result<()> {
        let mut plan = vec![(([127, 0, 0, 1], cfg.port()).into(), None)];
        if !cfg.flag("tunnel_only") && cfg.flag("tls_port") {
            let ip = if cfg.flag("loopback_only") {
                [127, 0, 0, 1]
            } else {
                [0, 0, 0, 0]
            };
            let port = u16::try_from(cfg.u64("tls_port", 0)).map_err(io::Error::other)?;
            if port == 0 || port == cfg.port() {
                return Err(io::Error::other("Invalid TLS port"));
            }
            plan.push(((ip, port).into(), Some(super::tls()?)));
        }
        let mut ready = vec![];
        for (addr, tls) in plan {
            let addr: std::net::SocketAddr = addr;
            let listener = match self
                .listeners
                .iter()
                .find(|(s, _)| s.local_addr().ok() == Some(addr))
            {
                Some((s, _)) => s.clone(),
                None => Rc::new(TcpListener::bind(addr).await?),
            };
            ready.push((listener, tls));
        }
        for (_, job) in self.listeners.drain(..) {
            job.abort()
        }
        for (s, tls) in ready {
            let task = tokio::task::spawn_local(super::listen(app.clone(), s.clone(), tls));
            self.listeners.push((s, task));
        }
        Ok(())
    }
    pub async fn tunnel(&mut self, cfg: Config) -> Result<(), String> {
        if cfg.flag("relay") && store::which("cloudflared").is_none() {
            return Err("cloudflared is missing".into());
        }
        if let Some(task) = self.tunnel.take() {
            task.abort();
            let _ = task.await;
        }
        if cfg.flag("relay") {
            self.tunnel = Some(tokio::task::spawn_local(relay::run_forever(cfg)))
        }
        Ok(())
    }
    async fn command(&mut self, app: &Shared, cmd: &str) -> Result<String, String> {
        if device_command(cmd) {
            let reply = app.devices.borrow_mut().command(&app.cfg.borrow(), cmd)?;
            if let Some(name) = cmd.strip_prefix("revoke ") {
                app.disconnect(|id, _| id == name)
            }
            return Ok(reply);
        }
        let old = app.cfg.borrow().clone();
        match cmd {
            "codex" | "claude" => {
                let lock = store::restart_lock(true);
                if !lock.acquired() {
                    return Err("Work is starting or a restart is underway".into());
                }
                if cmd == "codex" {
                    app.codex.restart_idle().await?
                } else {
                    return super::cc::restart_idle(app).await;
                }
            }
            "config" | "network" | "tunnel" => {
                let new = store::checked_config().map_err(|e| e.to_string())?;
                let mut next = old.clone();
                let keys: &[&str] = match cmd {
                    "network" => &[
                        "tls_port",
                        "allow",
                        "loopback_only",
                        "tunnel_only",
                        "lan_host",
                    ],
                    "tunnel" => &["relay", "ntfy", "topic"],
                    _ => &[
                        "allow",
                        "opencode_url",
                        "opencode_directory",
                        "max_upload_mb",
                        "chat_keep_days",
                        "chat_keep_hours",
                        "push_endpoint",
                        "view_keep_hours",
                        "outbox_keep_days",
                    ],
                };
                for &k in keys {
                    match new.0.get(k) {
                        Some(v) => {
                            next.0.insert(k.into(), v.clone());
                        }
                        None => {
                            next.0.remove(k);
                        }
                    }
                }
                if next.flag("relay")
                    && (next.str("topic").is_empty() || next.str("ntfy").is_empty())
                {
                    return Err("Missing tunnel discovery settings".into());
                }
                if next.flag("tunnel_only") && !next.flag("relay") {
                    return Err("Tunnel-only mode requires relay".into());
                }
                if !next.get("allow").is_some_and(|v| v.is_array())
                    || !store::allowed("127.0.0.1", &next)
                {
                    return Err("allow must include loopback".into());
                }
                if cmd == "network" {
                    self.network(app, &next).await.map_err(|e| e.to_string())?
                }
                if cmd == "tunnel" {
                    self.tunnel(next.clone()).await?
                }
                app.disconnect(|_, ip| {
                    !store::allowed(&ip.to_string(), &next)
                        || (!ip.is_loopback()
                            && (next.flag("loopback_only") || !next.flag("tls_port")))
                });
                *app.cfg.borrow_mut() = next.clone();
                let mut pending: Vec<_> = new
                    .0
                    .keys()
                    .chain(old.0.keys())
                    .filter(|k| new.get(k) != next.get(k))
                    .collect();
                pending.sort();
                pending.dedup();
                let mut msg = match cmd {
                    "config" => "Reloaded live settings",
                    "network" => "Restarted network acceptors",
                    "tunnel" if !next.flag("relay") => "Tunnel disabled",
                    _ => "Tunnel worker restarted. Address publication is asynchronous.",
                }
                .to_string();
                if !pending.is_empty() {
                    msg.push_str(&format!(" Settings still pending: {pending:?}"))
                }
                return Ok(msg);
            }
            _ => return Err("Unknown control command".into()),
        }
        Ok(format!("Restarted {cmd}"))
    }
    pub async fn run(mut self, app: Shared, listener: UnixListener) {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            if s.peer_cred().map(|c| c.uid()).ok() != Some(unsafe { libc::geteuid() }) {
                continue;
            }
            let mut cmd = String::new();
            if !matches!(
                tokio::time::timeout(
                    Duration::from_secs(3),
                    (&mut s).take(256).read_to_string(&mut cmd)
                )
                .await,
                Ok(Ok(_))
            ) || cmd.is_empty()
            {
                continue;
            }
            let reply = match self.command(&app, &cmd).await {
                Ok(v) => format!("OK {v}"),
                Err(e) => e,
            };
            let _ = s.write_all(reply.as_bytes()).await;
        }
    }
}
