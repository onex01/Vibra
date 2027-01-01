//! Foreground public-key-only SSH diagnostics, driven outside interrupts.
//! No remote shell, filesystem access, forwarding, PTY, or password login.
use alloc::{format, vec::Vec};
use base64ct::{Base64, Encoding};
use core::fmt;
use sunset::{ChanData, ChanHandle, Event, PubKey, Runner, ServEvent, Server, SignKey};
use zeroize::{Zeroize, Zeroizing};

use super::tcp_server;

#[derive(Debug)]
pub enum Error {
    Filesystem(crate::fs::FsError),
    InvalidHostKey,
    InvalidAuthorizedKey,
    Entropy,
    Network,
    Protocol(sunset::Error),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Filesystem(e) => write!(f, "key file error ({e})"),
            Self::InvalidHostKey => f.write_str("host seed must contain exactly 32 bytes"),
            Self::InvalidAuthorizedKey => f.write_str("expected one ssh-ed25519 OpenSSH public key"),
            Self::Entropy => f.write_str("CPU entropy unavailable or failed"),
            Self::Network => f.write_str("network unavailable or TCP listener busy"),
            Self::Protocol(e) => write!(f, "SSH protocol error ({e})"),
        }
    }
}
impl From<sunset::Error> for Error {
    fn from(e: sunset::Error) -> Self { Self::Protocol(e) }
}

// getrandom's custom backend accepts uninitialised storage. Initialise it
// before constructing a byte slice and never substitute predictable entropy.
#[cfg(target_os = "none")]
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(dest: *mut u8, len: usize) -> Result<(), getrandom::Error> {
    if len == 0 { return Ok(()); }
    // SAFETY: getrandom provides a valid exclusive allocation of len bytes.
    unsafe { core::ptr::write_bytes(dest, 0, len); }
    let out = unsafe { core::slice::from_raw_parts_mut(dest, len) };
    crate::random::fill(out).map_err(|_| getrandom::Error::UNEXPECTED)
}

fn read_key(path: &str, out: &mut [u8]) -> Result<usize, Error> {
    let mut f = crate::fs::open_file(path).map_err(Error::Filesystem)?;
    let result = (|| {
        let mut len = 0;
        while len < out.len() {
            if crate::poll_cancel() { return Err(Error::Network); }
            let n = f.read(&mut out[len..]).map_err(Error::Filesystem)?;
            if n == 0 { break; }
            len += n;
        }
        Ok(len)
    })();
    let closed = f.close().map_err(Error::Filesystem);
    match result {
        Err(e) => Err(e),
        Ok(len) => { closed?; Ok(len) }
    }
}

#[path = "ssh_keys.rs"]
mod keys;

fn response(command: &str) -> Option<Vec<u8>> {
    let text = match command {
        "version" => format!("Vibra {}\n", crate::version::KERNEL_VERSION),
        "uptime" => format!("{} ms\n", crate::timer::uptime_ms()),
        "net" => {
            let ip = super::get_local_ip();
            let (rp, rb, tp, tb) = super::stats();
            format!("IPv4 {}.{}.{}.{}\nRX {} packets {} bytes\nTX {} packets {} bytes\n", ip[0],ip[1],ip[2],ip[3],rp,rb,tp,tb)
        }
        _ => return None,
    };
    Some(text.into_bytes())
}

struct Session {
    runner: Runner<'static, Server>,
    channel: Option<ChanHandle>,
    response: Vec<u8>,
    sent: usize,
    finish: u8,
    executed: bool,
    authenticated: bool,
    opened: u64,
    attempts: usize,
    input: [u8; 4096],
    start: usize,
    end: usize,
}
impl Session {
    fn new() -> Self {
        Self { runner: Runner::new_server_owned(), channel: None, response: Vec::new(), sent: 0,
            finish: 0, executed: false, authenticated: false, opened: crate::timer::uptime_ms(),
            attempts: 0, input: [0;4096], start: 0, end: 0 }
    }
    fn poll(&mut self, host: &SignKey, allowed: &[u8;32]) -> Result<bool, Error> {
        if crate::timer::uptime_ms().saturating_sub(self.opened) > if self.authenticated { 120_000 } else { 30_000 } {
            return Ok(false);
        }
        if self.start == self.end {
            self.start = 0;
            self.end = tcp_server::read(&mut self.input).map_err(|_| Error::Network)?;
        }
        if self.start < self.end {
            self.start += self.runner.input(&self.input[self.start..self.end])?;
        }
        for _ in 0..32 {
            match self.runner.progress()? {
                Event::Serv(event) => match event {
                    ServEvent::Hostkeys(request) => request.hostkeys(&[host])?,
                    ServEvent::FirstAuth(mut request) => {
                        request.set_auth_methods(false, true)?;
                        request.reject()?;
                    }
                    ServEvent::PasswordAuth(mut request) => {
                        request.set_auth_methods(false, true)?;
                        request.reject()?;
                    },
                    ServEvent::PubkeyAuth(mut request) => {
                        request.set_auth_methods(false, true)?;
                        self.attempts += 1;
                        let matches = request.username()? == "vibra"
                            && matches!(request.pubkey()?, PubKey::Ed25519(k) if k.key.0 == *allowed);
                        if matches && self.attempts <= 12 { request.allow()?; }
                        else { request.reject()?; }
                        if self.attempts > 12 { return Ok(false); }
                    }
                    ServEvent::Authenticated => self.authenticated = true,
                    ServEvent::OpenSession(request) => {
                        if self.channel.is_none() && !self.executed {
                            self.channel = Some(request.accept()?);
                        }
                        // Dropping the request rejects further channels.
                    }
                    ServEvent::SessionExec(request) => {
                        let correct_channel = self.channel.as_ref().is_some_and(|c| c.num() == request.channel());
                        if correct_channel && !self.executed {
                            if let Some(bytes) = response(request.command()?) {
                                self.response = bytes;
                                self.executed = true;
                                request.succeed()?;
                            } else { request.fail()?; }
                        } else { request.fail()?; }
                    }
                    ServEvent::Defunct => { tcp_server::close(); return Ok(true); },
                    // Request Drop handlers reject shell, PTY, subsystem and env.
                    _ => {},
                },
                Event::None => break,
                _ => {},
            }
        }
        if let Some(chan) = self.channel.as_ref() {
            self.runner.discard_read_channel(chan)?;
            if self.executed {
                if self.sent < self.response.len() {
                    self.sent += self.runner.write_channel(chan, ChanData::Normal, &self.response[self.sent..])?;
                }
                if self.sent == self.response.len() {
                    // Each step is committed only after the packet is queued.
                    // BusySend is retried after draining output on the next poll.
                    let result = match self.finish {
                        0 => self.runner.channel_exit_status(chan, 0),
                        1 => self.runner.channel_send_eof(chan),
                        2 => self.runner.close_channel(chan),
                        _ => Ok(()),
                    };
                    match result {
                        Ok(()) if self.finish < 3 => self.finish += 1,
                        Ok(()) => {},
                        Err(sunset::Error::BusySend { .. }) => {},
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            if self.runner.is_channel_closed(chan) && self.finish >= 3 && !self.runner.is_output_pending() {
                tcp_server::close();
            }
        }
        let out = self.runner.output_buf();
        if !out.is_empty() {
            let n = tcp_server::write(out).map_err(|_| Error::Network)?;
            self.runner.consume_output(n);
        }
        if tcp_server::remote_closed() && self.start == self.end {
            self.runner.close_input();
            if !self.runner.is_output_pending() { tcp_server::close(); }
        }
        Ok(true)
    }
}

/// Run until local Ctrl+C. The console remains occupied by this command.
/// Keys are read once, no filesystem writes are performed by the service.
pub fn run(host_seed_path: &str, authorized_key_path: &str, port: u16, mut report: impl FnMut(&str)) -> Result<(), Error> {
    if !super::is_initialized() || super::get_local_ip() == [0;4] { return Err(Error::Network); }
    let mut entropy = [0;4];
    crate::random::fill(&mut entropy).map_err(|_| Error::Entropy)?;
    let mut seed = Zeroizing::new([0;33]);
    let n = read_key(host_seed_path, &mut seed[..])?;
    if n != 32 { seed.zeroize(); return Err(Error::InvalidHostKey); }
    let mut raw_seed = Zeroizing::new([0;32]);
    raw_seed.copy_from_slice(&seed[..32]);
    let host = SignKey::Ed25519(sunset::ed25519_dalek::SigningKey::from_bytes(&raw_seed));
    seed.zeroize(); raw_seed.zeroize();
    let mut input = [0;1025];
    let n = read_key(authorized_key_path, &mut input)?;
    if n == input.len() { return Err(Error::InvalidAuthorizedKey); }
    let allowed = keys::authorized_key(&input[..n]).map_err(|_| Error::InvalidAuthorizedKey)?;
    tcp_server::listen_with_seq(port, u32::from_le_bytes(entropy)).map_err(|_| Error::Network)?;
    struct Stop;
    impl Drop for Stop { fn drop(&mut self) { tcp_server::stop(); } }
    let _stop = Stop;
    report(&format!("SSH listening on port {} (publickey, user vibra, Ctrl+C stops)\n", port));
    if let SignKey::Ed25519(ref k) = host {
        let mut wire = [0;51];
        wire[..19].copy_from_slice(b"\0\0\0\x0bssh-ed25519\0\0\0\x20");
        wire[19..].copy_from_slice(k.verifying_key().as_bytes());
        let mut encoded = [0;68];
        if let Ok(public) = Base64::encode(&wire, &mut encoded) {
            report(&format!("SSH host key ssh-ed25519 {}\n", public));
        }
    }
    let mut generation = 0;
    let mut session = None;
    let mut last_report = None;
    while !crate::poll_cancel() {
        super::poll_recv_once();
        super::netlog::poll();
        tcp_server::poll();
        if !tcp_server::is_connected() {
            session = None;
        } else if let Some(status) = tcp_server::status() {
            if generation != status.generation {
                generation = status.generation;
                session = Some(Session::new());
            }
            if let Some(current) = session.as_mut() {
                match current.poll(&host, &allowed) {
                    Ok(true) => {},
                    Ok(false) => {
                        tcp_server::abort();
                        session = None;
                    }
                    Err(error) => {
                        let now = crate::timer::uptime_ms();
                        if last_report.is_none_or(|last| now.saturating_sub(last) >= 1000) {
                            // Discriminants contain no remote input or key material.
                            match error {
                                Error::Protocol(e) => report(&format!("SSH rejected protocol {:?}\n", core::mem::discriminant(&e))),
                                _ => report("SSH connection closed after transport error\n"),
                            }
                            last_report = Some(now);
                        }
                        tcp_server::abort();
                        session = None;
                    }
                }
            }
        }
        core::hint::spin_loop();
    }
    Ok(())
}
