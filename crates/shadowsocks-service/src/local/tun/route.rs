//! Windows route guard for TUN mode.
//!
//! TUN mode installs a default route that captures all IPv4 traffic. Plugin
//! processes such as kcptun have their own sockets and are not affected by
//! `outbound_bind_interface`, so their traffic must be pinned to the physical
//! interface with more specific `/32` routes before the TUN default route is
//! installed.

use std::{
    ffi::OsStr,
    io,
    net::{IpAddr, Ipv4Addr},
    os::windows::ffi::OsStrExt,
};

use log::{debug, warn};
use windows_sys::Win32::{
    Foundation::{ERROR_NOT_FOUND, ERROR_OBJECT_ALREADY_EXISTS, NO_ERROR},
    NetworkManagement::{
        IpHelper::{
            ConvertInterfaceAliasToLuid, CreateIpForwardEntry2, DeleteIpForwardEntry2, GetBestRoute2,
            InitializeIpForwardEntry, MIB_IPFORWARD_ROW2,
        },
        Ndis::NET_LUID_LH,
    },
    Networking::WinSock::{AF_INET, MIB_IPPROTO_NETMGMT, SOCKADDR_INET},
};

/// Routes created by this guard. They are deleted when the TUN service stops.
pub(crate) struct RouteGuard {
    routes: Vec<MIB_IPFORWARD_ROW2>,
}

impl RouteGuard {
    pub(crate) fn new(endpoints: &[IpAddr], tun_interface_name: Option<&str>) -> io::Result<Self> {
        let mut routes = Vec::new();
        let tun_luid = tun_interface_name.and_then(interface_luid_by_alias);

        for endpoint in endpoints {
            let IpAddr::V4(ip) = endpoint else {
                // TUN mode on Windows is IPv4-only. IPv6 servers are removed from
                // the TUN profile by the mode switch script.
                continue;
            };

            if let Some(row) = add_ipv4_host_route(*ip, tun_luid)? {
                routes.push(row);
            }
        }

        Ok(Self { routes })
    }
}

impl Drop for RouteGuard {
    fn drop(&mut self) {
        for row in self.routes.drain(..) {
            let status = unsafe { DeleteIpForwardEntry2(&row) };
            if status != NO_ERROR && status != ERROR_NOT_FOUND {
                // A stale route is harmless, but log other failures for diagnostics.
                warn!("failed to delete TUN bypass route: Win32 error {}", status);
            }
        }
    }
}

fn interface_luid_by_alias(alias: &str) -> Option<u64> {
    let wide: Vec<u16> = OsStr::new(alias)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut luid = NET_LUID_LH { Value: 0 };

    let status = unsafe { ConvertInterfaceAliasToLuid(wide.as_ptr(), &mut luid) };
    if status == NO_ERROR {
        Some(unsafe { luid.Value })
    } else {
        None
    }
}

fn add_ipv4_host_route(ip: Ipv4Addr, tun_luid: Option<u64>) -> io::Result<Option<MIB_IPFORWARD_ROW2>> {
    let mut destination = SOCKADDR_INET::default();
    destination.si_family = AF_INET;
    destination.Ipv4.sin_family = AF_INET;
    destination.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(ip.octets());

    let mut best_route = MIB_IPFORWARD_ROW2::default();
    let mut best_source = SOCKADDR_INET::default();

    let status = unsafe {
        GetBestRoute2(
            std::ptr::null(),
            0,
            std::ptr::null(),
            &destination,
            0,
            &mut best_route,
            &mut best_source,
        )
    };

    if status != NO_ERROR {
        return Err(io::Error::from_raw_os_error(status as i32));
    }

    let interface_luid = unsafe { best_route.InterfaceLuid.Value };
    if interface_luid == 0 && best_route.InterfaceIndex == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no physical route found for TUN server endpoint {}", ip),
        ));
    }

    if tun_luid == Some(interface_luid) {
        return Err(io::Error::other(format!(
            "server endpoint {} is already routed through the TUN interface; \
             remove the stale TUN default route before starting TUN mode",
            ip
        )));
    }

    let mut row = MIB_IPFORWARD_ROW2::default();
    unsafe {
        InitializeIpForwardEntry(&mut row);
    }

    row.InterfaceLuid = NET_LUID_LH { Value: interface_luid };
    row.InterfaceIndex = best_route.InterfaceIndex;
    row.DestinationPrefix.Prefix = destination;
    row.DestinationPrefix.PrefixLength = 32;
    row.NextHop = best_route.NextHop;
    row.Metric = best_route.Metric.saturating_add(1);
    row.Protocol = MIB_IPPROTO_NETMGMT;
    row.ValidLifetime = u32::MAX;
    row.PreferredLifetime = u32::MAX;

    let status = unsafe { CreateIpForwardEntry2(&row) };
    if status == ERROR_OBJECT_ALREADY_EXISTS {
        debug!("TUN bypass route already exists for {}", ip);
        return Ok(None);
    }
    if status != NO_ERROR {
        return Err(io::Error::from_raw_os_error(status as i32));
    }

    debug!(
        "created TUN bypass route {}/32 -> ifIndex {}, interface LUID {:#x}",
        ip, row.InterfaceIndex, interface_luid
    );

    Ok(Some(row))
}
