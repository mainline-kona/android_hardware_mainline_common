// SPDX-FileCopyrightText: The LineageOS Project
// SPDX-License-Identifier: Apache-2.0

//! Hybrid `epoll` monitor combining Linux Thermal Generic Netlink events with a
//! `CLOCK_MONOTONIC` adaptive `timerfd` heartbeat (never wakes AOSD deep sleep).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use log::{info, warn};

use crate::netlink::{ThermalNetlinkEvent, ThermalNetlinkSocket};

const TOKEN_WAKEUP: u64 = 1;
const TOKEN_TIMER: u64 = 2;
const TOKEN_NETLINK: u64 = 3;

#[derive(Debug)]
pub struct MonitorStats {
    pub netlink_connected: AtomicBool,
    pub netlink_events: AtomicU64,
    pub timer_ticks: AtomicU64,
    pub current_interval_ms: AtomicU64,
}

impl MonitorStats {
    pub fn new() -> Self {
        Self {
            netlink_connected: AtomicBool::new(false),
            netlink_events: AtomicU64::new(0),
            timer_ticks: AtomicU64::new(0),
            current_interval_ms: AtomicU64::new(0),
        }
    }
}

pub struct ThermalMonitor {
    stop: Arc<AtomicBool>,
    wakeup_fd: Arc<OwnedFd>,
    stats: Arc<MonitorStats>,
    handle: Option<JoinHandle<()>>,
}

impl ThermalMonitor {
    /// Spawns the background `epoll` monitor thread.
    ///
    /// `on_poll` is called on every wakeup with `(Option<&[ThermalNetlinkEvent]>)` and returns
    /// the next desired adaptive timer interval in milliseconds (`0` disables periodic ticks
    /// until `wake()` or a netlink event arrives).
    pub fn start<F>(mut on_poll: F) -> Self
    where
        F: FnMut(&[ThermalNetlinkEvent]) -> u64 + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(MonitorStats::new());

        let wakeup_raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(wakeup_raw >= 0, "eventfd creation failed");
        let wakeup_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(wakeup_raw) });

        let stop_bg = Arc::clone(&stop);
        let wakeup_bg = Arc::clone(&wakeup_fd);
        let stats_bg = Arc::clone(&stats);

        let handle = thread::Builder::new()
            .name("thermal-monitor".to_string())
            .spawn(move || {
                run_loop(stop_bg, wakeup_bg, stats_bg, &mut on_poll);
            })
            .expect("Failed to spawn thermal-monitor thread");

        Self {
            stop,
            wakeup_fd,
            stats,
            handle: Some(handle),
        }
    }

    pub fn stats(&self) -> &Arc<MonitorStats> {
        &self.stats
    }

    /// Wakes the monitor thread immediately (e.g., when a callback registers).
    pub fn wake(&self) {
        let val: u64 = 1;
        unsafe {
            libc::write(
                self.wakeup_fd.as_raw_fd(),
                (&val as *const u64).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            );
        }
    }
}

impl Drop for ThermalMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn epoll_add(epfd: RawFd, fd: RawFd, token: u64) {
    let mut ev = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: token,
    };
    let rc = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, fd, &mut ev) };
    if rc < 0 {
        warn!("epoll_ctl ADD failed for token {}: {}", token, std::io::Error::last_os_error());
    }
}

fn arm_timerfd(tfd: RawFd, interval_ms: u64) {
    let spec = if interval_ms == 0 {
        libc::itimerspec {
            it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
            it_value: libc::timespec { tv_sec: 0, tv_nsec: 0 },
        }
    } else {
        let secs = (interval_ms / 1000) as libc::time_t;
        let nsecs = ((interval_ms % 1000) * 1_000_000) as libc::c_long;
        let ts = libc::timespec { tv_sec: secs, tv_nsec: nsecs };
        libc::itimerspec { it_interval: ts, it_value: ts }
    };
    unsafe {
        libc::timerfd_settime(tfd, 0, &spec, std::ptr::null_mut());
    }
}

fn drain_u64(fd: RawFd) {
    let mut val: u64 = 0;
    loop {
        let n = unsafe {
            libc::read(
                fd,
                (&mut val as *mut u64).cast::<libc::c_void>(),
                std::mem::size_of::<u64>(),
            )
        };
        if n <= 0 {
            break;
        }
    }
}

fn run_loop<F>(
    stop: Arc<AtomicBool>,
    wakeup_fd: Arc<OwnedFd>,
    stats: Arc<MonitorStats>,
    on_poll: &mut F,
) where
    F: FnMut(&[ThermalNetlinkEvent]) -> u64,
{
    let ep_raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if ep_raw < 0 {
        warn!("epoll_create1 failed: {}", std::io::Error::last_os_error());
        return;
    }
    let epfd = unsafe { OwnedFd::from_raw_fd(ep_raw) };

    // CLOCK_MONOTONIC never wakes the SoC from AOSD deep sleep.
    let tfd_raw = unsafe {
        libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_NONBLOCK | libc::TFD_CLOEXEC)
    };
    if tfd_raw < 0 {
        warn!("timerfd_create failed: {}", std::io::Error::last_os_error());
        return;
    }
    let timer_fd = unsafe { OwnedFd::from_raw_fd(tfd_raw) };

    epoll_add(epfd.as_raw_fd(), wakeup_fd.as_raw_fd(), TOKEN_WAKEUP);
    epoll_add(epfd.as_raw_fd(), timer_fd.as_raw_fd(), TOKEN_TIMER);

    let netlink = match ThermalNetlinkSocket::connect() {
        Ok(sock) => {
            epoll_add(epfd.as_raw_fd(), sock.as_raw_fd(), TOKEN_NETLINK);
            stats.netlink_connected.store(true, Ordering::Relaxed);
            Some(sock)
        }
        Err(err) => {
            warn!(
                "Thermal genetlink unavailable ({}) — falling back to adaptive timer-only monitoring",
                err
            );
            stats.netlink_connected.store(false, Ordering::Relaxed);
            None
        }
    };

    // Initial poll to seed forecaster and pick initial cadence.
    let mut armed_interval_ms = on_poll(&[]);
    arm_timerfd(timer_fd.as_raw_fd(), armed_interval_ms);
    stats.current_interval_ms.store(armed_interval_ms, Ordering::Relaxed);
    info!("Thermal monitor loop started (initial_interval={}ms)", armed_interval_ms);

    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 8];

    while !stop.load(Ordering::SeqCst) {
        let n = unsafe {
            libc::epoll_wait(
                epfd.as_raw_fd(),
                events.as_mut_ptr(),
                events.len() as i32,
                -1,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            warn!("epoll_wait error: {}", err);
            break;
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }

        let mut nl_events = Vec::new();
        for ev in &events[..n as usize] {
            match ev.u64 {
                TOKEN_WAKEUP => drain_u64(wakeup_fd.as_raw_fd()),
                TOKEN_TIMER => {
                    drain_u64(timer_fd.as_raw_fd());
                    stats.timer_ticks.fetch_add(1, Ordering::Relaxed);
                }
                TOKEN_NETLINK => {
                    if let Some(ref sock) = netlink {
                        let batch = sock.drain_events();
                        stats.netlink_events.fetch_add(batch.len() as u64, Ordering::Relaxed);
                        nl_events.extend(batch);
                    }
                }
                _ => {}
            }
        }

        let next_interval_ms = on_poll(&nl_events);
        if next_interval_ms != armed_interval_ms {
            arm_timerfd(timer_fd.as_raw_fd(), next_interval_ms);
            armed_interval_ms = next_interval_ms;
            stats.current_interval_ms.store(armed_interval_ms, Ordering::Relaxed);
        }
    }
}
