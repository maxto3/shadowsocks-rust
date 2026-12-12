use std::{
    ffi::OsString,
    future::Future,
    sync::{
        OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use clap::Command;
use log::{error, info, warn};
use shadowsocks_rust::{
    error::ShadowsocksResult,
    service::{local, manager, server},
};
use tokio::{runtime::Runtime, sync::oneshot};
use windows_service::{
    define_windows_service,
    service::{
        ServiceAccess, ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle},
    service_dispatcher,
    service_manager::{ServiceManager, ServiceManagerAccess},
};

const SERVICE_NAME: &str = "ssservice";
const PROXY_SERVICE_NAME: &str = "shadowsocks-rust-service";
const TUN_SERVICE_NAME: &str = "shadowsocks-rust-tun-service";
const SERVICE_EXIT_CODE_ARGUMENT_ERROR: u32 = 100;
const SERVICE_EXIT_CODE_EXITED_UNEXPECTEDLY: u32 = 101;
const SERVICE_EXIT_CODE_CREATE_FAILED: u32 = 102;

static SERVICE_NAME_OVERRIDE: OnceLock<String> = OnceLock::new();

/// Remove `--service-name <name>` or `--service-name=<name>` from an argument list.
fn take_service_name(args: &mut Vec<OsString>) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let value = args[i].to_string_lossy().into_owned();

        if value == "--service-name" {
            if i + 1 >= args.len() {
                return None;
            }
            let name = args[i + 1].to_string_lossy().into_owned();
            args.drain(i..=i + 1);
            return Some(name);
        }

        if let Some(name) = value.strip_prefix("--service-name=") {
            if name.is_empty() {
                return None;
            }
            let name = name.to_owned();
            args.remove(i);
            return Some(name);
        }

        i += 1;
    }
    None
}

fn current_service_name() -> String {
    SERVICE_NAME_OVERRIDE
        .get()
        .cloned()
        .unwrap_or_else(|| SERVICE_NAME.to_owned())
}

/// Stop the service that represents the other mode. This is the runtime half of
/// the Proxy/TUN mutual exclusion contract.
fn stop_peer_service(current_service_name: &str) -> windows_service::Result<()> {
    let peer_service_name = if current_service_name.contains("tun") {
        PROXY_SERVICE_NAME
    } else {
        TUN_SERVICE_NAME
    };

    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;

    let service = match manager.open_service(
        peer_service_name,
        ServiceAccess::QUERY_STATUS | ServiceAccess::STOP,
    ) {
        Ok(service) => service,
        Err(_) => {
            // The other service is not installed. This is normal during the first install
            // or when only one mode has ever been configured.
            return Ok(());
        }
    };

    let status = service.query_status()?;
    if status.current_state == ServiceState::Stopped {
        return Ok(());
    }

    info!(
        "stopping peer service \"{}\" to enforce Proxy/TUN mutual exclusion",
        peer_service_name
    );

    if let Err(err) = service.stop() {
        warn!("failed to request stop for peer service \"{}\": {}", peer_service_name, err);
    }

    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        match service.query_status() {
            Ok(status) if status.current_state == ServiceState::Stopped => {
                info!("peer service \"{}\" stopped", peer_service_name);
                return Ok(());
            }
            Ok(_) => thread::sleep(Duration::from_millis(500)),
            Err(err) => return Err(err),
        }
    }

    Err(windows_service::Error::Winapi(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("peer service \"{}\" did not stop within 60 seconds", peer_service_name),
    )))
}

#[inline]
fn set_service_status(
    handle: &ServiceStatusHandle,
    current_state: ServiceState,
    exit_code: ServiceExitCode,
    wait_hint: Duration,
) -> Result<(), windows_service::Error> {
    static SERVICE_STATE_CHECKPOINT: AtomicU32 = AtomicU32::new(0);

    let next_status = ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state,
        controls_accepted: if current_state == ServiceState::StartPending {
            ServiceControlAccept::empty()
        } else {
            ServiceControlAccept::STOP
        },
        exit_code,
        checkpoint: if matches!(current_state, ServiceState::Running | ServiceState::Stopped) {
            SERVICE_STATE_CHECKPOINT.fetch_add(1, Ordering::AcqRel)
        } else {
            0
        },
        wait_hint,
        process_id: None,
    };
    handle.set_service_status(next_status)
}

fn handle_create_service_result<F>(
    status_handle: ServiceStatusHandle,
    create_service_result: ShadowsocksResult<(Runtime, F)>,
    stop_receiver: oneshot::Receiver<()>,
) -> Result<(), windows_service::Error>
where
    F: Future<Output = ShadowsocksResult>,
{
    match create_service_result {
        Ok((runtime, main_fut)) => {
            // Successfully create runtime and future

            // Report running state
            set_service_status(
                &status_handle,
                ServiceState::Running,
                ServiceExitCode::Win32(0),
                Duration::default(),
            )?;

            // Run it right now.
            let exited_by_ctrl = runtime.block_on(async move {
                tokio::pin!(main_fut);
                tokio::pin!(stop_receiver);

                loop {
                    tokio::select! {
                        _ = stop_receiver => {
                            break true;
                        }
                        exit_code = main_fut => {
                            info!("service exited unexpectedly with code: {:?}", exit_code);
                            break false;
                        }
                    }
                }
            });

            // Report stopped state
            set_service_status(
                &status_handle,
                ServiceState::Stopped,
                if exited_by_ctrl {
                    ServiceExitCode::Win32(0)
                } else {
                    ServiceExitCode::ServiceSpecific(SERVICE_EXIT_CODE_EXITED_UNEXPECTEDLY)
                },
                Duration::default(),
            )?;
        }
        Err(err) => {
            error!(
                "failed to create service, exit code: {:?}, error: {:?}",
                err.exit_code(),
                err
            );

            // Report running state
            set_service_status(
                &status_handle,
                ServiceState::Stopped,
                ServiceExitCode::ServiceSpecific(SERVICE_EXIT_CODE_CREATE_FAILED),
                Duration::default(),
            )?;
        }
    }

    Ok(())
}

fn service_main(mut arguments: Vec<OsString>) -> Result<(), windows_service::Error> {
    if let Some(name) = take_service_name(&mut arguments) {
        let _ = SERVICE_NAME_OVERRIDE.set(name);
    }

    let service_name = current_service_name();

    // Create a Oneshot channel for receiving Stop event
    let (stop_sender, stop_receiver) = oneshot::channel();

    let mut stop_sender_opt = Some(stop_sender);
    let event_handler = move |control_event| -> ServiceControlHandlerResult {
        match control_event {
            ServiceControl::Stop => {
                if let Some(stop_sender) = stop_sender_opt.take() {
                    let _ = stop_sender.send(());
                }
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };

    // Register system service event handler
    let status_handle = service_control_handler::register(&service_name, event_handler)?;

    // Report SERVICE_START_PENDING
    // https://learn.microsoft.com/en-us/windows/win32/services/writing-a-servicemain-function
    set_service_status(
        &status_handle,
        ServiceState::StartPending,
        ServiceExitCode::Win32(0),
        Duration::from_secs(60),
    )?;

    let app = Command::new("shadowsocks service")
        .version(shadowsocks_rust::VERSION)
        .about("A fast tunnel proxy that helps you bypass firewalls. (https://shadowsocks.org)");

    let app = app
        .subcommand_required(true)
        .subcommand(local::define_command_line_options(Command::new("local")).about("Shadowsocks Local service"))
        .subcommand(server::define_command_line_options(Command::new("server")).about("Shadowsocks Server service"))
        .subcommand(
            manager::define_command_line_options(Command::new("manager")).about("Shadowsocks Server Manager service"),
        );

    let mut clap_arguments: Vec<OsString> = if arguments.len() <= 1 {
        std::env::args_os().collect()
    } else {
        arguments
    };
    // Make sure the private `--service-name` option never reaches clap.
    take_service_name(&mut clap_arguments);

    let matches_result = app.try_get_matches_from(clap_arguments);

    let matches = match matches_result {
        Ok(m) => m,
        Err(err) => {
            error!("failed to parse command line arguments, error: {}", err);
            set_service_status(
                &status_handle,
                ServiceState::Stopped,
                ServiceExitCode::ServiceSpecific(SERVICE_EXIT_CODE_ARGUMENT_ERROR),
                Duration::default(),
            )?;
            return Err(windows_service::Error::LaunchArgumentsNotSupported);
        }
    };

    // Enforce Proxy/TUN mutual exclusion only after the command line has been validated.
    // A typo in the service configuration must not take down the other, healthy mode.
    if let Err(err) = stop_peer_service(&service_name) {
        error!("failed to stop peer service for mutual exclusion: {}", err);
        set_service_status(
            &status_handle,
            ServiceState::Stopped,
            ServiceExitCode::ServiceSpecific(SERVICE_EXIT_CODE_CREATE_FAILED),
            Duration::default(),
        )?;
        return Err(err);
    }

    match matches.subcommand() {
        Some(("local", matches)) => handle_create_service_result(status_handle, local::create(matches), stop_receiver),
        Some(("server", matches)) => {
            handle_create_service_result(status_handle, server::create(matches), stop_receiver)
        }
        Some(("manager", matches)) => {
            handle_create_service_result(status_handle, manager::create(matches), stop_receiver)
        }
        _ => Err(windows_service::Error::LaunchArgumentsNotSupported),
    }
}

fn service_entry(arguments: Vec<OsString>) {
    if let Err(err) = service_main(arguments) {
        error!("service main exited with error: {}", err);
    }
}

define_windows_service!(ffi_service_entry, service_entry);

fn main() -> Result<(), windows_service::Error> {
    let mut args: Vec<OsString> = std::env::args_os().collect();
    let service_name = take_service_name(&mut args).unwrap_or_else(|| SERVICE_NAME.to_owned());
    let _ = SERVICE_NAME_OVERRIDE.set(service_name.clone());

    service_dispatcher::start(&service_name, ffi_service_entry)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_service_name_with_space() {
        let mut args: Vec<OsString> = [
            "sswinservice.exe",
            "--service-name",
            "shadowsocks-rust-tun-service",
            "local",
            "-c",
            "tun.json",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();

        assert_eq!(
            take_service_name(&mut args).as_deref(),
            Some("shadowsocks-rust-tun-service")
        );
        assert_eq!(
            args,
            ["sswinservice.exe", "local", "-c", "tun.json"]
                .into_iter()
                .map(OsString::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn takes_service_name_with_equals() {
        let mut args: Vec<OsString> = ["sswinservice.exe", "--service-name=proxy-service", "local"]
            .into_iter()
            .map(OsString::from)
            .collect();

        assert_eq!(take_service_name(&mut args).as_deref(), Some("proxy-service"));
        assert_eq!(
            args,
            ["sswinservice.exe", "local"]
                .into_iter()
                .map(OsString::from)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn leaves_args_unchanged_without_service_name() {
        let mut args: Vec<OsString> = ["sswinservice.exe", "local", "-c", "proxy.json"]
            .into_iter()
            .map(OsString::from)
            .collect();

        assert_eq!(take_service_name(&mut args), None);
        assert_eq!(
            args,
            ["sswinservice.exe", "local", "-c", "proxy.json"]
                .into_iter()
                .map(OsString::from)
                .collect::<Vec<_>>()
        );
    }
}
