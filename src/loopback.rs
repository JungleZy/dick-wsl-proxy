//! Test-only TCP servers. The fixture owns the accept loop and all its
//! connections so repeated test runs never inherit an earlier listener.
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

pub(crate) struct Server {
    address: SocketAddrV4,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Server {
    pub(crate) fn start(serve: impl Fn(TcpStream) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let worker = thread::spawn(move || {
            thread::scope(|scope| {
                let serve = &serve;
                while !stopping.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((socket, _)) => {
                            socket.set_nonblocking(false).unwrap();
                            let timeout = Some(Duration::from_secs(5));
                            socket.set_read_timeout(timeout).unwrap();
                            socket.set_write_timeout(timeout).unwrap();
                            scope.spawn(move || serve(socket));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::park_timeout(Duration::from_millis(1));
                        }
                        Err(error) => panic!("loopback accept: {error}"),
                    }
                }
            });
        });
        Self {
            address,
            stop,
            worker: Some(worker),
        }
    }

    pub(crate) fn address(&self) -> SocketAddrV4 {
        self.address
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            if let Err(error) = worker.join()
                && !thread::panicking()
            {
                std::panic::resume_unwind(error);
            }
        }
    }
}
