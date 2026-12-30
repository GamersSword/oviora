//! A PS5 on its user selection screen, for tests without one: it answers the session request, takes the ctrl channel
//! and refuses every login (state 0x2) until `signs_in` has passed since the start; from then on it accepts the login
//! and gives a session id, and answers nothing else.
//!
//! `fake_ps5 <seconds until the sign-in> [session port]` (registration key and morning: zeros)

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use oviora_proto::rpcrypt::RpCrypt;
use oviora_proto::types::Target;

const NONCE: [u8; 16] = [7; 16];
const NONCE_B64: &str = "BwcHBwcHBwcHBwcHBwcHBw==";

pub struct FakePs5 {
    pub port: u16,
    /// Logins it was asked for
    pub logins: Arc<AtomicU32>,
}

pub fn start(port: u16, signs_in: Duration) -> std::io::Result<FakePs5> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let port = listener.local_addr()?.port();
    let logins = Arc::new(AtomicU32::new(0));
    let (count, began) = (logins.clone(), Instant::now());
    std::thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            let count = count.clone();
            std::thread::spawn(move || {
                let _ = serve(socket, &count, began, signs_in);
            });
        }
    });
    Ok(FakePs5 { port, logins })
}

fn serve(mut s: TcpStream, logins: &AtomicU32, began: Instant, signs_in: Duration) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut byte = [0u8];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut byte)? == 0 {
            return Ok(());
        }
        head.push(byte[0]);
    }
    if !String::from_utf8_lossy(&head).lines().next().unwrap_or("").contains("/ctrl") {
        return s.write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\nRP-Nonce: {NONCE_B64}\r\nRP-Version: 1.0\r\n\r\n").as_bytes());
    }
    s.write_all(b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\n\r\n")?;
    std::thread::sleep(Duration::from_millis(60));
    let crypt = RpCrypt::init_auth(Target::Ps5_1, &NONCE, &[0; 16]).expect("keys");
    let mut frame = |kind: u16, counter: u64, plain: &[u8]| {
        let mut out = (plain.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&kind.to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&crypt.encrypt(counter, plain));
        s.write_all(&out)
    };
    logins.fetch_add(1, Ordering::SeqCst);
    if began.elapsed() < signs_in {
        frame(0x5, 0, &[2])?;
    } else {
        frame(0x5, 0, &[0])?;
        let mut id = vec![0x4a, 32];
        id.extend_from_slice(b"1234567890abcdefghijklmnopqrstuv");
        frame(0x33, 1, &id)?;
    }
    // Held open until the client leaves
    let mut rest = [0u8; 512];
    while s.read(&mut rest)? > 0 {}
    Ok(())
}

#[allow(dead_code)]
fn main() {
    let arg = |i: usize| std::env::args().nth(i).and_then(|a| a.parse::<u64>().ok());
    let ps5 = start(arg(2).unwrap_or(9295) as u16, Duration::from_secs(arg(1).unwrap_or(20))).expect("port");
    println!("port {}", ps5.port);
    let mut last = 0;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let n = ps5.logins.load(Ordering::SeqCst);
        if n != last {
            println!("login {n}");
            last = n;
        }
    }
}
