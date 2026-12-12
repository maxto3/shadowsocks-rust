//! Plugin (SIP003)
//!
//! ```plain
//! +------------+                    +---------------------------+
//! |  SS Client +-- Local Loopback --+  Plugin Client (Tunnel)   +--+
//! +------------+                    +---------------------------+  |
//!                                                                  |
//!             Public Internet (Obfuscated/Transformed traffic) ==> |
//!                                                                  |
//! +------------+                    +---------------------------+  |
//! |  SS Server +-- Local Loopback --+  Plugin Server (Tunnel)   +--+
//! +------------+                    +---------------------------+
//! ```

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener},
    process::ExitStatus,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use log::{debug, error};
use tokio::{net::TcpStream, process::Child, time};

use crate::config::{Mode, ServerAddr};

mod obfs_proxy;
mod ss_plugin;

const PLUGIN_START_CHECK_INTERVAL: Duration = Duration::from_millis(20);

/// Config for plugin
#[derive(Debug, Clone)]
pub struct PluginConfig {
    pub plugin: String,
    pub plugin_opts: Option<String>,
    pub plugin_args: Vec<String>,
    pub plugin_mode: Mode,
}

/// Mode of Plugin
#[derive(Debug, Clone, Copy)]
pub enum PluginMode {
    /// Server's Plugin
    ///
    /// ```plain
    /// LOCAL -> PLUGIN -> SERVER -> REMOTE
    /// ```
    ///
    /// Plugin listens to the inbound address of server
    Server,
    /// Local's Plugin
    ///
    /// ```plain
    /// CLIENT -> LOCAL -> PLUGIN -> SERVER -> ...
    /// ```
    ///
    /// Plugin sends data to the outbound address of server
    Client,
}

/// A shadowsocks SIP004 Plugin
#[derive(Debug)]
pub struct Plugin {
    process: Child,
    local_addr: SocketAddr,
    mode: Mode,
}

impl Plugin {
    /// Start a plugin subprocess
    ///
    /// `PluginMode::Client`: Plugin listens to `local_addr` and send data to `remote_addr`, client should send data to `local_addr`
    /// `PluginMode::Server`: Plugin listens to `remote_addr` and send data to `local_addr`, server should listen to `local_addr`
    pub fn start(c: &PluginConfig, remote_addr: &ServerAddr, mode: PluginMode) -> io::Result<Self> {
        let loop_ip = match remote_addr {
            ServerAddr::SocketAddr(sa) => match sa.ip() {
                IpAddr::V4(..) => Ipv4Addr::LOCALHOST.into(),
                IpAddr::V6(..) => Ipv6Addr::LOCALHOST.into(),
            },
            ServerAddr::DomainName(..) => Ipv4Addr::LOCALHOST.into(),
        };

        let local_addr = get_local_port(loop_ip, c.plugin_mode)?;

        match start_plugin(c, remote_addr, &local_addr, mode) {
            Err(err) => {
                error!(
                    "failed to start plugin \"{}\" for server {}, err: {}",
                    c.plugin, remote_addr, err
                );
                Err(err)
            }
            Ok(process) => {
                match mode {
                    PluginMode::Client => {
                        debug!(
                            "started plugin \"{}\" on {} <-> {} ({}) {}",
                            c.plugin,
                            local_addr,
                            remote_addr,
                            process.id().unwrap_or(0),
                            c.plugin_mode
                        );
                    }
                    PluginMode::Server => {
                        debug!(
                            "started plugin \"{}\" on {} <-> {} ({}) {}",
                            c.plugin,
                            remote_addr,
                            local_addr,
                            process.id().unwrap_or(0),
                            c.plugin_mode
                        );
                    }
                }

                Ok(Self {
                    process,
                    local_addr,
                    mode: c.plugin_mode,
                })
            }
        }
    }

    /// Join until plugin exits
    pub async fn join(mut self) -> io::Result<ExitStatus> {
        self.process.wait().await
    }

    /// Check if plugin have been started
    pub async fn wait_started(&self, timeout: Duration) -> bool {
        // For UDP-only plugins there is no TCP listener to probe; allow a brief
        // grace period for the child process to bind its UDP socket.
        if !self.mode.enable_tcp() {
            time::sleep(timeout.min(Duration::from_millis(50))).await;
            return true;
        }

        let start_time = Instant::now();

        loop {
            let now_time = Instant::now();
            let elapsed_time = now_time - start_time;
            if elapsed_time >= timeout {
                return false;
            }

            let remain_time = timeout - elapsed_time;

            match time::timeout(remain_time, TcpStream::connect(self.local_addr)).await {
                Ok(Ok(stream)) => {
                    // The plugin listens on a port in the ephemeral range. If it is not listening yet,
                    // connect() may pick the same port as source and connect to itself (TCP simultaneous open).
                    if stream.local_addr().ok() != Some(self.local_addr) {
                        return true;
                    }
                }
                Ok(Err(..)) => {}
                Err(..) => {
                    return false;
                }
            }

            // Don't spin on connect(), each attempt allocates an ephemeral port
            time::sleep(PLUGIN_START_CHECK_INTERVAL).await;
        }
    }

    /// Get listen address of plugin
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

impl Drop for Plugin {
    // NOTE: Even we have set `Command.kill_on_drop(true)`, processes may not be killed when `Child` handles are dropped.
    // https://github.com/tokio-rs/tokio/issues/2685

    #[cfg(not(unix))]
    fn drop(&mut self) {
        debug!(
            "killing plugin process {:?}, local_addr: {}",
            self.process.id(),
            self.local_addr
        );
        let _ = self.process.start_kill();
    }

    #[cfg(unix)]
    fn drop(&mut self) {
        debug!(
            "terminating plugin process {:?}, local_addr: {}",
            self.process.id(),
            self.local_addr
        );

        let mut terminated = false;

        if let Some(id) = self.process.id() {
            unsafe {
                let ret = libc::kill(id as libc::pid_t, libc::SIGTERM);
                if ret != 0 {
                    let err = io::Error::last_os_error();
                    error!("terminating plugin process {}, error: {}", id, err);
                }
            }

            const MAX_WAIT_DURATION: Duration = Duration::from_millis(10);

            let start_wait = Instant::now();
            loop {
                match self.process.try_wait() {
                    Ok(Some(status)) => {
                        // subprocess is finished
                        debug!(
                            "plugin process {} is terminated gracefully with status: {:?}",
                            id, status
                        );
                        terminated = true;
                        break;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        error!("plugin process waitpid error: {}", err);
                        break;
                    }
                }

                let elapsed = Instant::now() - start_wait;
                if elapsed > MAX_WAIT_DURATION {
                    debug!("plugin process {} isn't terminated in {:?}", id, MAX_WAIT_DURATION);
                    break;
                }

                std::thread::yield_now();
            }
        }

        if !terminated && self.process.start_kill().is_ok() {
            debug!("killed plugin process {:?}", self.process.id());
        }
    }
}

fn start_plugin(plugin: &PluginConfig, remote: &ServerAddr, local: &SocketAddr, mode: PluginMode) -> io::Result<Child> {
    let mut cmd = if plugin.plugin == "obfsproxy" {
        obfs_proxy::plugin_cmd(plugin, remote, local, mode)
    } else {
        ss_plugin::plugin_cmd(plugin, remote, local, mode)
    };
    cmd.spawn()
}

fn next_ephemeral_candidate() -> u16 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = nanos
        .wrapping_add(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .rotate_left(17)
        .wrapping_mul(0xBF58_476D_1CE4_E5B9);
    49152 + (mixed % (65535 - 49152 + 1)) as u16
}

fn try_bind_tcp_and_udp(loop_ip: IpAddr, candidate_port: Option<u16>) -> io::Result<SocketAddr> {
    let port = candidate_port.unwrap_or(0);
    let listener = TcpListener::bind(SocketAddr::new(loop_ip, port))?;
    let addr = listener.local_addr()?;
    let _udp = std::net::UdpSocket::bind(addr)?;
    Ok(addr)
}

fn try_bind_udp_and_tcp(loop_ip: IpAddr) -> io::Result<SocketAddr> {
    let udp = std::net::UdpSocket::bind(SocketAddr::new(loop_ip, 0))?;
    let addr = udp.local_addr()?;
    let _listener = TcpListener::bind(addr)?;
    Ok(addr)
}

fn get_local_port_with<F>(loop_ip: IpAddr, mode: Mode, mut bind_both: F) -> io::Result<SocketAddr>
where
    F: FnMut(IpAddr, Option<u16>, usize) -> io::Result<SocketAddr>,
{
    if !mode.enable_udp() {
        let listener = TcpListener::bind(SocketAddr::new(loop_ip, 0))?;
        return listener.local_addr();
    }
    if !mode.enable_tcp() {
        let udp = std::net::UdpSocket::bind(SocketAddr::new(loop_ip, 0))?;
        return udp.local_addr();
    }

    const MAX_ATTEMPTS: usize = 64;
    let mut last_err = None;
    for attempt in 0..MAX_ATTEMPTS {
        let candidate = if attempt < 4 {
            None
        } else {
            Some(next_ephemeral_candidate())
        };
        match bind_both(loop_ip, candidate, attempt) {
            Ok(addr) => return Ok(addr),
            // On Windows, Hyper-V / WinNAT reserves protocol-specific port ranges, so a
            // TCP-assigned port can fail UDP bind with WSAEACCES (PermissionDenied).
            Err(err) if matches!(err.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied) => {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::AddrInUse, "no free TCP+UDP port found")))
}

fn get_local_port(loop_ip: IpAddr, mode: Mode) -> io::Result<SocketAddr> {
    get_local_port_with(loop_ip, mode, |ip, candidate, attempt| {
        if candidate.is_none() && attempt >= 2 {
            try_bind_udp_and_tcp(ip)
        } else {
            try_bind_tcp_and_udp(ip, candidate)
        }
    })
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn generate_random_port() {
        let loop_ip = Ipv4Addr::LOCALHOST.into();
        let addr = get_local_port(loop_ip, Mode::TcpOnly).unwrap();
        println!("{addr:?}");
    }

    #[test]
    fn get_local_port_verifies_udp_for_tcp_and_udp_mode() {
        let loop_ip: IpAddr = Ipv4Addr::LOCALHOST.into();
        let addr = get_local_port(loop_ip, Mode::TcpAndUdp).unwrap();
        // Both TCP and UDP must be bindable on the returned port.
        let tcp = TcpListener::bind(addr).unwrap();
        let udp = std::net::UdpSocket::bind(addr).unwrap();
        drop(tcp);
        drop(udp);

        let udp_only = get_local_port(loop_ip, Mode::UdpOnly).unwrap();
        assert_ne!(udp_only.port(), 0);
    }

    #[test]
    fn get_local_port_retries_on_permission_denied_and_switches_to_candidates() {
        let loop_ip: IpAddr = Ipv4Addr::LOCALHOST.into();
        let mut saw_random_candidate = false;
        let addr = get_local_port_with(loop_ip, Mode::TcpAndUdp, |ip, candidate, attempt| {
            if attempt < 4 {
                assert!(candidate.is_none());
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "excluded port range"));
            }
            let port = candidate.expect("expected explicit random candidate after OS attempts");
            assert!((49152..=65535).contains(&port));
            saw_random_candidate = true;
            Ok(SocketAddr::new(ip, port))
        })
        .unwrap();
        assert!(saw_random_candidate);
        assert!((49152..=65535).contains(&addr.port()));
    }
}
