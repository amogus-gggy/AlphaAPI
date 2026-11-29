//! Run one HTTP/1.1 request per TCP connection.

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::task::JoinSet;

#[derive(Debug, Eq, Hash, PartialEq)]
enum Failure {
    Io(ErrorKind, Option<i32>),
    Timeout(Phase),
    InvalidResponse,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Phase {
    Connect,
    Send,
    Headers,
    Body,
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind(), error.raw_os_error())
    }
}

async fn request(
    destination: SocketAddr,
    source: Option<SocketAddr>,
    request: &[u8],
    phase: &mut Phase,
) -> Result<(), Failure> {
    let mut stream = if let Some(source) = source {
        let socket = TcpSocket::new_v4()?;
        socket.bind(source)?;
        socket.connect(destination).await?
    } else {
        TcpStream::connect(destination).await?
    };
    *phase = Phase::Send;
    stream.write_all(request).await?;

    *phase = Phase::Headers;
    let mut buffer = [0; 8192];
    let mut filled = 0;
    let body_start = loop {
        let bytes = stream.read(&mut buffer[filled..]).await?;
        if bytes == 0 {
            return Err(Failure::InvalidResponse);
        }
        let scan_from = filled.saturating_sub(3);
        filled += bytes;
        if let Some(end) = buffer[scan_from..filled]
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
        {
            break scan_from + end + 4;
        }
    };
    if !buffer[..body_start].starts_with(b"HTTP/1.") || buffer.get(8..13) != Some(b" 200 ") {
        return Err(Failure::InvalidResponse);
    }
    let content_length = buffer[..body_start]
        .split(|byte| *byte == b'\n')
        .find_map(|line| {
            let colon = line.iter().position(|byte| *byte == b':')?;
            line[..colon]
                .eq_ignore_ascii_case(b"content-length")
                .then(|| {
                    std::str::from_utf8(&line[colon + 1..])
                        .ok()
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .ok_or(Failure::InvalidResponse)
                })
        })
        .transpose()?;

    let mut body_bytes = filled - body_start;
    *phase = Phase::Body;
    loop {
        let bytes = stream.read(&mut buffer).await?;
        if bytes == 0 {
            break;
        }
        body_bytes += bytes;
    }
    if content_length.is_some_and(|expected| expected != body_bytes) {
        return Err(Failure::InvalidResponse);
    }
    Ok(())
}

#[derive(Default)]
struct Totals {
    ok: usize,
    errors: HashMap<Failure, usize>,
}

async fn run(
    destination: SocketAddr,
    request_bytes: Arc<[u8]>,
    requests: usize,
    concurrency: usize,
    loopback_sources: u8,
) -> Totals {
    let mut workers = JoinSet::new();
    let started = Instant::now();
    for index in 0..concurrency {
        let count = requests / concurrency + usize::from(index < requests % concurrency);
        let source = (loopback_sources != 0).then(|| {
            let octet = (index % usize::from(loopback_sources)) as u8 + 2;
            SocketAddr::from((Ipv4Addr::new(127, 0, 0, octet), 0))
        });
        let request_bytes = request_bytes.clone();
        workers.spawn(async move {
            let mut totals = Totals::default();
            for _ in 0..count {
                let mut phase = Phase::Connect;
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    request(destination, source, &request_bytes, &mut phase),
                )
                .await
                .unwrap_or(Err(Failure::Timeout(phase)))
                {
                    Ok(()) => totals.ok += 1,
                    Err(error) => *totals.errors.entry(error).or_default() += 1,
                }
            }
            totals
        });
    }

    let mut total = Totals::default();
    while let Some(result) = workers.join_next().await {
        let result = result.expect("load worker panicked");
        total.ok += result.ok;
        for (error, count) in result.errors {
            *total.errors.entry(error).or_default() += count;
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    println!(
        "{:.0} req/s  {elapsed:.6}s  {} requests  {} errors",
        total.ok as f64 / elapsed,
        requests,
        requests - total.ok,
    );
    total
}

fn main() {
    let args: Vec<_> = std::env::args().collect();
    if !(6..=7).contains(&args.len()) {
        eprintln!("usage: connload <ip:port> <path> <requests> <concurrency> <threads> [loopback-source-count]");
        std::process::exit(2);
    }
    let destination: SocketAddr = args[1].parse().expect("invalid destination address");
    let path = &args[2];
    let requests: usize = args[3].parse().expect("invalid request count");
    let concurrency: usize = args[4].parse().expect("invalid concurrency");
    let threads: usize = args[5].parse().expect("invalid thread count");
    let sources: u8 = args.get(6).map_or(0, |value| {
        value.parse().expect("invalid loopback source count")
    });
    assert!(requests > 0 && concurrency > 0 && threads > 0);
    assert!(
        sources <= 253 && (sources == 0 || destination.is_ipv4() && destination.ip().is_loopback())
    );

    let bytes = format!("GET {path} HTTP/1.1\r\nHost: {destination}\r\nConnection: close\r\n\r\n");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()
        .expect("failed to start runtime");
    let results = runtime.block_on(run(
        destination,
        bytes.into_bytes().into(),
        requests,
        concurrency.min(requests),
        sources,
    ));
    if !results.errors.is_empty() {
        eprintln!("{:?}", results.errors);
        std::process::exit(1);
    }
}
