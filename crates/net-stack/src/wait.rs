//! Lets the network thread sleep until a socket or the guest has something for it.

use std::net::{Ipv4Addr, UdpSocket};
use std::os::windows::io::{AsRawSocket, RawSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows_sys::Win32::Networking::WinSock::{
    POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, POLLWRNORM, SOCKET, WSAPOLLFD, WSAPoll,
};

/// Wakes the network thread from other threads, through a private loopback socket.
pub struct Waker {
    socket: UdpSocket,
    pending: AtomicBool,
}

impl Waker {
    pub fn new() -> std::io::Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        // Connected to itself, so nobody else can send to it.
        socket.connect(socket.local_addr()?)?;
        socket.set_nonblocking(true)?;
        Ok(Self { socket, pending: AtomicBool::new(false) })
    }

    pub fn wake(&self) {
        if !self.pending.swap(true, Ordering::SeqCst) && self.socket.send(&[1]).is_err() {
            self.pending.store(false, Ordering::SeqCst);
        }
    }

    /// Call before looking for work: whatever is queued afterwards wakes the thread again.
    pub fn clear(&self) {
        let mut byte = [0u8; 8];
        while self.socket.recv(&mut byte).is_ok() {}
        self.pending.store(false, Ordering::SeqCst);
    }

    pub fn raw(&self) -> RawSocket {
        self.socket.as_raw_socket()
    }
}

/// The sockets to wait for; reused between rounds.
#[derive(Default)]
pub struct PollSet(Vec<WSAPOLLFD>);

impl PollSet {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// A socket wanted for neither is left out: Windows would report its hang-up endlessly.
    pub fn add(&mut self, socket: &impl AsRawSocket, readable: bool, writable: bool) {
        self.add_raw(socket.as_raw_socket(), readable, writable);
    }

    pub fn add_raw(&mut self, socket: RawSocket, readable: bool, writable: bool) {
        let events =
            if readable { POLLRDNORM } else { 0 } | if writable { POLLWRNORM } else { 0 };
        if events != 0 {
            self.0.push(WSAPOLLFD { fd: socket as SOCKET, events, revents: 0 });
        }
    }

    /// Waits for any of the sockets, at most `timeout`.
    pub fn wait(&mut self, timeout: Duration) {
        let millis = timeout.as_millis().clamp(1, 60_000) as i32;
        // SAFETY: the pointer and length describe our own vector, which outlives the call.
        let ready = unsafe { WSAPoll(self.0.as_mut_ptr(), self.0.len() as u32, millis) };
        let hung_up = self.0.iter().any(|s| s.revents & (POLLHUP | POLLERR | POLLNVAL) != 0);
        if ready < 0 || hung_up {
            // Windows repeats a hang-up until the last data is handled: never spin on it.
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    const LONG: Duration = Duration::from_secs(5);

    fn wait_for(waker: &Waker, timeout: Duration) -> Duration {
        let mut set = PollSet::default();
        set.add_raw(waker.raw(), true, false);
        let started = Instant::now();
        set.wait(timeout);
        started.elapsed()
    }

    #[test]
    fn sleeps_when_nothing_happens() {
        let waker = Waker::new().expect("waker");
        assert!(wait_for(&waker, Duration::from_millis(80)) >= Duration::from_millis(60));
    }

    #[test]
    fn wakes_from_another_thread() {
        let waker = Arc::new(Waker::new().expect("waker"));
        let other = Arc::clone(&waker);
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            other.wake();
        });
        assert!(wait_for(&waker, LONG) < Duration::from_secs(2));
        thread.join().expect("thread");
    }

    #[test]
    fn a_wake_before_the_wait_is_not_lost() {
        let waker = Waker::new().expect("waker");
        waker.clear();
        waker.wake();
        waker.wake();
        assert!(wait_for(&waker, LONG) < Duration::from_secs(2));
        waker.clear();
        assert!(wait_for(&waker, Duration::from_millis(80)) >= Duration::from_millis(60));
        waker.wake();
        assert!(wait_for(&waker, LONG) < Duration::from_secs(2));
    }
}
