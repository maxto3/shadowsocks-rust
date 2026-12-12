use super::{PluginConfig, PluginMode};
use crate::config::ServerAddr;
use log::trace;
use std::{net::SocketAddr, process::Stdio};
use tokio::process::Command;

pub fn plugin_cmd(plugin: &PluginConfig, remote: &ServerAddr, local: &SocketAddr, _mode: PluginMode) -> Command {
    trace!(
        "Starting plugin \"{}\", opt: {:?}, arg: {:?}, remote: {}, local: {}",
        plugin.plugin, plugin.plugin_opts, plugin.plugin_args, remote, local
    );

    let mut cmd = Command::new(&plugin.plugin);
    cmd.env("SS_REMOTE_HOST", remote.host())
        .env("SS_REMOTE_PORT", remote.port().to_string())
        .env("SS_LOCAL_HOST", local.ip().to_string())
        .env("SS_LOCAL_PORT", local.port().to_string())
        .env("SS_PLUGIN_MODE", plugin.plugin_mode.as_str())
        .stdin(Stdio::null())
        .kill_on_drop(true);

    if let Some(ref opt) = plugin.plugin_opts {
        cmd.env("SS_PLUGIN_OPTIONS", opt);
    }

    if !plugin.plugin_args.is_empty() {
        cmd.args(&plugin.plugin_args);
    }

    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Mode;
    use std::net::{Ipv4Addr, SocketAddr};

    #[test]
    fn plugin_cmd_passes_ss_plugin_mode_env() {
        let remote = ServerAddr::from(SocketAddr::new(Ipv4Addr::new(192, 0, 2, 1).into(), 8388));
        let local = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 10800);

        for mode in [Mode::TcpOnly, Mode::TcpAndUdp, Mode::UdpOnly] {
            let cfg = PluginConfig {
                plugin: "kcptun".to_owned(),
                plugin_opts: Some("mode=fast".to_owned()),
                plugin_args: vec![],
                plugin_mode: mode,
            };
            let cmd = plugin_cmd(&cfg, &remote, &local, PluginMode::Client);
            let envs: Vec<_> = cmd.as_std().get_envs().collect();
            assert!(
                envs.iter().any(|(k, v)| *k == "SS_PLUGIN_MODE" && *v == Some(mode.as_str().as_ref())),
                "missing SS_PLUGIN_MODE={} in {:?}",
                mode.as_str(),
                envs
            );
        }
    }
}
