#![allow(dead_code)]
//! Test-only local FTP server on 127.0.0.1:0.
//!
//! Implements greetings, USER/PASS, TYPE, CWD, EPSV/PASV, NLST, SIZE, MDTM,
//! RETR, QUIT and bounded clean shutdown. Failure knobs cover dropped
//! connections and a mid-transfer RETR drop.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct FakeFtpConfig {
    pub files: HashMap<String, Vec<u8>>,
    pub dirs: HashMap<String, Vec<String>>,
    pub mtimes: HashMap<String, String>,
    pub default_mtime: String,
    pub size_unsupported: bool,
    pub mdtm_unsupported: bool,
    pub epsv_supported: bool,
    pub list_unsupported: bool,
    pub drop_next_connections: usize,
    pub fail_first_retr: usize,
    pub expected_username: Option<String>,
    pub expected_password: Option<String>,
    pub multiline_greeting: bool,
}

impl Default for FakeFtpConfig {
    fn default() -> Self {
        Self {
            files: HashMap::new(),
            dirs: HashMap::new(),
            mtimes: HashMap::new(),
            default_mtime: "20260102030405".to_string(),
            size_unsupported: false,
            mdtm_unsupported: false,
            epsv_supported: true,
            list_unsupported: false,
            drop_next_connections: 0,
            fail_first_retr: 0,
            expected_username: None,
            expected_password: None,
            multiline_greeting: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FtpStats {
    pub connections: usize,
    pub nlst: usize,
    pub list: usize,
    pub retr: usize,
    pub size: usize,
    pub mdtm: usize,
    pub cwd: usize,
    commands: HashMap<String, usize>,
}

impl FtpStats {
    pub fn command_count(&self, verb: &str) -> usize {
        *self.commands.get(&verb.to_ascii_uppercase()).unwrap_or(&0)
    }
}

#[derive(Default)]
struct Counters {
    connections: AtomicUsize,
    nlst: AtomicUsize,
    list: AtomicUsize,
    retr: AtomicUsize,
    size: AtomicUsize,
    mdtm: AtomicUsize,
    cwd: AtomicUsize,
    commands: Mutex<HashMap<String, usize>>,
}

impl Counters {
    fn record(&self, verb: &str) {
        let mut commands = self.commands.lock().unwrap();
        *commands.entry(verb.to_string()).or_insert(0) += 1;
    }

    fn snapshot(&self) -> FtpStats {
        FtpStats {
            connections: self.connections.load(Ordering::SeqCst),
            nlst: self.nlst.load(Ordering::SeqCst),
            list: self.list.load(Ordering::SeqCst),
            retr: self.retr.load(Ordering::SeqCst),
            size: self.size.load(Ordering::SeqCst),
            mdtm: self.mdtm.load(Ordering::SeqCst),
            cwd: self.cwd.load(Ordering::SeqCst),
            commands: self.commands.lock().unwrap().clone(),
        }
    }
}

struct Inner {
    config: FakeFtpConfig,
    drop_remaining: AtomicUsize,
    fail_retr_remaining: AtomicUsize,
    stop: AtomicBool,
    counters: Counters,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

pub struct FakeFtpServer {
    addr: SocketAddr,
    inner: Arc<Inner>,
    accept_thread: Option<JoinHandle<()>>,
}

impl FakeFtpServer {
    pub fn start(config: FakeFtpConfig) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let inner = Arc::new(Inner {
            drop_remaining: AtomicUsize::new(config.drop_next_connections),
            fail_retr_remaining: AtomicUsize::new(config.fail_first_retr),
            config,
            stop: AtomicBool::new(false),
            counters: Counters::default(),
            workers: Mutex::new(Vec::new()),
        });
        let accept_inner = Arc::clone(&inner);
        let accept_thread = thread::spawn(move || {
            while !accept_inner.stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accept_inner
                            .counters
                            .connections
                            .fetch_add(1, Ordering::SeqCst);
                        if accept_inner.drop_remaining.load(Ordering::SeqCst) > 0 {
                            accept_inner.drop_remaining.fetch_sub(1, Ordering::SeqCst);
                            drop(stream);
                            continue;
                        }
                        let worker_inner = Arc::clone(&accept_inner);
                        let handle = thread::spawn(move || handle_connection(stream, worker_inner));
                        accept_inner.workers.lock().unwrap().push(handle);
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            addr,
            inner,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stats(&self) -> FtpStats {
        self.inner.counters.snapshot()
    }
}

impl Drop for FakeFtpServer {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let workers: Vec<JoinHandle<()>> = {
            let mut guard = self.inner.workers.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        for handle in workers {
            let _ = handle.join();
        }
    }
}

struct SessionState {
    username: String,
    logged_in: bool,
    current_dir: String,
    data_listener: Option<TcpListener>,
}

fn handle_connection(stream: TcpStream, inner: Arc<Inner>) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let mut writer = match stream.try_clone() {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let mut reader = stream;
    if inner.config.multiline_greeting {
        let _ = write!(
            writer,
            "220-Fake FTP ready\r\nWelcome to the fake server\r\n220 Ready\r\n"
        );
    } else {
        let _ = write!(writer, "220 Fake FTP ready\r\n");
    }
    let mut state = SessionState {
        username: String::new(),
        logged_in: false,
        current_dir: "/".to_string(),
        data_listener: None,
    };

    loop {
        if inner.stop.load(Ordering::SeqCst) {
            break;
        }
        let line = match read_line(&mut reader, &inner.stop) {
            Ok(Some(line)) => line,
            Ok(None) | Err(_) => break,
        };
        if line.is_empty() {
            continue;
        }
        let (verb_raw, arg) = match line.split_once(' ') {
            Some((verb, arg)) => (verb, arg.trim_start()),
            None => (line.as_str(), ""),
        };
        let verb = verb_raw.to_ascii_uppercase();
        inner.counters.record(&verb);

        match verb.as_str() {
            "AUTH" => {
                let _ = write!(writer, "502 AUTH TLS not supported\r\n");
            }
            "PBSZ" | "PROT" | "TYPE" => {
                let _ = write!(writer, "200 OK\r\n");
            }
            "USER" => {
                state.username = arg.to_string();
                let _ = write!(writer, "331 Password required\r\n");
            }
            "PASS" => {
                let user_ok = inner
                    .config
                    .expected_username
                    .as_ref()
                    .is_none_or(|expected| expected == &state.username);
                let pass_ok = inner
                    .config
                    .expected_password
                    .as_ref()
                    .is_none_or(|expected| expected == arg);
                if user_ok && pass_ok {
                    state.logged_in = true;
                    let _ = write!(writer, "230 Logged in\r\n");
                } else {
                    let _ = write!(writer, "530 Login incorrect\r\n");
                }
            }
            "CWD" => {
                inner.counters.cwd.fetch_add(1, Ordering::SeqCst);
                if inner.config.dirs.contains_key(arg) {
                    state.current_dir = arg.to_string();
                    let _ = write!(writer, "250 Directory changed\r\n");
                } else {
                    let _ = write!(writer, "550 No such directory\r\n");
                }
            }
            "EPSV" => {
                if !inner.config.epsv_supported {
                    let _ = write!(writer, "502 EPSV not supported\r\n");
                } else {
                    match open_passive_listener() {
                        Ok(listener) => {
                            let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
                            state.data_listener = Some(listener);
                            let _ = write!(
                                writer,
                                "229 Entering Extended Passive Mode (|||{port}|)\r\n"
                            );
                        }
                        Err(_) => {
                            let _ = write!(writer, "425 Cannot open passive listener\r\n");
                        }
                    }
                }
            }
            "PASV" => match open_passive_listener() {
                Ok(listener) => {
                    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
                    state.data_listener = Some(listener);
                    let _ = write!(
                        writer,
                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                        port / 256,
                        port % 256
                    );
                }
                Err(_) => {
                    let _ = write!(writer, "425 Cannot open passive listener\r\n");
                }
            },
            "LIST" => {
                inner.counters.list.fetch_add(1, Ordering::SeqCst);
                if inner.config.list_unsupported {
                    let _ = write!(writer, "502 Command not implemented\r\n");
                    continue;
                }
                let listener = state.data_listener.take();
                let entries = inner
                    .config
                    .dirs
                    .get(&state.current_dir)
                    .cloned()
                    .unwrap_or_default();
                if transfer_listener(&mut writer, listener, &inner.stop, |data| {
                    for entry in entries {
                        let is_dir = entry.ends_with('/')
                            || inner.config.dirs.contains_key(&join_fake_path(
                                &state.current_dir,
                                entry.trim_end_matches('/'),
                            ));
                        let line = if is_dir {
                            format!(
                                "11-20-26  11:05PM       <DIR>          {}\r\n",
                                entry.trim_end_matches('/')
                            )
                        } else {
                            let full = join_fake_path(&state.current_dir, &entry);
                            let size = inner.config.files.get(&full).map_or(0, Vec::len);
                            format!("11-20-26  10:34PM {size:>15} {entry}\r\n")
                        };
                        data.write_all(line.as_bytes())?;
                    }
                    Ok(())
                })
                .is_err()
                {
                    break;
                }
            }
            "NLST" => {
                inner.counters.nlst.fetch_add(1, Ordering::SeqCst);
                let listener = state.data_listener.take();
                let entries = inner
                    .config
                    .dirs
                    .get(&state.current_dir)
                    .cloned()
                    .unwrap_or_default();
                if transfer_listener(&mut writer, listener, &inner.stop, |data| {
                    for entry in entries {
                        data.write_all(entry.as_bytes())?;
                        data.write_all(b"\r\n")?;
                    }
                    Ok(())
                })
                .is_err()
                {
                    break;
                }
            }
            "SIZE" => {
                inner.counters.size.fetch_add(1, Ordering::SeqCst);
                if inner.config.size_unsupported {
                    let _ = write!(writer, "502 SIZE not supported\r\n");
                } else if let Some(content) = inner.config.files.get(arg) {
                    let _ = write!(writer, "213 {}\r\n", content.len());
                } else {
                    let _ = write!(writer, "550 No such file\r\n");
                }
            }
            "MDTM" => {
                inner.counters.mdtm.fetch_add(1, Ordering::SeqCst);
                if inner.config.mdtm_unsupported {
                    let _ = write!(writer, "502 MDTM not supported\r\n");
                } else if inner.config.files.contains_key(arg) {
                    let mtime = inner
                        .config
                        .mtimes
                        .get(arg)
                        .unwrap_or(&inner.config.default_mtime);
                    let _ = write!(writer, "213 {mtime}\r\n");
                } else {
                    let _ = write!(writer, "550 No such file\r\n");
                }
            }
            "RETR" => {
                inner.counters.retr.fetch_add(1, Ordering::SeqCst);
                let listener = state.data_listener.take();
                let Some(content) = inner.config.files.get(arg).cloned() else {
                    let _ = write!(writer, "550 No such file\r\n");
                    continue;
                };
                let fail_remaining = inner.fail_retr_remaining.load(Ordering::SeqCst);
                if fail_remaining > 0 {
                    inner.fail_retr_remaining.fetch_sub(1, Ordering::SeqCst);
                    let Some(listener) = listener else {
                        let _ = write!(writer, "425 Use PASV first\r\n");
                        continue;
                    };
                    let _ = write!(writer, "150 Opening data connection\r\n");
                    if let Ok(mut data) = accept_with_stop(listener, &inner.stop) {
                        let half = content.len() / 2;
                        let _ = data.write_all(&content[..half]);
                        let _ = data.flush();
                    }
                    // Drop the control connection without 226 to simulate a
                    // mid-transfer network failure.
                    break;
                }
                if transfer_listener(&mut writer, listener, &inner.stop, |data| {
                    data.write_all(&content)?;
                    Ok(())
                })
                .is_err()
                {
                    break;
                }
            }
            "QUIT" => {
                let _ = write!(writer, "221 Bye\r\n");
                break;
            }
            _ => {
                let _ = write!(writer, "502 Command not implemented\r\n");
            }
        }
        let _ = state.logged_in;
    }
}

fn join_fake_path(current_dir: &str, entry: &str) -> String {
    if current_dir == "/" {
        format!("/{entry}")
    } else {
        format!("{current_dir}/{entry}")
    }
}

fn open_passive_listener() -> io::Result<TcpListener> {
    TcpListener::bind("127.0.0.1:0")
}

fn transfer_listener<F>(
    writer: &mut TcpStream,
    listener: Option<TcpListener>,
    stop: &AtomicBool,
    write_data: F,
) -> io::Result<()>
where
    F: FnOnce(&mut TcpStream) -> io::Result<()>,
{
    let Some(listener) = listener else {
        return writer.write_all(b"425 Use PASV or EPSV first\r\n");
    };
    writer.write_all(b"150 Opening data connection\r\n")?;
    let mut data = accept_with_stop(listener, stop)?;
    let _ = data.set_write_timeout(Some(Duration::from_millis(500)));
    write_data(&mut data)?;
    let _ = data.flush();
    drop(data);
    writer.write_all(b"226 Transfer complete\r\n")?;
    Ok(())
}

fn accept_with_stop(listener: TcpListener, stop: &AtomicBool) -> io::Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "server stopping",
            ));
        }
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "data timeout"));
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(error) => return Err(error),
        }
    }
}

fn read_line(reader: &mut TcpStream, stop: &AtomicBool) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 1];
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(None),
            Ok(_) => {
                if buffer[0] == b'\n' {
                    let text = String::from_utf8_lossy(&bytes)
                        .trim_end_matches('\r')
                        .to_string();
                    return Ok(Some(text));
                }
                bytes.push(buffer[0]);
                if bytes.len() > 8192 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}
