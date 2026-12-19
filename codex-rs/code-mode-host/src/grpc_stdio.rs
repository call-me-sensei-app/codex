//! Serves one HTTP/2 gRPC connection on stdin/stdout. Stdout contains only protocol
//! bytes, and closing the connection stops the host rather than accepting another client.

use std::io;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use anyhow::Context as _;
use anyhow::Result;
use codex_code_mode_protocol::grpc::code_mode_host_server::CodeModeHostServer;
use codex_code_mode_protocol::host::MAX_FRAME_BYTES;
use futures::StreamExt;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;
use tokio_util::sync::CancellationToken;
use tonic::transport::Server;
use tonic::transport::server::Connected;

use crate::GrpcCodeModeHost;

pub(crate) async fn run(host: GrpcCodeModeHost) -> Result<()> {
    let closed = CancellationToken::new();
    let connection = StdioConnection {
        io: StdioIo::open(),
        closed: closed.clone(),
    };
    // Keep the incoming stream open while the single connection is being served.
    let incoming = futures::stream::once(async { Ok::<_, io::Error>(connection) })
        .chain(futures::stream::pending());
    let server = Server::builder()
        .add_service(
            CodeModeHostServer::new(host)
                .max_decoding_message_size(MAX_FRAME_BYTES)
                .max_encoding_message_size(MAX_FRAME_BYTES),
        )
        .serve_with_incoming(incoming);
    tokio::select! {
        result = server => result.context("code-mode gRPC stdio connection failed"),
        _ = closed.cancelled() => Ok(()),
    }
}

#[cfg(unix)]
mod unix_pipe {
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;
    use std::os::fd::OwnedFd;
    use std::os::fd::RawFd;
    use std::pin::Pin;
    use std::task::Context;
    use std::task::Poll;

    use tokio::io::AsyncRead;
    use tokio::io::AsyncWrite;
    use tokio::io::Interest;
    use tokio::io::ReadBuf;
    use tokio::io::unix::AsyncFd;

    pub(super) struct AsyncPipeStdio {
        reader: AsyncFd<OwnedFd>,
        writer: AsyncFd<OwnedFd>,
    }

    fn dup_nonblocking_fifo(fd: RawFd) -> Option<OwnedFd> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return None;
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFIFO {
            return None;
        }
        let dup_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            return None;
        }
        let owned = unsafe { OwnedFd::from_raw_fd(dup_fd) };
        let flags = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return None;
        }
        Some(owned)
    }

    impl AsyncPipeStdio {
        pub(super) fn try_open() -> Option<Self> {
            let rd = dup_nonblocking_fifo(libc::STDIN_FILENO)?;
            let wr = dup_nonblocking_fifo(libc::STDOUT_FILENO)?;
            let reader = AsyncFd::with_interest(rd, Interest::READABLE).ok()?;
            let writer = AsyncFd::with_interest(wr, Interest::WRITABLE).ok()?;
            Some(Self { reader, writer })
        }
    }

    impl AsyncRead for AsyncPipeStdio {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            loop {
                let mut guard = match self.reader.poll_read_ready(cx) {
                    Poll::Ready(Ok(g)) => g,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                };
                let dst = buf.initialize_unfilled();
                let n = unsafe {
                    libc::read(
                        self.reader.get_ref().as_raw_fd(),
                        dst.as_mut_ptr().cast(),
                        dst.len(),
                    )
                };
                if n >= 0 {
                    buf.advance(n as usize);
                    return Poll::Ready(Ok(()));
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    guard.clear_ready();
                    continue;
                }
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Poll::Ready(Err(err));
            }
        }
    }

    impl AsyncWrite for AsyncPipeStdio {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            loop {
                let mut guard = match self.writer.poll_write_ready(cx) {
                    Poll::Ready(Ok(g)) => g,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                };
                let n = unsafe {
                    libc::write(
                        self.writer.get_ref().as_raw_fd(),
                        buf.as_ptr().cast(),
                        buf.len(),
                    )
                };
                if n >= 0 {
                    return Poll::Ready(Ok(n as usize));
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    guard.clear_ready();
                    continue;
                }
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Poll::Ready(Err(err));
            }
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}

enum StdioIo {
    #[cfg(unix)]
    AsyncPipe(unix_pipe::AsyncPipeStdio),
    Fallback(tokio::io::Join<tokio::io::Stdin, tokio::io::Stdout>),
}

impl StdioIo {
    fn open() -> Self {
        #[cfg(unix)]
        if let Some(pipe) = unix_pipe::AsyncPipeStdio::try_open() {
            return Self::AsyncPipe(pipe);
        }
        Self::Fallback(tokio::io::join(tokio::io::stdin(), tokio::io::stdout()))
    }
}

struct StdioConnection {
    io: StdioIo,
    closed: CancellationToken,
}

impl Connected for StdioConnection {
    type ConnectInfo = ();

    fn connect_info(&self) -> Self::ConnectInfo {}
}

impl AsyncRead for StdioConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.io {
            #[cfg(unix)]
            StdioIo::AsyncPipe(pipe) => Pin::new(pipe).poll_read(cx, buf),
            StdioIo::Fallback(io) => Pin::new(io).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for StdioConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.io {
            #[cfg(unix)]
            StdioIo::AsyncPipe(pipe) => Pin::new(pipe).poll_write(cx, buf),
            StdioIo::Fallback(io) => Pin::new(io).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.io {
            #[cfg(unix)]
            StdioIo::AsyncPipe(pipe) => Pin::new(pipe).poll_flush(cx),
            StdioIo::Fallback(io) => Pin::new(io).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.io {
            #[cfg(unix)]
            StdioIo::AsyncPipe(pipe) => Pin::new(pipe).poll_shutdown(cx),
            StdioIo::Fallback(io) => Pin::new(io).poll_shutdown(cx),
        }
    }
}

impl Drop for StdioConnection {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}
