use underpass_plugin_wireguard::{Adapter, Platform};
use std::io;
use std::net::Ipv4Addr;
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::Win32::NetworkManagement::{
    IpHelper::*,
    Ndis::{IfOperStatusUp, NET_LUID_LH},
};
use windows::Win32::Networking::WinSock::*;

static CHANGED: AtomicBool = AtomicBool::new(true);
/// The interface-change callback: it only marks the cache stale, and reads
/// none of its arguments, so it is a safe function.
extern "system" fn changed(
    _: *const core::ffi::c_void,
    _: *const MIB_IPINTERFACE_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    CHANGED.store(true, Ordering::Release);
}
#[derive(Default)]
pub(super) struct Interfaces {
    cache: Mutex<Option<(String, Instant, Option<Adapter>)>>,
    notification: Mutex<Option<usize>>,
}
impl Drop for Interfaces {
    fn drop(&mut self) {
        if let Some(handle) = self.notification.get_mut().unwrap().take() {
            // SAFETY: NotifyIpInterfaceChange returned this handle to us.
            unsafe {
                let _ = CancelMibChangeNotify2(windows::Win32::Foundation::HANDLE(handle as _));
            }
        }
    }
}
impl Platform for Interfaces {
    fn adapter(&self, name: &str) -> Option<Adapter> {
        let mut notification = self.notification.lock().unwrap();
        if notification.is_none() {
            let mut handle = windows::Win32::Foundation::HANDLE::default();
            // SAFETY: the callback accesses only a process-lifetime atomic. The handle is cancelled on drop.
            if unsafe { NotifyIpInterfaceChange(AF_INET, Some(changed), None, false, &mut handle) }
                .is_ok()
            {
                *notification = Some(handle.0 as usize);
            }
        }
        let mut cache = self.cache.lock().unwrap();
        // Address changes can occur independently of link notifications.
        if !CHANGED.swap(false, Ordering::AcqRel) {
            if let Some((saved, when, route)) = &*cache {
                if saved == name && when.elapsed() < Duration::from_millis(200) {
                    return *route;
                }
            }
        }
        let found = lookup(name);
        *cache = Some((name.to_owned(), Instant::now(), found));
        found
    }
    fn pin(&self, socket: &socket2::Socket, index: u32) -> io::Result<()> {
        // SAFETY: the socket is live for the call and the four-byte index is in network byte order.
        unsafe {
            if setsockopt(
                SOCKET(socket.as_raw_socket() as usize),
                IPPROTO_IP.0,
                IP_UNICAST_IF,
                Some(&index.to_be_bytes()),
            ) != 0
            {
                return Err(io::Error::from_raw_os_error(WSAGetLastError().0));
            }
        }
        Ok(())
    }

    fn traffic(&self, luid: u64) -> Option<underpass_net::TunnelTraffic> {
        let mut row = MIB_IF_ROW2 {
            InterfaceLuid: NET_LUID_LH { Value: luid },
            ..Default::default()
        };
        // SAFETY: GetIfEntry2 writes to a live row whose interface LUID is initialized.
        if unsafe { GetIfEntry2(&mut row) } != windows::Win32::Foundation::NO_ERROR {
            return None;
        }
        Some(underpass_net::TunnelTraffic {
            sent: row.OutOctets,
            received: row.InOctets,
        })
    }
}
fn ipv4(address: SOCKET_ADDRESS) -> Option<Ipv4Addr> {
    if address.lpSockaddr.is_null()
        || address.iSockaddrLength < std::mem::size_of::<SOCKADDR_IN>() as i32
    {
        return None;
    }
    // SAFETY: the adapter snapshot owns the sockaddr. Its length and family are checked before reading the IPv4 union.
    unsafe {
        if (*address.lpSockaddr).sa_family != AF_INET {
            return None;
        }
        let addr = &*address.lpSockaddr.cast::<SOCKADDR_IN>();
        Some(Ipv4Addr::from(addr.sin_addr.S_un.S_addr.to_ne_bytes()))
    }
}
fn lookup(name: &str) -> Option<Adapter> {
    let mut size = 16 * 1024u32;
    while size <= 4 * 1024 * 1024 {
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: the u64 buffer is aligned and covers size bytes. Returned linked lists and strings
        // point into that buffer and are used only before it is dropped.
        unsafe {
            let status = GetAdaptersAddresses(
                AF_INET.0.into(),
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST,
                None,
                Some(first),
                &mut size,
            );
            if status == windows::Win32::Foundation::ERROR_BUFFER_OVERFLOW.0 {
                continue;
            }
            if status != 0 {
                return None;
            }
            let mut current = first;
            while let Some(a) = current.as_ref() {
                current = a.Next;
                if a.OperStatus != IfOperStatusUp
                    || a.FriendlyName.is_null()
                    || a.Description.is_null()
                {
                    continue;
                }
                if !a.FriendlyName.to_string().ok()?.eq_ignore_ascii_case(name)
                    || !a
                        .Description
                        .to_string()
                        .ok()?
                        .to_ascii_lowercase()
                        .contains("wireguard")
                {
                    continue;
                }
                let mut u = a.FirstUnicastAddress;
                while let Some(row) = u.as_ref() {
                    u = row.Next;
                    if let Some(address) =
                        ipv4(row.Address).filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
                    {
                        let mut d = a.FirstDnsServerAddress;
                        let mut dns = None;
                        while let Some(server) = d.as_ref() {
                            d = server.Next;
                            dns = ipv4(server.Address)
                                .filter(|ip| !ip.is_unspecified() && !ip.is_loopback());
                            if dns.is_some() {
                                break;
                            }
                        }
                        return Some(Adapter {
                            index: a.Anonymous1.Anonymous.IfIndex,
                            luid: a.Luid.Value,
                            address,
                            dns,
                        });
                    }
                }
            }
        }
        return None;
    }
    None
}
