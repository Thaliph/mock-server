//! One connection side, plain TCP or TLS (spec §4.1), behind a single type so that the HTTP/1
//! and h2 relays do not care. The TCP socket stays reachable ([`Stream::socket`]) for what only
//! the socket can say: a pending error (a reset) and the reset of the close (`SO_LINGER` 0).
//!
//! Close semantics over TLS: a FIN written is `close_notify` then FIN; a FIN read without
//! `close_notify` (a peer that just closes its socket) is read as a FIN, like a clean end; a
//! reset is a socket error and stays one.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};

use rustls::ServerConnection;
use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsStream;

/// A TCP socket shared by the two directions of a connection side (and by the error watch),
/// read and written by readiness, as the relays always did. It can start with bytes that were
/// already read (the ClientHello consumed by protocol detection), which the first reads return.
#[derive(Clone)]
pub struct Socket {
    tcp: Arc<TcpStream>,
    prefix: Arc<Mutex<Prefix>>,
}

/// Bytes read ahead and handed back, and how many of them were handed back already.
pub struct Prefix {
    bytes: Vec<u8>,
    taken: usize,
}

impl Prefix {
    /// Copies the next bytes into `buf`; false once nothing is left.
    fn take(&mut self, buf: &mut ReadBuf<'_>) -> bool {
        let rest = &self.bytes[self.taken..];
        if rest.is_empty() {
            return false;
        }
        let n = rest.len().min(buf.remaining());
        buf.put_slice(&rest[..n]);
        self.taken += n;
        true
    }
}

impl Socket {
    pub fn new(tcp: TcpStream) -> Self {
        Self::with_prefix(tcp, Vec::new())
    }

    /// A socket that reads `prefix` before anything from `tcp`.
    pub fn with_prefix(tcp: TcpStream, prefix: Vec<u8>) -> Self {
        Self {
            tcp: Arc::new(tcp),
            prefix: Arc::new(Mutex::new(Prefix {
                bytes: prefix,
                taken: 0,
            })),
        }
    }

    /// The same socket, reading `prefix` before anything from it.
    pub fn replaying(&self, prefix: Vec<u8>) -> Self {
        Self {
            tcp: self.tcp.clone(),
            prefix: Arc::new(Mutex::new(Prefix {
                bytes: prefix,
                taken: 0,
            })),
        }
    }

    pub fn tcp(&self) -> &TcpStream {
        &self.tcp
    }
}

impl AsyncRead for Socket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        {
            let mut prefix = self.prefix.lock().unwrap_or_else(|e| e.into_inner());
            if prefix.take(buf) {
                return Poll::Ready(Ok(()));
            }
        }
        loop {
            ready!(self.tcp.poll_read_ready(cx))?;
            match self.tcp.try_read(buf.initialize_unfilled()) {
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            ready!(self.tcp.poll_write_ready(cx))?;
            match self.tcp.try_write(buf) {
                Ok(n) => return Poll::Ready(Ok(n)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    /// The FIN; a socket that is already gone has nothing left to close.
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(SockRef::from(&*self.tcp).shutdown(Shutdown::Write).or_else(
            |e| match e.kind() {
                io::ErrorKind::NotConnected => Ok(()),
                _ => Err(e),
            },
        ))
    }
}

/// Server-side TLS stream backed directly by [`rustls::ServerConnection`] so the gateway can
/// finish its 4-turn handshake loop and then hand the connection to `hyper` without extra copying
/// (`GW-108`, `GW-109`, `GW-125`).
pub struct ServerTlsStream {
    socket: Socket,
    conn: ServerConnection,
    eof: bool,
    strict_eof: bool,
    shutdown_sent: bool,
}

impl ServerTlsStream {
    pub fn new(socket: Socket, conn: ServerConnection) -> Self {
        Self {
            socket,
            conn,
            eof: false,
            strict_eof: false,
            shutdown_sent: false,
        }
    }

    /// A server TLS stream for mesh connections (§7.13 "The receiver"): a FIN without
    /// `close_notify` is surfaced as `ConnectionReset` instead of a clean end.
    pub fn new_mesh(socket: Socket, conn: ServerConnection) -> Self {
        Self {
            socket,
            conn,
            eof: false,
            strict_eof: true,
            shutdown_sent: false,
        }
    }

    pub fn socket(&self) -> Socket {
        self.socket.clone()
    }

    /// The protocol that ALPN selected.
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.conn.alpn_protocol()
    }

    fn write_tls_nonblocking(&mut self, cx: &mut Context<'_>) -> io::Result<usize> {
        self.conn.write_tls(&mut SyncWrite {
            io: &mut self.socket,
            cx,
        })
    }
}

struct SyncRead<'a, 'b> {
    io: &'a mut Socket,
    cx: &'a mut Context<'b>,
}

impl Read for SyncRead<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut rb = ReadBuf::new(buf);
        match Pin::new(&mut *self.io).poll_read(self.cx, &mut rb) {
            Poll::Ready(Ok(())) => Ok(rb.filled().len()),
            Poll::Ready(Err(e)) => Err(e),
            Poll::Pending => Err(io::Error::from(io::ErrorKind::WouldBlock)),
        }
    }
}

struct SyncWrite<'a, 'b> {
    io: &'a mut Socket,
    cx: &'a mut Context<'b>,
}

impl Write for SyncWrite<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match Pin::new(&mut *self.io).poll_write(self.cx, buf) {
            Poll::Ready(r) => r,
            Poll::Pending => Err(io::Error::from(io::ErrorKind::WouldBlock)),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match Pin::new(&mut *self.io).poll_flush(self.cx) {
            Poll::Ready(r) => r,
            Poll::Pending => Err(io::Error::from(io::ErrorKind::WouldBlock)),
        }
    }
}

impl AsyncRead for ServerTlsStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        loop {
            match this.conn.reader().read(buf.initialize_unfilled()) {
                Ok(0) => return Poll::Ready(Ok(())),
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if this.eof {
                        if this.strict_eof {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::ConnectionReset,
                                "mesh peer closed without close_notify",
                            )));
                        }
                        return Poll::Ready(Ok(()));
                    }
                }
                // FIN without close_notify: clean end for gateway TLS, reset for mesh mTLS (§7.13).
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    if this.strict_eof {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::ConnectionReset,
                            "mesh peer closed without close_notify",
                        )));
                    }
                    return Poll::Ready(Ok(()));
                }
                Err(e) => return Poll::Ready(Err(e)),
            }
            if this.conn.wants_write() {
                let _ = this.write_tls_nonblocking(cx);
            }
            match this.conn.read_tls(&mut SyncRead {
                io: &mut this.socket,
                cx,
            }) {
                Ok(0) => {
                    this.eof = true;
                }
                Ok(_) => {
                    if let Err(err) = this.conn.process_new_packets() {
                        let _ = this.write_tls_nonblocking(cx);
                        return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, err)));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Poll::Pending,
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }
}

impl AsyncWrite for ServerTlsStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let this = &mut *self;
        loop {
            let written = this.conn.writer().write(buf)?;
            if written > 0 {
                if this.conn.wants_write()
                    && let Err(e) = this.write_tls_nonblocking(cx)
                    && e.kind() != io::ErrorKind::WouldBlock
                {
                    return Poll::Ready(Err(e));
                }
                return Poll::Ready(Ok(written));
            }
            // TLS send buffer is at its 16 KiB limit: flush to socket before accepting more.
            match this.write_tls_nonblocking(cx) {
                Ok(0) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Poll::Pending,
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        while this.conn.wants_write() {
            match this.write_tls_nonblocking(cx) {
                Ok(0) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Poll::Pending,
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
        Pin::new(&mut this.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.shutdown_sent {
            self.conn.send_close_notify();
            self.shutdown_sent = true;
        }
        ready!(self.as_mut().poll_flush(cx))?;
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

/// One side of a relayed connection.
pub enum Stream {
    Plain(Socket),
    Tls(Box<TlsStream<Socket>>),
    ServerTls(Box<ServerTlsStream>),
    /// A stream that reads `prefix` before anything from `inner` (the bytes protocol
    /// detection consumed from a decrypted stream).
    Replay(Prefix, Box<Stream>),
}

impl Stream {
    pub fn plain(tcp: TcpStream) -> Self {
        Self::Plain(Socket::new(tcp))
    }

    /// A plain stream that reads `prefix` before anything from `tcp`.
    pub fn plain_with_prefix(tcp: TcpStream, prefix: Vec<u8>) -> Self {
        Self::Plain(Socket::with_prefix(tcp, prefix))
    }

    pub fn tls(tls: TlsStream<Socket>) -> Self {
        Self::Tls(Box::new(tls))
    }

    pub fn server_tls(tls: ServerTlsStream) -> Self {
        Self::ServerTls(Box::new(tls))
    }

    /// `self`, reading `prefix` first.
    pub fn with_prefix(self, prefix: Vec<u8>) -> Self {
        Self::Replay(
            Prefix {
                bytes: prefix,
                taken: 0,
            },
            Box::new(self),
        )
    }

    /// The TCP socket under the stream.
    pub fn socket(&self) -> Socket {
        match self {
            Self::Plain(socket) => socket.clone(),
            Self::Tls(tls) => tls.get_ref().0.clone(),
            Self::ServerTls(tls) => tls.socket(),
            Self::Replay(_, inner) => inner.socket(),
        }
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(socket) => Pin::new(socket).poll_read(cx, buf),
            Self::Tls(tls) => match ready!(Pin::new(tls).poll_read(cx, buf)) {
                // A FIN without `close_notify`: the peer is done writing.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Poll::Ready(Ok(())),
                r => Poll::Ready(r),
            },
            Self::ServerTls(tls) => Pin::new(&mut **tls).poll_read(cx, buf),
            Self::Replay(prefix, inner) => {
                if prefix.take(buf) {
                    return Poll::Ready(Ok(()));
                }
                Pin::new(&mut **inner).poll_read(cx, buf)
            }
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(socket) => Pin::new(socket).poll_write(cx, buf),
            Self::Tls(tls) => Pin::new(tls).poll_write(cx, buf),
            Self::ServerTls(tls) => Pin::new(&mut **tls).poll_write(cx, buf),
            Self::Replay(_, inner) => Pin::new(&mut **inner).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(socket) => Pin::new(socket).poll_flush(cx),
            Self::Tls(tls) => Pin::new(tls).poll_flush(cx),
            Self::ServerTls(tls) => Pin::new(&mut **tls).poll_flush(cx),
            Self::Replay(_, inner) => Pin::new(&mut **inner).poll_flush(cx),
        }
    }

    /// A FIN; over TLS `close_notify` first.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(socket) => Pin::new(socket).poll_shutdown(cx),
            Self::Tls(tls) => Pin::new(tls).poll_shutdown(cx),
            Self::ServerTls(tls) => Pin::new(&mut **tls).poll_shutdown(cx),
            Self::Replay(_, inner) => Pin::new(&mut **inner).poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod mesh_eof_tests {
    use std::io;
    use std::sync::Arc;

    use rcgen::{CertificateParams, KeyPair};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use rustls::{ClientConfig, RootCertStore, ServerConfig, ServerConnection};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::TlsConnector;

    use super::{ServerTlsStream, Socket};

    fn test_configs() -> (Arc<ServerConfig>, Arc<ClientConfig>) {
        let kp = KeyPair::generate().unwrap();
        let params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        let cert = params.self_signed(&kp).unwrap();
        let cert_der = CertificateDer::from(cert.der().to_vec());
        let key: PrivateKeyDer<'static> = PrivatePkcs8KeyDer::from(kp.serialize_der()).into();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key)
            .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (Arc::new(server), Arc::new(client))
    }

    async fn handshake_pair(
        server_cfg: Arc<ServerConfig>,
        client_cfg: Arc<ClientConfig>,
        strict_eof: bool,
    ) -> (ServerTlsStream, tokio_rustls::client::TlsStream<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client_fut = async {
            let tcp = TcpStream::connect(addr).await.unwrap();
            let connector = TlsConnector::from(client_cfg);
            connector
                .connect(ServerName::try_from("localhost").unwrap(), tcp)
                .await
                .unwrap()
        };
        let server_fut = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = Socket::new(tcp);
            let mut conn = ServerConnection::new(server_cfg).unwrap();
            let mut buf = [0u8; 4096];
            while conn.is_handshaking() {
                while conn.wants_write() {
                    let mut out = Vec::new();
                    conn.write_tls(&mut out).unwrap();
                    socket.write_all(&out).await.unwrap();
                }
                if conn.wants_read() {
                    let n = socket.read(&mut buf).await.unwrap();
                    let mut slice = &buf[..n];
                    while !slice.is_empty() {
                        let c = conn.read_tls(&mut slice).unwrap();
                        if c == 0 {
                            break;
                        }
                    }
                    conn.process_new_packets().unwrap();
                }
            }
            while conn.wants_write() {
                let mut out = Vec::new();
                conn.write_tls(&mut out).unwrap();
                socket.write_all(&out).await.unwrap();
            }
            if strict_eof {
                ServerTlsStream::new_mesh(socket, conn)
            } else {
                ServerTlsStream::new(socket, conn)
            }
        };
        tokio::join!(server_fut, client_fut)
    }

    #[tokio::test]
    async fn mesh_server_stream_close_notify_is_eof_and_raw_fin_is_reset() {
        let (server_cfg, client_cfg) = test_configs();

        // 1. Clean close_notify -> Ok(0).
        let (mut server, mut client) =
            handshake_pair(server_cfg.clone(), client_cfg.clone(), true).await;
        client.shutdown().await.unwrap();
        let mut buf = [0u8; 16];
        let n = server.read(&mut buf).await.unwrap();
        assert_eq!(n, 0, "close_notify must produce clean EOF");

        // 2. Raw TCP FIN without close_notify -> ConnectionReset on mesh stream.
        let (mut server, client) = handshake_pair(server_cfg, client_cfg, true).await;
        let (mut tcp, _) = client.into_inner();
        tcp.shutdown().await.unwrap();
        let err = server.read(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset, "got {err:?}");
    }
}
