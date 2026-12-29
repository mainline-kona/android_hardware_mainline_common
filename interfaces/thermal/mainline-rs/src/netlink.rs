// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! Pure-Rust Linux Thermal Generic Netlink (`NETLINK_GENERIC` / `"thermal"` family) client.
//!
//! Subscribes to the kernel's `event` multicast group (`CONFIG_THERMAL_NETLINK=y`) to receive
//! immediate push notifications for trip crossings (`TZ_TRIP_UP` / `TZ_TRIP_DOWN`),
//! governor changes, and cooling device state updates without tight sysfs polling.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use log::{debug, info, warn};

// Generic Netlink constants from <linux/netlink.h> & <linux/genetlink.h>
const NETLINK_GENERIC: i32 = 16;
const NETLINK_ADD_MEMBERSHIP: i32 = 1;
const SOL_NETLINK: i32 = 270;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 0x01;
const GENL_ID_CTRL: u16 = 0x10;
const CTRL_CMD_GETFAMILY: u8 = 3;

const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const CTRL_ATTR_MCAST_GROUPS: u16 = 7;
const CTRL_ATTR_MCAST_GRP_NAME: u16 = 1;
const CTRL_ATTR_MCAST_GRP_ID: u16 = 2;

const NLA_F_NESTED: u16 = 1 << 15;
const NLA_TYPE_MASK: u16 = !(NLA_F_NESTED | (1 << 14));

// Linux <uapi/linux/thermal.h> Generic Netlink definitions
const THERMAL_GENL_FAMILY_NAME: &[u8] = b"thermal\0";
const THERMAL_GENL_EVENT_GROUP_NAME: &[u8] = b"event\0";

pub const THERMAL_GENL_ATTR_TZ_ID: u16 = 2;
pub const THERMAL_GENL_ATTR_TZ_TEMP: u16 = 3;
pub const THERMAL_GENL_ATTR_TZ_TRIP_ID: u16 = 7;
pub const THERMAL_GENL_ATTR_CDEV_ID: u16 = 13;
pub const THERMAL_GENL_ATTR_CDEV_CUR_STATE: u16 = 14;

pub const THERMAL_GENL_EVENT_TZ_TRIP_UP: u8 = 7;
pub const THERMAL_GENL_EVENT_TZ_TRIP_DOWN: u8 = 8;
pub const THERMAL_GENL_EVENT_TZ_GOV_CHANGE: u8 = 12;
pub const THERMAL_GENL_EVENT_CDEV_STATE_UPDATE: u8 = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThermalNetlinkEvent {
    TripUp { tz_id: i32, trip_id: Option<i32>, temp_mc: Option<i32> },
    TripDown { tz_id: i32, trip_id: Option<i32>, temp_mc: Option<i32> },
    GovernorChange { tz_id: i32 },
    CdevStateUpdate { cdev_id: i32, cur_state: Option<i32> },
    Other { cmd: u8 },
}

pub struct ThermalNetlinkSocket {
    fd: OwnedFd,
    family_id: u16,
    mcast_group_id: u32,
}

impl ThermalNetlinkSocket {
    /// Opens a `NETLINK_GENERIC` socket, resolves the kernel `"thermal"` family and `"event"`
    /// multicast group, and joins the group in non-blocking mode.
    pub fn connect() -> io::Result<Self> {
        let raw_fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                NETLINK_GENERIC,
            )
        };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        addr.nl_pid = 0;
        addr.nl_groups = 0;

        let rc = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_nl).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        // Apply a short receive timeout for the synchronous CTRL_CMD_GETFAMILY handshake.
        let tv = libc::timeval { tv_sec: 1, tv_usec: 0 };
        unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&tv as *const libc::timeval).cast::<libc::c_void>(),
                std::mem::size_of::<libc::timeval>() as libc::socklen_t,
            );
        }

        let (family_id, mcast_group_id) = resolve_thermal_family(fd.as_raw_fd())?;

        let rc = unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                SOL_NETLINK,
                NETLINK_ADD_MEMBERSHIP,
                (&mcast_group_id as *const u32).cast::<libc::c_void>(),
                std::mem::size_of::<u32>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        // Switch to non-blocking for epoll draining.
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
        if flags >= 0 {
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }

        info!(
            "Connected to Linux thermal genetlink (family_id={}, event_mcast_group={})",
            family_id, mcast_group_id
        );

        Ok(Self { fd, family_id, mcast_group_id })
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn family_id(&self) -> u16 {
        self.family_id
    }

    pub fn mcast_group_id(&self) -> u32 {
        self.mcast_group_id
    }

    /// Drains all currently queued netlink messages without blocking.
    pub fn drain_events(&self) -> Vec<ThermalNetlinkEvent> {
        let mut events = Vec::new();
        let mut buf = [0u8; 4096];

        loop {
            let n = unsafe {
                libc::recv(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                    0,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                warn!("Thermal netlink recv error: {}", err);
                break;
            }
            if n == 0 {
                break;
            }
            let parsed = parse_thermal_nl_packet(&buf[..n as usize], self.family_id);
            events.extend(parsed);
        }

        events
    }
}

fn align4(len: usize) -> usize {
    (len + 3) & !3
}

fn push_nla(buf: &mut Vec<u8>, nla_type: u16, payload: &[u8]) {
    let len = (4 + payload.len()) as u16;
    buf.extend_from_slice(&len.to_ne_bytes());
    buf.extend_from_slice(&nla_type.to_ne_bytes());
    buf.extend_from_slice(payload);
    let pad = align4(buf.len()) - buf.len();
    buf.resize(buf.len() + pad, 0);
}

fn resolve_thermal_family(fd: RawFd) -> io::Result<(u16, u32)> {
    let mut req = Vec::with_capacity(64);
    // Reserve nlmsghdr (16 bytes)
    req.resize(16, 0);
    // genlmsghdr: cmd, version, reserved (4 bytes)
    req.push(CTRL_CMD_GETFAMILY);
    req.push(1);
    req.extend_from_slice(&0u16.to_ne_bytes());
    // CTRL_ATTR_FAMILY_NAME = "thermal\0"
    push_nla(&mut req, CTRL_ATTR_FAMILY_NAME, THERMAL_GENL_FAMILY_NAME);

    let total_len = req.len() as u32;
    req[0..4].copy_from_slice(&total_len.to_ne_bytes());
    req[4..6].copy_from_slice(&GENL_ID_CTRL.to_ne_bytes());
    req[6..8].copy_from_slice(&NLM_F_REQUEST.to_ne_bytes());
    req[8..12].copy_from_slice(&1u32.to_ne_bytes()); // seq
    req[12..16].copy_from_slice(&0u32.to_ne_bytes()); // pid

    let sent = unsafe {
        libc::send(
            fd,
            req.as_ptr().cast::<libc::c_void>(),
            req.len(),
            0,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut resp = [0u8; 4096];
    let n = unsafe {
        libc::recv(
            fd,
            resp.as_mut_ptr().cast::<libc::c_void>(),
            resp.len(),
            0,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }

    parse_ctrl_getfamily_reply(&resp[..n as usize]).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "kernel thermal genetlink family or 'event' multicast group not found",
        )
    })
}

fn iter_nlas(mut slice: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        if slice.len() < 4 {
            return None;
        }
        let nla_len = u16::from_ne_bytes([slice[0], slice[1]]) as usize;
        let nla_type = u16::from_ne_bytes([slice[2], slice[3]]) & NLA_TYPE_MASK;
        if nla_len < 4 || nla_len > slice.len() {
            slice = &[];
            return None;
        }
        let payload = &slice[4..nla_len];
        let step = align4(nla_len).min(slice.len());
        slice = &slice[step..];
        Some((nla_type, payload))
    })
}

fn parse_u16_ne(b: &[u8]) -> Option<u16> {
    (b.len() >= 2).then(|| u16::from_ne_bytes([b[0], b[1]]))
}

fn parse_u32_ne(b: &[u8]) -> Option<u32> {
    (b.len() >= 4).then(|| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
}

fn parse_i32_ne(b: &[u8]) -> Option<i32> {
    (b.len() >= 4).then(|| i32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
}

/// Parses a `CTRL_CMD_GETFAMILY` netlink reply to extract `(family_id, event_mcast_group_id)`.
pub fn parse_ctrl_getfamily_reply(pkt: &[u8]) -> Option<(u16, u32)> {
    if pkt.len() < 20 {
        return None;
    }
    let nlmsg_len = u32::from_ne_bytes([pkt[0], pkt[1], pkt[2], pkt[3]]) as usize;
    let nlmsg_type = u16::from_ne_bytes([pkt[4], pkt[5]]);
    if nlmsg_type == NLMSG_ERROR || nlmsg_len < 20 || nlmsg_len > pkt.len() {
        return None;
    }

    let mut family_id: Option<u16> = None;
    let mut event_group_id: Option<u32> = None;

    for (attr_type, payload) in iter_nlas(&pkt[20..nlmsg_len]) {
        match attr_type {
            CTRL_ATTR_FAMILY_ID => family_id = parse_u16_ne(payload),
            CTRL_ATTR_MCAST_GROUPS => {
                for (_, grp_payload) in iter_nlas(payload) {
                    let mut grp_name: Option<&[u8]> = None;
                    let mut grp_id: Option<u32> = None;
                    for (sub_t, sub_p) in iter_nlas(grp_payload) {
                        match sub_t {
                            CTRL_ATTR_MCAST_GRP_NAME => grp_name = Some(sub_p),
                            CTRL_ATTR_MCAST_GRP_ID => grp_id = parse_u32_ne(sub_p),
                            _ => {}
                        }
                    }
                    if grp_name == Some(THERMAL_GENL_EVENT_GROUP_NAME) {
                        event_group_id = grp_id;
                    }
                }
            }
            _ => {}
        }
    }

    Some((family_id?, event_group_id?))
}

/// Parses one or more concatenated netlink messages from the thermal genetlink multicast group.
pub fn parse_thermal_nl_packet(mut pkt: &[u8], expected_family_id: u16) -> Vec<ThermalNetlinkEvent> {
    let mut out = Vec::new();

    while pkt.len() >= 16 {
        let nlmsg_len = u32::from_ne_bytes([pkt[0], pkt[1], pkt[2], pkt[3]]) as usize;
        let nlmsg_type = u16::from_ne_bytes([pkt[4], pkt[5]]);
        if nlmsg_len < 16 || nlmsg_len > pkt.len() {
            break;
        }
        if nlmsg_type == NLMSG_DONE || nlmsg_type == NLMSG_ERROR {
            let step = align4(nlmsg_len).min(pkt.len());
            pkt = &pkt[step..];
            continue;
        }

        if nlmsg_type == expected_family_id && nlmsg_len >= 20 {
            let cmd = pkt[16];
            let attrs = &pkt[20..nlmsg_len];

            let mut tz_id: Option<i32> = None;
            let mut trip_id: Option<i32> = None;
            let mut temp_mc: Option<i32> = None;
            let mut cdev_id: Option<i32> = None;
            let mut cdev_cur_state: Option<i32> = None;

            for (attr_type, payload) in iter_nlas(attrs) {
                match attr_type {
                    THERMAL_GENL_ATTR_TZ_ID => tz_id = parse_i32_ne(payload),
                    THERMAL_GENL_ATTR_TZ_TRIP_ID => trip_id = parse_i32_ne(payload),
                    THERMAL_GENL_ATTR_TZ_TEMP => temp_mc = parse_i32_ne(payload),
                    THERMAL_GENL_ATTR_CDEV_ID => cdev_id = parse_i32_ne(payload),
                    THERMAL_GENL_ATTR_CDEV_CUR_STATE => cdev_cur_state = parse_i32_ne(payload),
                    _ => {}
                }
            }

            let ev = match cmd {
                THERMAL_GENL_EVENT_TZ_TRIP_UP => tz_id.map(|id| ThermalNetlinkEvent::TripUp {
                    tz_id: id,
                    trip_id,
                    temp_mc,
                }),
                THERMAL_GENL_EVENT_TZ_TRIP_DOWN => tz_id.map(|id| ThermalNetlinkEvent::TripDown {
                    tz_id: id,
                    trip_id,
                    temp_mc,
                }),
                THERMAL_GENL_EVENT_TZ_GOV_CHANGE => {
                    tz_id.map(|id| ThermalNetlinkEvent::GovernorChange { tz_id: id })
                }
                THERMAL_GENL_EVENT_CDEV_STATE_UPDATE => {
                    cdev_id.map(|id| ThermalNetlinkEvent::CdevStateUpdate {
                        cdev_id: id,
                        cur_state: cdev_cur_state,
                    })
                }
                other => {
                    debug!("Thermal genetlink event cmd={}", other);
                    Some(ThermalNetlinkEvent::Other { cmd: other })
                }
            };
            if let Some(e) = ev {
                out.push(e);
            }
        }

        let step = align4(nlmsg_len).min(pkt.len());
        pkt = &pkt[step..];
    }

    out
}
