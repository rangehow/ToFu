//! Win32 IPv4/IPv6 TCP listener port/PID attribution via `iphlpapi::GetExtendedTcpTable`.

use super::process::Bool;
use std::ffi::c_void;
use std::ptr::null_mut;

const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const AF_INET: u32 = 2;
const AF_INET6: u32 = 23;
const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
const MIB_TCP_STATE_LISTEN: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
struct MibTcpRowOwnerPid {
    state: u32,
    local_addr: u32,
    local_port: u32,
    remote_addr: u32,
    remote_port: u32,
    owning_pid: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MibTcp6RowOwnerPid {
    local_addr: [u8; 16],
    local_scope_id: u32,
    local_port: u32,
    remote_addr: [u8; 16],
    remote_scope_id: u32,
    remote_port: u32,
    state: u32,
    owning_pid: u32,
}

#[link(name = "iphlpapi")]
extern "system" {
    fn GetExtendedTcpTable(
        table: *mut c_void,
        size: *mut u32,
        order: Bool,
        address_family: u32,
        table_class: u32,
        reserved: u32,
    ) -> u32;
}

fn fetch_tcp_table(address_family: u32) -> Option<(Vec<u32>, usize)> {
    let mut size: u32 = 0;
    // SAFETY: null table with zero size asks for the required buffer size.
    let first = unsafe {
        GetExtendedTcpTable(
            null_mut(),
            &mut size,
            0,
            address_family,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if first != ERROR_INSUFFICIENT_BUFFER && first != 0 {
        return None;
    }
    if size < std::mem::size_of::<u32>() as u32 {
        return Some((Vec::new(), 0));
    }
    let words = (size as usize).div_ceil(std::mem::size_of::<u32>());
    let mut buffer = vec![0u32; words];
    // SAFETY: `buffer` is writable for `size` bytes and properly aligned.
    let status = unsafe {
        GetExtendedTcpTable(
            buffer.as_mut_ptr().cast::<c_void>(),
            &mut size,
            0,
            address_family,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if status != 0 {
        return None;
    }
    let bytes = (size as usize).min(buffer.len() * std::mem::size_of::<u32>());
    Some((buffer, bytes))
}

fn scan_listeners(address_family: u32, mut on_row: impl FnMut(u16, u32)) -> bool {
    let Some((buffer, bytes)) = fetch_tcp_table(address_family) else {
        return false;
    };
    if bytes < std::mem::size_of::<u32>() {
        return true;
    }
    // SAFETY: first DWORD is dwNumEntries in MIB_TCP{,6}TABLE_OWNER_PID.
    let entries = unsafe { *buffer.as_ptr() } as usize;
    let table = buffer.as_ptr().cast::<u8>();
    if address_family == AF_INET6 {
        let row_size = std::mem::size_of::<MibTcp6RowOwnerPid>();
        for index in 0..entries {
            let offset = std::mem::size_of::<u32>() + index * row_size;
            if offset + row_size > bytes {
                break;
            }
            // SAFETY: bounds checked above; read_unaligned copies the row layout.
            let row =
                unsafe { std::ptr::read_unaligned(table.add(offset).cast::<MibTcp6RowOwnerPid>()) };
            if row.state == MIB_TCP_STATE_LISTEN && row.owning_pid != 0 {
                let local_port = u16::from_be((row.local_port & 0xFFFF) as u16);
                on_row(local_port, row.owning_pid);
            }
        }
    } else {
        let row_size = std::mem::size_of::<MibTcpRowOwnerPid>();
        for index in 0..entries {
            let offset = std::mem::size_of::<u32>() + index * row_size;
            if offset + row_size > bytes {
                break;
            }
            // SAFETY: bounds checked above; read_unaligned copies the row layout.
            let row =
                unsafe { std::ptr::read_unaligned(table.add(offset).cast::<MibTcpRowOwnerPid>()) };
            if row.state == MIB_TCP_STATE_LISTEN && row.owning_pid != 0 {
                let local_port = u16::from_be((row.local_port & 0xFFFF) as u16);
                on_row(local_port, row.owning_pid);
            }
        }
    }
    true
}

/// PIDs listening on IPv4 or IPv6 TCP `port` (`GetExtendedTcpTable`),
/// matching Linux `/proc/net/tcp{,6}` attribution for worker port conflict checks.
pub fn tcp_listener_pids(port: u16) -> Option<Vec<i64>> {
    let mut pids = Vec::new();
    let v4_ok = scan_listeners(AF_INET, |local_port, owning_pid| {
        if local_port == port {
            pids.push(i64::from(owning_pid));
        }
    });
    let v6_ok = scan_listeners(AF_INET6, |local_port, owning_pid| {
        if local_port == port {
            pids.push(i64::from(owning_pid));
        }
    });
    if !v4_ok && !v6_ok {
        return None;
    }
    pids.sort_unstable();
    pids.dedup();
    Some(pids)
}

/// TCP ports currently in `LISTEN` state owned by `pid` (IPv4 + IPv6).
/// Allows `tofu-manager` to reconcile an adopted worker's real port on
/// Windows where child process argv/env cannot be read like `/proc/<pid>`.
pub fn tcp_listening_ports_for_pid(pid: u32) -> Option<Vec<u16>> {
    if pid == 0 {
        return Some(Vec::new());
    }
    let mut ports = Vec::new();
    let v4_ok = scan_listeners(AF_INET, |local_port, owning_pid| {
        if owning_pid == pid && local_port > 0 {
            ports.push(local_port);
        }
    });
    let v6_ok = scan_listeners(AF_INET6, |local_port, owning_pid| {
        if owning_pid == pid && local_port > 0 {
            ports.push(local_port);
        }
    });
    if !v4_ok && !v6_ok {
        return None;
    }
    ports.sort_unstable();
    ports.dedup();
    Some(ports)
}
