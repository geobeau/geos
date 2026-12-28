use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerEvent {
    Sleep,
    Wake,
}

pub fn parse_power_event(line: &str) -> Option<PowerEvent> {
    if line.contains("goingToScreenSaver") {
        Some(PowerEvent::Sleep)
    } else if line.contains("outOfScreenSaver") {
        Some(PowerEvent::Wake)
    } else {
        None
    }
}

pub fn defer_suspend(secs: u32) {
    let val = secs.to_string();
    let _ = Command::new("lipc-set-prop")
        .args(["com.lab126.powerd", "deferSuspend", &val])
        .status();
}

pub fn is_powerd_sleeping() -> bool {
    let Ok(out) = Command::new("lipc-get-prop")
        .args(["com.lab126.powerd", "status"])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
    text.contains("screen saver") || text.contains("ready to suspend") || text.contains("suspended")
}

fn lipc_set_prop(publisher: &str, prop: &str, val: &str) -> bool {
    Command::new("lipc-set-prop")
        .args([publisher, prop, val])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn set_nonblocking(fd: libc::c_int) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

pub struct PowerMonitor {
    child: Option<Child>,
    reader: Option<JoinHandle<()>>,
    rx: Receiver<PowerEvent>,
    wake_read_fd: libc::c_int,
    wake_write_fd: libc::c_int,
    blanket_unloaded: bool,
    shut_down: bool,
}

impl PowerMonitor {
    pub fn start() -> Self {
        // Override any legacy launcher script that set preventScreenSaver=1.
        let prev_ok = lipc_set_prop("com.lab126.powerd", "preventScreenSaver", "0");
        let b1 = lipc_set_prop("com.lab126.blanket", "unload", "screensaver");
        let b2 = lipc_set_prop("com.lab126.blanket", "unload", "ad_screensaver");
        let blanket_unloaded = b1 || b2;
        eprintln!(
            "[kr] power: preventScreenSaver=0 ({}) blanket_unload=({}, {})",
            prev_ok, b1, b2
        );

        let mut fds = [0 as libc::c_int; 2];
        let (wake_read_fd, wake_write_fd) = if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
            set_nonblocking(fds[0]);
            set_nonblocking(fds[1]);
            (fds[0], fds[1])
        } else {
            (-1, -1)
        };

        let (tx, rx) = mpsc::channel();
        let mut child = Command::new("lipc-wait-event")
            .args([
                "-m",
                "com.lab126.powerd",
                "goingToScreenSaver,outOfScreenSaver",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok();

        let reader = child.as_mut().and_then(|c| c.stdout.take()).map(|stdout| {
            let write_fd = wake_write_fd;
            thread::spawn(move || {
                let br = BufReader::new(stdout);
                for line in br.lines().map_while(Result::ok) {
                    if let Some(ev) = parse_power_event(&line) {
                        if tx.send(ev).is_err() {
                            break;
                        }
                        if write_fd >= 0 {
                            let b: u8 = 1;
                            unsafe {
                                let _ = libc::write(
                                    write_fd,
                                    &b as *const u8 as *const libc::c_void,
                                    1,
                                );
                            }
                        }
                    }
                }
            })
        });

        Self {
            child,
            reader,
            rx,
            wake_read_fd,
            wake_write_fd,
            blanket_unloaded,
            shut_down: false,
        }
    }

    pub fn wake_fd(&self) -> libc::c_int {
        self.wake_read_fd
    }

    pub fn drain_wake_pipe(&self) {
        if self.wake_read_fd < 0 {
            return;
        }
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe {
                libc::read(
                    self.wake_read_fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }

    pub fn poll_sleep_event(&self) -> bool {
        let mut sleeping = false;
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                PowerEvent::Sleep => sleeping = true,
                PowerEvent::Wake => sleeping = false,
            }
        }
        sleeping
    }

    pub fn wait_for_wake(&self) {
        loop {
            match self.rx.recv() {
                Ok(PowerEvent::Wake) => {
                    self.drain_wake_pipe();
                    break;
                }
                Ok(PowerEvent::Sleep) => continue,
                Err(_) => break,
            }
        }
    }

    pub fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        if self.wake_read_fd >= 0 {
            unsafe {
                libc::close(self.wake_read_fd);
            }
            self.wake_read_fd = -1;
        }
        if self.wake_write_fd >= 0 {
            unsafe {
                libc::close(self.wake_write_fd);
            }
            self.wake_write_fd = -1;
        }
        if self.blanket_unloaded {
            let _ = lipc_set_prop("com.lab126.blanket", "load", "screensaver");
            self.blanket_unloaded = false;
        }
    }
}

impl Drop for PowerMonitor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_power_events() {
        assert_eq!(
            parse_power_event("[11:28:12.711741] goingToScreenSaver 2"),
            Some(PowerEvent::Sleep)
        );
        assert_eq!(
            parse_power_event("outOfScreenSaver 1"),
            Some(PowerEvent::Wake)
        );
        assert_eq!(parse_power_event("readyToSuspend 0"), None);
        assert_eq!(parse_power_event(""), None);
    }
}
