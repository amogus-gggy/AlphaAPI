use std::cell::RefCell;
use std::future::Future;
use std::io;
use std::net::Shutdown;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{ready, Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_uring::net::TcpStream;

const BUFFER_SIZE: usize = 8192;
const INITIAL_READ_SIZE: usize = 1024;
const RING_ENTRIES: u32 = 2048;
const READ_CACHE_SIZE: usize = 128;
const WRITE_CACHE_SIZE: usize = 128;
type ReadOperation = Pin<Box<dyn Future<Output = (io::Result<usize>, Vec<u8>)>>>;
type WriteOperation = Pin<Box<dyn Future<Output = (io::Result<()>, Vec<u8>)>>>;

thread_local! {
    static READ_BUFFERS: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
    static WRITE_BUFFERS: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

fn take_write_buffer() -> Vec<u8> {
    WRITE_BUFFERS.with(|buffers| buffers.borrow_mut().pop().unwrap_or_default())
}

fn recycle_write_buffer(mut buffer: Vec<u8>) {
    buffer.clear();
    WRITE_BUFFERS.with(|buffers| {
        let mut buffers = buffers.borrow_mut();
        if buffers.len() < WRITE_CACHE_SIZE {
            buffers.push(buffer);
        }
    });
}

pub(crate) fn runtime() -> io::Result<tokio_uring::Runtime> {
    let mut kernel = tokio_uring::uring_builder();
    kernel.setup_single_issuer().setup_coop_taskrun();

    // Probe first so an unsupported setup can fall back before Tokio allocates a runtime.
    match kernel.build(RING_ENTRIES) {
        Ok(probe) => drop(probe),
        Err(error) if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP)) => {
            kernel = tokio_uring::uring_builder();
            drop(kernel.build(RING_ENTRIES)?);
        }
        Err(error) => return Err(error),
    }
    tokio_uring::Runtime::new(
        tokio_uring::builder()
            .entries(RING_ENTRIES)
            .uring_builder(&kernel),
    )
}

/// Adapt owned completion buffers to Hyper's borrowed I/O interface.
pub(crate) struct Stream {
    socket: Rc<TcpStream>,
    read: Option<ReadOperation>,
    read_buffer: Vec<u8>,
    read_offset: usize,
    read_size: usize,
    eof: bool,
    write: Option<WriteOperation>,
}

impl Stream {
    pub(crate) fn new(socket: TcpStream) -> Self {
        Self {
            socket: Rc::new(socket),
            read: None,
            read_buffer: Vec::new(),
            read_offset: 0,
            read_size: INITIAL_READ_SIZE,
            eof: false,
            write: None,
        }
    }

    fn queue_write(&mut self, buffer: Vec<u8>) {
        let socket = self.socket.clone();
        self.write = Some(Box::pin(async move { socket.write_all(buffer).await }));
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.eof || output.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.read_offset == self.read_buffer.len() {
            if self.read.is_none() {
                let socket = self.socket.clone();
                let mut buffer = std::mem::take(&mut self.read_buffer);
                self.read_offset = 0;
                if buffer.capacity() == 0 {
                    buffer =
                        READ_BUFFERS.with(|buffers| buffers.borrow_mut().pop().unwrap_or_default());
                }
                buffer.clear();
                buffer.reserve_exact(self.read_size);
                self.read = Some(Box::pin(async move { socket.read(buffer).await }));
            }
            let (result, mut buffer) = ready!(self.read.as_mut().unwrap().as_mut().poll(cx));
            self.read = None;
            let bytes = result?;
            if bytes == self.read_size {
                self.read_size = BUFFER_SIZE;
            }
            buffer.truncate(bytes);
            self.read_buffer = buffer;
            self.read_offset = 0;
            self.eof = bytes == 0;
        }
        let count = output
            .remaining()
            .min(self.read_buffer.len() - self.read_offset);
        output.put_slice(&self.read_buffer[self.read_offset..self.read_offset + count]);
        self.read_offset += count;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        input: &[u8],
    ) -> Poll<io::Result<usize>> {
        ready!(self.as_mut().poll_flush(cx))?;
        let count = input.len().min(BUFFER_SIZE);
        if count != 0 {
            let mut buffer = take_write_buffer();
            buffer.extend_from_slice(&input[..count]);
            self.queue_write(buffer);
        }
        Poll::Ready(Ok(count))
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        input: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        ready!(self.as_mut().poll_flush(cx))?;
        let mut buffer = take_write_buffer();
        for slice in input {
            let count = slice.len().min(BUFFER_SIZE - buffer.len());
            buffer.extend_from_slice(&slice[..count]);
            if buffer.len() == BUFFER_SIZE {
                break;
            }
        }
        let count = buffer.len();
        if count == 0 {
            recycle_write_buffer(buffer);
        } else {
            self.queue_write(buffer);
        }
        Poll::Ready(Ok(count))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(write) = self.write.as_mut() {
            let (result, buffer) = ready!(write.as_mut().poll(cx));
            self.write = None;
            // Idle connections need no write storage. Storage stays owned by
            // the pending operation until the kernel has finished with it.
            recycle_write_buffer(buffer);
            result?;
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.as_mut().poll_flush(cx))?;
        Poll::Ready(self.socket.shutdown(Shutdown::Write))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if self.read.is_some() || self.write.is_some() {
            // Wake pending kernel operations so they release their owned buffers and FD.
            let _ = self.socket.shutdown(Shutdown::Both);
        }
        // Keep the small buffer cache separate from connections that needed a large read.
        if self.read_buffer.capacity() == INITIAL_READ_SIZE {
            let buffer = std::mem::take(&mut self.read_buffer);
            let _ = READ_BUFFERS.try_with(|buffers| {
                let mut buffers = buffers.borrow_mut();
                if buffers.len() < READ_CACHE_SIZE {
                    buffers.push(buffer);
                }
            });
        }
    }
}
