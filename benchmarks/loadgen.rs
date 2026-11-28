//! A tiny std-only HTTP/1.1 load generator.
//!
//! Usage:
//!     rustc -O benchmarks/loadgen.rs -o /tmp/loadgen
//!     /tmp/loadgen 127.0.0.1 8000 /json 20000 32
//!
//! Threads use persistent connections and parse enough of the response to
//! know where the body ends, so the measured throughput is not distorted by a
//! GIL-bound Python load client.

use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

fn read_response(reader: &mut BufReader<TcpStream>) -> Result<bool, ()> {
    let mut content_length = 0usize;
    let mut line = String::with_capacity(128);
    reader.read_line(&mut line).map_err(|_| ())?;
    let status = line.split_ascii_whitespace().nth(1).ok_or(())?;
    let ok = status.parse::<u16>().map_err(|_| ())? == 200;
    loop {
        line.clear();
        let read = reader.read_line(&mut line).map_err(|_| ())?;
        if read == 0 {
            return Err(());
        }
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line
            .strip_prefix("content-length:")
            .or_else(|| line.strip_prefix("Content-Length:"))
        {
            content_length = value.trim().parse().map_err(|_| ())?;
        }
    }

    let mut remaining = content_length;
    let mut buffer = [0u8; 16 * 1024];
    while remaining > 0 {
        let chunk = remaining.min(buffer.len());
        let read = reader.read(&mut buffer[..chunk]).map_err(|_| ())?;
        if read == 0 {
            return Err(());
        }
        remaining -= read;
    }
    Ok(ok)
}

fn worker(port: u16, path: &str, count: usize, barrier: &Barrier, errors: &AtomicUsize) {
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n");

    let stream = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(stream) => stream,
        Err(_) => {
            errors.fetch_add(count, Ordering::Relaxed);
            barrier.wait();
            return;
        }
    };
    let _ = stream.set_nodelay(true);
    let mut writer = stream;
    let mut reader = BufReader::with_capacity(64 * 1024, writer.try_clone().unwrap());

    barrier.wait();

    for index in 0..count {
        match writer
            .write_all(request.as_bytes())
            .map_err(|_| ())
            .and_then(|_| read_response(&mut reader))
        {
            Ok(true) => {}
            Ok(false) => {
                errors.fetch_add(1, Ordering::Relaxed);
            }
            Err(()) => {
                errors.fetch_add(count - index, Ordering::Relaxed);
                return;
            }
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() != 6 {
        eprintln!("usage: loadgen <host> <port> <path> <requests> <concurrency>");
        std::process::exit(2);
    }
    let _host = &args[1];
    let port: u16 = args[2].parse().unwrap();
    let path = &args[3];
    let requests: usize = args[4].parse().unwrap();
    let concurrency: usize = args[5].parse().unwrap();
    let concurrency = concurrency.min(requests);
    if concurrency == 0 {
        eprintln!("requests and concurrency must be positive");
        std::process::exit(2);
    }
    let per_thread = requests / concurrency;
    let remainder = requests % concurrency;

    let barrier = Arc::new(Barrier::new(concurrency + 1));
    let errors = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::with_capacity(concurrency);
    for index in 0..concurrency {
        let count = per_thread + usize::from(index < remainder);
        let barrier = barrier.clone();
        let errors = errors.clone();
        let path = path.clone();
        handles.push(thread::spawn(move || {
            worker(port, &path, count, &barrier, &errors);
        }));
    }

    let started = Instant::now();
    barrier.wait();
    for handle in handles {
        handle.join().unwrap();
    }
    let elapsed = started.elapsed().as_secs_f64();
    let errors = errors.load(Ordering::Relaxed);

    println!(
        "{:.0} req/s  {:.6}s  {} requests  {} errors",
        (requests - errors) as f64 / elapsed,
        elapsed,
        requests,
        errors
    );
}
