//! Windows ownership lookup for an IPv4 TCP listener.

use std::io;
use std::mem::{offset_of, size_of};
use std::net::{Ipv4Addr, SocketAddrV4};

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
    TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;

/// Checks a current kernel listener snapshot for an exact address and owner PID.
pub fn process_owns_ipv4_listener(pid: u32, address: SocketAddrV4) -> io::Result<bool> {
    let mut size = 0;
    let mut words = Vec::<u32>::new();
    // The required size can change between queries as listeners open and close.
    for _ in 0..4 {
        let table = if words.is_empty() {
            std::ptr::null_mut()
        } else {
            words.as_mut_ptr().cast()
        };
        // SAFETY: the API accepts null to query the required size. Otherwise
        // table is writable and aligned, with room for at least size bytes.
        let status = unsafe {
            GetExtendedTcpTable(table, &raw mut size, 0, u32::from(AF_INET), TCP_TABLE_OWNER_PID_LISTENER, 0)
        };
        match status {
            NO_ERROR => return table_contains_owner(&words, size as usize, pid, address),
            ERROR_INSUFFICIENT_BUFFER => {
                let count = (size as usize).div_ceil(size_of::<u32>());
                if count > words.len() {
                    words.try_reserve_exact(count - words.len()).map_err(io::Error::other)?;
                    words.resize(count, 0);
                }
            }
            error => return Err(io::Error::from_raw_os_error(error.cast_signed())),
        }
    }
    Err(io::Error::other("Windows TCP listener table kept changing"))
}

fn table_contains_owner(
    table: &[u32],
    size: usize,
    pid: u32,
    address: SocketAddrV4,
) -> io::Result<bool> {
    const HEADER_SIZE: usize = offset_of!(MIB_TCPTABLE_OWNER_PID, table);
    const ROW_SIZE: usize = size_of::<MIB_TCPROW_OWNER_PID>();

    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "invalid Windows TCP listener table");
    let count = *table.first().ok_or_else(malformed)? as usize;
    let reported_size = count.checked_mul(ROW_SIZE)
        .and_then(|rows| rows.checked_add(HEADER_SIZE))
        .ok_or_else(malformed)?;
    if reported_size > size {
        return Err(malformed());
    }
    let rows = table
        .get(HEADER_SIZE / size_of::<u32>()..reported_size / size_of::<u32>())
        .ok_or_else(malformed)?;

    let mut owns_exact_address = false;
    for row in rows.chunks_exact(ROW_SIZE / size_of::<u32>()) {
        let [_, ip, port, _, _, owner] = *row else {
            return Err(malformed());
        };
        let [high, low, _, _] = port.to_ne_bytes();
        if u16::from_be_bytes([high, low]) != address.port() {
            continue;
        }
        let ip = Ipv4Addr::from(ip.to_ne_bytes());
        if (ip == *address.ip() || ip.is_unspecified()) && owner != pid {
            return Ok(false);
        }
        owns_exact_address |= ip == *address.ip() && owner == pid;
    }
    Ok(owns_exact_address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_loopback_listener_ownership() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let std::net::SocketAddr::V4(addr) = listener.local_addr().unwrap() else {
            panic!("expected an IPv4 listener");
        };
        assert!(process_owns_ipv4_listener(std::process::id(), addr).unwrap());
        assert!(!process_owns_ipv4_listener(0, addr).unwrap());
        drop(listener);
        assert!(!process_owns_ipv4_listener(std::process::id(), addr).unwrap());
    }

    #[test]
    fn rejects_a_truncated_listener_table() {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1234);
        let error = table_contains_owner(&[1], 4, std::process::id(), addr).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
