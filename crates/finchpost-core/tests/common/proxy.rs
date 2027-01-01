//! A TCP proxy that can drop connections. `std` only, so the CLI tests can include it:
//! `#[path = "../../finchpost-core/tests/common/proxy.rs"] mod proxy;`

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub struct Proxy {
    /// Connect here instead of to the target.
    pub addr: SocketAddr,
    state: Arc<State>,
    accept: Mutex<Option<JoinHandle<()>>>,
}

struct State {
    open: Mutex<Vec<TcpStream>>,
    /// Bytes the server may still send before every connection is cut.
    budget: AtomicUsize,
    down: AtomicBool,
}

impl State {
    fn cut(&self) {
        for stream in self.open.lock().unwrap().drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

impl Proxy {
    pub fn start(target: SocketAddr) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(State {
            open: Mutex::default(),
            budget: AtomicUsize::new(usize::MAX),
            down: AtomicBool::new(false),
        });
        let shared = state.clone();
        let accept = thread::spawn(move || {
            for client in listener.incoming() {
                if shared.down.load(Ordering::SeqCst) {
                    return;
                }
                let (Ok(client), Ok(server)) = (client, TcpStream::connect(target)) else {
                    continue;
                };
                shared
                    .open
                    .lock()
                    .unwrap()
                    .extend([client.try_clone().unwrap(), server.try_clone().unwrap()]);
                let (from_client, to_server) =
                    (client.try_clone().unwrap(), server.try_clone().unwrap());
                let up = shared.clone();
                thread::spawn(move || pump(from_client, to_server, &up, false));
                let down = shared.clone();
                thread::spawn(move || pump(server, client, &down, true));
            }
        });
        Proxy {
            addr,
            state,
            accept: Mutex::new(Some(accept)),
        }
    }

    /// Cuts every connection once the server has sent `bytes` more bytes, once.
    pub fn cut_after(&self, bytes: usize) {
        self.state.budget.store(bytes, Ordering::SeqCst);
    }

    /// Cuts every open connection now. New ones work.
    pub fn cut(&self) {
        self.state.cut();
    }

    /// Cuts everything and stops listening, as if the network were gone.
    pub fn shutdown(&self) {
        self.state.down.store(true, Ordering::SeqCst);
        // Wakes the accept loop, which drops the listener.
        let _ = TcpStream::connect(self.addr);
        if let Some(accept) = self.accept.lock().unwrap().take() {
            let _ = accept.join();
        }
        self.state.cut();
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn pump(mut from: TcpStream, mut to: TcpStream, state: &State, counted: bool) {
    let mut buf = [0; 4096];
    while let Ok(n @ 1..) = from.read(&mut buf) {
        let mut pass = n;
        if counted {
            let before = state
                .budget
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    Some(left.saturating_sub(n))
                })
                .unwrap();
            pass = n.min(before);
        }
        let written = to.write_all(&buf[..pass]);
        if pass < n {
            state.budget.store(usize::MAX, Ordering::SeqCst);
            state.cut();
        }
        if written.is_err() || pass < n {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Both);
    let _ = from.shutdown(Shutdown::Both);
}
