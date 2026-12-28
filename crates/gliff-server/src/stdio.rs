//! Non-blocking async stdin/stdout for `--stdio` mode.
//!
//! `tokio::io::stdin()` and `tokio::io::stdout()` delegate every read and write
//! to Tokio's blocking thread pool (`spawn_blocking`), which spawns ~5 extra
//! `tokio-rt-worker` threads and bounces data through 16 KiB temporary buffers.
//! When stdin/stdout are pipes or Unix sockets (the SSH `--stdio` case), we set
//! `O_NONBLOCK` and drive them directly on epoll via [`AsyncFd`].

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::pin::Pin;
use std::task::{ready, Context, Poll};

use rustix::fs::{fcntl_getfl, fcntl_setfl, fstat, FileType, OFlags};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};

/// An async reader over stdin: epoll-backed [`AsyncFd`] for pipes/sockets, or
/// Tokio's fallback `Stdin` for regular files.
pub enum StdioReader {
    NonBlocking(AsyncFd<File>),
    Blocking(tokio::io::Stdin),
}

/// An async writer over stdout: epoll-backed [`AsyncFd`] for pipes/sockets, or
/// Tokio's fallback `Stdout` for regular files.
pub enum StdioWriter {
    NonBlocking(AsyncFd<File>),
    Blocking(tokio::io::Stdout),
}

pub fn stdin_reader() -> StdioReader {
    match try_nonblocking_fd(io::stdin().as_fd(), Interest::READABLE) {
        Some(fd) => StdioReader::NonBlocking(fd),
        None => StdioReader::Blocking(tokio::io::stdin()),
    }
}

pub fn stdout_writer() -> StdioWriter {
    match try_nonblocking_fd(io::stdout().as_fd(), Interest::WRITABLE) {
        Some(fd) => StdioWriter::NonBlocking(fd),
        None => StdioWriter::Blocking(tokio::io::stdout()),
    }
}

fn try_nonblocking_fd(
    fd: std::os::fd::BorrowedFd<'_>,
    interest: Interest,
) -> Option<AsyncFd<File>> {
    let stat = fstat(fd).ok()?;
    let ty = FileType::from_raw_mode(stat.st_mode);
    if !matches!(ty, FileType::Fifo | FileType::Socket) {
        return None;
    }
    let dup = fd.try_clone_to_owned().ok()?;
    let flags = fcntl_getfl(&dup).ok()?;
    fcntl_setfl(&dup, flags | OFlags::NONBLOCK).ok()?;
    AsyncFd::with_interest(File::from(dup), interest).ok()
}

impl AsyncRead for StdioReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Blocking(stdin) => Pin::new(stdin).poll_read(cx, buf),
            Self::NonBlocking(fd) => loop {
                let mut guard = ready!(fd.poll_read_ready(cx))?;
                match guard.try_io(|inner| inner.get_ref().read(buf.initialize_unfilled())) {
                    Ok(Ok(n)) => {
                        buf.advance(n);
                        return Poll::Ready(Ok(()));
                    }
                    Ok(Err(e)) => return Poll::Ready(Err(e)),
                    Err(_would_block) => continue,
                }
            },
        }
    }
}

impl AsyncWrite for StdioWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Blocking(stdout) => Pin::new(stdout).poll_write(cx, buf),
            Self::NonBlocking(fd) => loop {
                let mut guard = ready!(fd.poll_write_ready(cx))?;
                match guard.try_io(|inner| inner.get_ref().write(buf)) {
                    Ok(result) => return Poll::Ready(result),
                    Err(_would_block) => continue,
                }
            },
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Blocking(stdout) => Pin::new(stdout).poll_flush(cx),
            Self::NonBlocking(_) => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Blocking(stdout) => Pin::new(stdout).poll_shutdown(cx),
            Self::NonBlocking(_) => Poll::Ready(Ok(())),
        }
    }
}
