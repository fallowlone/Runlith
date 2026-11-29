use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Stops a capture even when a surviving writer has not closed the pipe.
#[derive(Clone, Default)]
pub struct PipeReadStop(Arc<AtomicBool>);

impl PipeReadStop {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A reader for process pipes. On supported Unix hosts it polls an idle
/// descriptor so the supervisor can close capture without waiting for EOF.
pub struct ChildPipe<R> {
    inner: R,
    stop: PipeReadStop,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl<R: std::os::fd::AsFd> ChildPipe<R> {
    pub fn new(inner: R, stop: PipeReadStop) -> io::Result<Self> {
        use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
        let flags = fcntl_getfl(&inner)?;
        fcntl_setfl(&inner, flags | OFlags::NONBLOCK)?;
        Ok(Self { inner, stop })
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl<R> ChildPipe<R> {
    pub fn new(inner: R, stop: PipeReadStop) -> io::Result<Self> {
        Ok(Self { inner, stop })
    }
}

impl<R: Read> Read for ChildPipe<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while !self.stop.0.load(Ordering::Relaxed) {
            match self.inner.read(buf) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                result => return result,
            }
        }
        Ok(0)
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn stops_reading_while_the_writer_is_still_open() {
        let (reader, writer) = std::io::pipe().unwrap();
        let stop = PipeReadStop::default();
        let mut reader = ChildPipe::new(reader, stop.clone()).unwrap();
        let (send, done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            send.send(reader.read(&mut [0; 1])).unwrap();
        });
        assert!(done.recv_timeout(Duration::from_millis(25)).is_err());
        stop.stop();
        let stopped = done.recv_timeout(Duration::from_secs(1));
        drop(writer);
        worker.join().unwrap();
        assert_eq!(stopped.unwrap().unwrap(), 0);
    }
}
