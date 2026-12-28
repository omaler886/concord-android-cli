//! Android root-owned TUN creation, without host-wide route or firewall changes.

use std::fs::OpenOptions;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use super::TunDevice;
use crate::options::TunOptions;

const TUNSETIFF: libc::c_int = 0x4004_54ca;
const IFF_TUN: libc::c_short = 0x0001;
const IFF_NO_PI: libc::c_short = 0x1000;
const IFF_TUN_EXCL: libc::c_short = 0x8000_u16 as libc::c_short;
const SIOCGIFFLAGS: libc::c_int = 0x8913;
const SIOCSIFFLAGS: libc::c_int = 0x8914;
const SIOCSIFADDR: libc::c_int = 0x8916;
const SIOCSIFNETMASK: libc::c_int = 0x891c;
const SIOCSIFMTU: libc::c_int = 0x8922;
const SIOCGIFINDEX: libc::c_int = 0x8933;
const IFF_UP: libc::c_short = 0x0001;

impl TunDevice {
    #[allow(
        unsafe_code,
        reason = "Android ioctl returns interface metadata through a C union"
    )]
    pub(crate) fn create_android_root(options: &TunOptions) -> io::Result<Self> {
        let name = options
            .device
            .as_deref()
            .ok_or_else(|| invalid("Android root TUN requires an interface name"))?;
        validate_name(name)?;
        if !(576..=65_535).contains(&options.mtu) {
            return Err(invalid("TUN MTU must be between 576 and 65535"));
        }
        if !options.inet6_address.is_empty() && options.mtu < 1280 {
            return Err(invalid("IPv6 requires a TUN MTU of at least 1280"));
        }

        let mut request = empty_ifreq();
        put_name(&mut request, name);
        request.ifr_ifru.ifru_flags = IFF_TUN | IFF_NO_PI | IFF_TUN_EXCL;
        let file = open_tun().map_err(|error| {
            io::Error::new(error.kind(), format!("open Android TUN device: {error}"))
        })?;
        ioctl(file.as_raw_fd(), TUNSETIFF, &mut request)
            .map_err(|error| io::Error::new(error.kind(), format!("TUNSETIFF {name}: {error}")))?;

        let returned = request.ifr_name.iter().copied().take_while(|&c| c != 0);
        if !returned.eq(name.bytes().map(|byte| byte as libc::c_char)) {
            return Err(invalid("kernel returned a different TUN interface name"));
        }

        let fd: OwnedFd = file.into();
        let mut device = Self::adopt(fd)?;
        device.name = name.to_owned();

        let ctl = control_socket(libc::AF_INET)?;
        let mut req = empty_ifreq();
        put_name(&mut req, &device.name);
        ioctl(ctl.as_raw_fd(), SIOCGIFINDEX, &mut req)?;
        // SAFETY: SIOCGIFINDEX initialized the ifreq union's ifru_ifindex member.
        let if_index = unsafe { req.ifr_ifru.ifru_ifindex };
        if if_index <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "kernel returned an invalid TUN interface index",
            ));
        }
        device.index = Some(if_index as u32);

        for prefix in &options.inet4_address {
            let IpAddr::V4(address) = prefix.addr() else {
                return Err(invalid("IPv4 address list contains an IPv6 prefix"));
            };
            set_v4_address(ctl.as_raw_fd(), &device.name, address, SIOCSIFADDR)?;
            let mask = if prefix.len() == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(prefix.len()))
            };
            set_v4_address(
                ctl.as_raw_fd(),
                &device.name,
                Ipv4Addr::from(mask),
                SIOCSIFNETMASK,
            )?;
        }
        let ctl6 = if options.inet6_address.is_empty() {
            None
        } else {
            Some(control_socket(libc::AF_INET6)?)
        };
        for prefix in &options.inet6_address {
            let IpAddr::V6(address) = prefix.addr() else {
                return Err(invalid("IPv6 address list contains an IPv4 prefix"));
            };
            set_v6_address(
                ctl6.as_ref()
                    .ok_or_else(|| io::Error::other("IPv6 control socket unavailable"))?
                    .as_raw_fd(),
                if_index,
                address.octets(),
                prefix.len(),
            )?;
        }

        let mut mtu_req = empty_ifreq();
        put_name(&mut mtu_req, &device.name);
        mtu_req.ifr_ifru.ifru_mtu = options.mtu as libc::c_int;
        ioctl(ctl.as_raw_fd(), SIOCSIFMTU, &mut mtu_req)?;

        let mut flags_req = empty_ifreq();
        put_name(&mut flags_req, &device.name);
        ioctl(ctl.as_raw_fd(), SIOCGIFFLAGS, &mut flags_req)?;
        // SAFETY: SIOCGIFFLAGS initialized ifru_flags, and this changes only the IFF_UP bit.
        unsafe { flags_req.ifr_ifru.ifru_flags |= IFF_UP };
        ioctl(ctl.as_raw_fd(), SIOCSIFFLAGS, &mut flags_req)?;
        Ok(device)
    }
}

fn open_tun() -> io::Result<std::fs::File> {
    let open = |path| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)
    };
    match open("/dev/tun") {
        Err(error) if error.kind() == io::ErrorKind::NotFound => open("/dev/net/tun"),
        result => result,
    }
}

fn validate_name(name: &str) -> io::Result<()> {
    if name.is_empty() || name.len() > 15 || name == "." || name == ".." || name == "lo" {
        return Err(invalid(
            "TUN interface name must be 1-15 ASCII bytes and not '.', '..' or 'lo'",
        ));
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return Err(invalid(
            "TUN interface name contains an unsupported character",
        ));
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn put_name(req: &mut libc::ifreq, name: &str) {
    for (slot, byte) in req.ifr_name.iter_mut().zip(name.bytes()) {
        *slot = byte as libc::c_char;
    }
}

#[allow(
    unsafe_code,
    reason = "Android TUN creation requires the kernel ioctl ABI"
)]
fn empty_ifreq() -> libc::ifreq {
    // SAFETY: ifreq is a C ABI POD; all-zero is a valid empty request.
    unsafe { std::mem::zeroed() }
}

#[allow(
    unsafe_code,
    reason = "Android TUN creation requires the kernel ioctl ABI"
)]
fn ioctl(fd: RawFd, request: libc::c_int, arg: &mut libc::ifreq) -> io::Result<()> {
    // SAFETY: fd is live and arg points to the request structure for this ioctl.
    let result = unsafe { libc::ioctl(fd, request, arg) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[allow(
    unsafe_code,
    reason = "Android interface configuration requires an IPv4 or IPv6 control socket"
)]
fn control_socket(family: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: socket takes scalar ABI arguments and returns a new owned descriptor on success.
    let fd = unsafe { libc::socket(family, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socket returned a fresh descriptor, which is transferred into OwnedFd exactly once.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[allow(
    unsafe_code,
    reason = "IPv4 interface addresses are set through the Linux ioctl ABI"
)]
fn set_v4_address(
    fd: RawFd,
    name: &str,
    address: Ipv4Addr,
    request: libc::c_int,
) -> io::Result<()> {
    let mut req = empty_ifreq();
    put_name(&mut req, name);
    // sockaddr_in begins with family, then the two port bytes, then the address.
    let mut value = libc::sockaddr {
        sa_family: libc::AF_INET as libc::sa_family_t,
        sa_data: [0; 14],
    };
    for (slot, byte) in value.sa_data.iter_mut().skip(2).zip(address.octets()) {
        *slot = byte as libc::c_char;
    }
    req.ifr_ifru.ifru_addr = value;
    // SAFETY: ifreq has a bounded NUL-terminated name and AF_INET address payload in sockaddr data.
    let result = unsafe { libc::ioctl(fd, request, &mut req) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[allow(
    unsafe_code,
    reason = "IPv6 interface addresses are set through the Linux ioctl ABI"
)]
fn set_v6_address(fd: RawFd, index: libc::c_int, address: [u8; 16], prefix: u8) -> io::Result<()> {
    // SAFETY: in6_ifreq is a C ABI POD; all-zero is its empty request.
    let mut req: libc::in6_ifreq = unsafe { std::mem::zeroed() };
    req.ifr6_addr.s6_addr = address;
    req.ifr6_prefixlen = u32::from(prefix);
    req.ifr6_ifindex = index;
    // SAFETY: fd is a live AF_INET6 control socket and req matches SIOCSIFADDR's IPv6 ABI.
    let result = unsafe { libc::ioctl(fd, SIOCSIFADDR, &mut req) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::validate_name;

    #[test]
    fn accepts_android_interface_names_with_supported_bytes() {
        for name in ["concord0", "tun-1", "tun_1", "a.b", "123456789012345"] {
            assert!(validate_name(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn rejects_invalid_android_interface_names() {
        for name in [
            "",
            ".",
            "..",
            "lo",
            "1234567890123456",
            "名字",
            "has space",
            "slash/name",
        ] {
            assert!(validate_name(name).is_err(), "{name}");
        }
    }
}
