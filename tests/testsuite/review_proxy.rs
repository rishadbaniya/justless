//! Review fixes for the local proxy.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

/// An HTTP/1.0 client that asks for keep-alive gets `connection: close` and, when
/// the upstream sent no length, a body that only the end of the connection ends.
/// The proxy closes the connection after it, so the client never waits.
#[test]
fn an_http10_response_without_a_length_ends_with_the_connection() {
    let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = upstream.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in upstream.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 0) && line != "\r\n" {
                line.clear();
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
            );
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let mut proxy = Command::new(env!("CARGO_BIN_EXE_justless"))
        .arg("--root")
        .arg(dir.path())
        .args(["proxy", "--no-archive", "--upstream"])
        .arg(format!("http://127.0.0.1:{port}"))
        .env_remove("ANTHROPIC_BASE_URL")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The banner's later lines must find the pipe open: `println!` panics on a
    // closed stdout.
    let mut stdout = BufReader::new(proxy.stdout.take().unwrap());
    let mut first = String::new();
    stdout.read_line(&mut first).unwrap();
    let addr = first
        .split_whitespace()
        .find(|word| word.starts_with("127.0.0.1:"))
        .unwrap_or_else(|| panic!("no address in {first:?}"))
        .to_owned();
    let mut client = TcpStream::connect(&addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    client
        .write_all(b"GET /v1/models HTTP/1.0\r\nConnection: keep-alive\r\n\r\n")
        .unwrap();
    let mut response = Vec::new();
    let read = client.read_to_end(&mut response);
    let _ = proxy.kill();
    let _ = proxy.wait();
    drop(stdout);
    let text = String::from_utf8_lossy(&response);
    assert!(
        read.is_ok(),
        "the proxy kept the connection open: {read:?}\n{text}"
    );
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
    assert!(text.ends_with("\r\n\r\nhello"), "{text}");
}
