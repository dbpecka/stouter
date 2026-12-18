use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

/// Pacing for an accept loop after `accept` fails. Such failures mostly pass
/// on their own (out of file descriptors until connections close, a
/// connection reset before it was taken), so the loop waits a little,
/// longer each time, and carries on. Ending it instead would take the
/// listener, or the whole daemon, down over a moment's shortage, which
/// anyone able to open connections could cause on purpose.
#[derive(Default)]
pub struct AcceptBackoff {
    failures: u32,
}

impl AcceptBackoff {
    /// After a failed accept: log it (at warn the first time and as the
    /// streak doubles), then wait 10ms, doubling to about a second. Returns
    /// false if `stop` was cancelled meanwhile.
    pub async fn failed(&mut self, what: &str, err: &io::Error, stop: &tokio_util::sync::CancellationToken) -> bool {
        self.failures = self.failures.saturating_add(1);
        if self.failures.is_power_of_two() {
            tracing::warn!("{what}: accept failed ({err}), {} in a row; retrying", self.failures);
        } else {
            tracing::debug!("{what}: accept failed ({err}); retrying");
        }
        let wait = Duration::from_millis(5 << self.failures.min(8));
        tokio::select! {
            _ = tokio::time::sleep(wait) => true,
            _ = stop.cancelled() => false,
        }
    }

    /// After a successful accept.
    pub fn succeeded(&mut self, what: &str) {
        if self.failures > 0 {
            tracing::info!("{what}: accepting again after {} failed accepts", self.failures);
            self.failures = 0;
        }
    }
}

/// Buffer size for bidirectional proxy (64 KiB).
const BUF_SIZE: usize = 65536;

/// Buffer each direction of a proxied connection starts with (see
/// `copy_then_shutdown`), and the least it shrinks back to.
const FIRST_BUF_SIZE: usize = 2048;

/// Close the tunnel if no data flows in either direction for this long.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// TCP keepalive idle time for long-lived connections.
const KEEPALIVE_TIME: Duration = Duration::from_secs(30);

/// Between keepalive probes once a connection has gone quiet, and how many
/// unanswered ones mean the peer is gone: a vanished peer is noticed about a
/// minute after it went quiet (with the system defaults, 75s × 9, it took
/// over 12 minutes, holding its connections and in-flight work that long).
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios", target_os = "freebsd", windows))]
const KEEPALIVE_RETRIES: u32 = 3;

/// How long sent data may go unacknowledged before the connection is
/// dropped. Keepalive probes only a quiet connection: one with data in
/// flight to a vanished peer is retransmitted to for many minutes (about 15
/// on Linux), and a request sent on it hangs that long. See
/// [`set_retransmit_timeout`].
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos", windows))]
const USER_TIMEOUT: Duration = Duration::from_secs(60);

/// `TCP_RXT_CONNDROPTIME` from Darwin's `netinet/tcp.h` (not in `libc`):
/// seconds of retransmitting after which the connection is dropped.
#[cfg(target_os = "macos")]
const TCP_RXT_CONNDROPTIME: libc::c_int = 0x80;

/// Drop the connection once sent data has gone unacknowledged for
/// [`USER_TIMEOUT`]: `TCP_USER_TIMEOUT` on Linux (which also caps the
/// keepalive check), `TCP_RXT_CONNDROPTIME` on macOS, `TCP_MAXRT` on
/// Windows. Elsewhere, the system's own retransmission limit applies.
fn set_retransmit_timeout(stream: &TcpStream) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let _ = socket2::SockRef::from(stream).set_tcp_user_timeout(Some(USER_TIMEOUT));
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let secs = USER_TIMEOUT.as_secs() as libc::c_int;
        // SAFETY: a valid socket descriptor, and a pointer to a c_int of
        // the length given, which setsockopt only reads.
        unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                TCP_RXT_CONNDROPTIME,
                (&secs as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{setsockopt, IPPROTO_TCP, TCP_KEEPCNT, TCP_MAXRT};
        let socket = stream.as_raw_socket() as windows_sys::Win32::Networking::WinSock::SOCKET;
        // Windows sends 10 keepalive probes unless told otherwise (Windows
        // 10 1703 on); socket2 can't set the count there.
        for (option, value) in [(TCP_MAXRT, USER_TIMEOUT.as_secs() as u32), (TCP_KEEPCNT, KEEPALIVE_RETRIES)] {
            // SAFETY: a valid socket, and a pointer to a DWORD of the
            // length given, which setsockopt only reads.
            unsafe {
                setsockopt(socket, IPPROTO_TCP, option, (&value as *const u32).cast(), std::mem::size_of::<u32>() as i32);
            }
        }
    }
}

/// Configure a TCP stream for long-lived tunnel use: enable `TCP_NODELAY`
/// and `SO_KEEPALIVE` (probes after 30s idle, every 10s, 3 tries) so
/// intermediary NATs/firewalls don't silently drop idle connections, and a
/// peer that vanished is noticed within about a minute; on Linux, macOS and
/// Windows, also while data is waiting for it (see
/// [`set_retransmit_timeout`]).
pub fn configure_stream(stream: &TcpStream) {
    stream.set_nodelay(true).ok();
    let sock = socket2::SockRef::from(stream);
    let keepalive = socket2::TcpKeepalive::new().with_time(KEEPALIVE_TIME);
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios", target_os = "freebsd", windows))]
    let keepalive = keepalive.with_interval(KEEPALIVE_INTERVAL);
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    let keepalive = keepalive.with_retries(KEEPALIVE_RETRIES);
    let _ = sock.set_tcp_keepalive(&keepalive);
    set_retransmit_timeout(stream);
}

/// Bidirectional proxy with 64 KiB buffers and a 5-minute idle timeout.
///
/// Copies `a → b` and `b → a` concurrently, with buffers 8x larger than
/// tokio's default to cut read syscalls for typical HTTP payloads.
///
/// When one side stops sending (EOF), the write half of the other side is
/// shut down and the opposite direction keeps running, so a client that
/// half-closes after its request still receives the response. Returns once
/// both directions have finished, as soon as either fails, or when no data
/// has moved in *either* direction for [`IDLE_TIMEOUT`] — a long one-way
/// stream (a download, a log tail) is not idle.
pub async fn proxy_bidirectional<A, B>(a: A, b: B) -> io::Result<()>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (mut ar, mut aw) = tokio::io::split(a);
    let (mut br, mut bw) = tokio::io::split(b);
    let activity = Activity::new();

    let both = async {
        tokio::try_join!(
            copy_then_shutdown(&mut ar, &mut bw, &activity),
            copy_then_shutdown(&mut br, &mut aw, &activity),
        )
        .map(|_| ())
    };

    tokio::select! {
        result = both => result,
        () = activity.idle_for(IDLE_TIMEOUT) => Ok(()),
    }
}

/// Copy `reader` to `writer` until EOF, then shut down `writer` (a
/// half-close: the peer sees EOF but can keep sending the other way).
async fn copy_then_shutdown<R, W>(reader: &mut R, writer: &mut W, activity: &Activity) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // Only as large as the traffic needs: it starts small, doubles while
    // reads fill it, and halves again while they come in small. A node
    // holds thousands of tunnels (see MAX_TUNNELS_PER_PEER), most of them
    // carrying little most of the time; a few bytes now and then keep a
    // tunnel's buffer small.
    let mut buf = vec![0u8; FIRST_BUF_SIZE];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        activity.touch();
        // Write piecewise so a slow but progressing reader counts as activity.
        let mut chunk = &buf[..n];
        while !chunk.is_empty() {
            let written = writer.write(chunk).await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            activity.touch();
            chunk = &chunk[written..];
        }
        writer.flush().await?;
        let size = buf.len();
        if n == size && size < BUF_SIZE {
            buf.resize((size * 2).min(BUF_SIZE), 0);
        } else if n <= size / 8 && size > FIRST_BUF_SIZE {
            buf.truncate((size / 2).max(FIRST_BUF_SIZE));
            buf.shrink_to_fit();
        }
    }
    writer.shutdown().await
}

/// When data last moved in either direction of a proxied connection.
struct Activity {
    start: tokio::time::Instant,
    /// Milliseconds after `start` of the latest activity.
    last_ms: AtomicU64,
}

impl Activity {
    fn new() -> Self {
        Self { start: tokio::time::Instant::now(), last_ms: AtomicU64::new(0) }
    }

    fn touch(&self) {
        let ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_ms.fetch_max(ms, Ordering::Relaxed);
    }

    /// Resolve once nothing has happened for `limit`.
    async fn idle_for(&self, limit: Duration) {
        loop {
            let last = self.start + Duration::from_millis(self.last_ms.load(Ordering::Relaxed));
            let deadline = last + limit;
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep_until(deadline).await;
        }
    }
}

/// Make `cap_net_bind_service` effective if this process holds it (as the
/// Docker image's binary does: permitted, not effective), so the daemon can
/// bind ports below 1024 though it doesn't run as root. Permitted only: a
/// file capability marked effective made the kernel refuse to run the
/// binary at all where the capability can't be had (`docker run --cap-drop
/// ALL`, a Kubernetes securityContext dropping ALL), even to bind no low
/// port. Does nothing where the process doesn't hold it, or off Linux.
#[cfg(target_os = "linux")]
pub fn raise_bind_capability() {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: libc::c_int,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    const VERSION_3: u32 = 0x2008_0522;
    const CAP_NET_BIND_SERVICE: u32 = 1 << 10;
    let mut header = Header { version: VERSION_3, pid: 0 };
    let mut data = [Data::default(); 2];
    // SAFETY: capget/capset with a version 3 header and two data structs,
    // as the kernel expects; both stay alive across the calls.
    unsafe {
        if libc::syscall(libc::SYS_capget, &mut header as *mut Header, data.as_mut_ptr()) != 0 {
            return;
        }
        if data[0].permitted & CAP_NET_BIND_SERVICE == 0 || data[0].effective & CAP_NET_BIND_SERVICE != 0 {
            return;
        }
        data[0].effective |= CAP_NET_BIND_SERVICE;
        if libc::syscall(libc::SYS_capset, &mut header as *mut Header, data.as_ptr()) != 0 {
            tracing::debug!("couldn't make cap_net_bind_service effective: {}", std::io::Error::last_os_error());
        }
    }
}

/// See the Linux one: nothing to do elsewhere.
#[cfg(not(target_os = "linux"))]
pub fn raise_bind_capability() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes come through as sent, whatever the mix of small and large
    /// writes the buffer grows and shrinks for.
    #[tokio::test]
    async fn bytes_come_through_as_sent_as_the_buffer_grows_and_shrinks() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (mut from, to_proxy) = tokio::io::duplex(1 << 20);
        let (proxy_out, mut to) = tokio::io::duplex(1 << 20);
        let activity = Activity::new();
        let copy = async move {
            let (mut r, mut w) = (to_proxy, proxy_out);
            copy_then_shutdown(&mut r, &mut w, &activity).await
        };
        let send = async move {
            let mut sent = Vec::new();
            for round in 0u32..200 {
                let len = if round % 3 == 0 { 70_000 } else { 1 + (round as usize * 37) % 500 };
                let data: Vec<u8> = (0..len).map(|i| (i as u32 ^ round) as u8).collect();
                from.write_all(&data).await.unwrap();
                sent.extend(data);
            }
            from.shutdown().await.unwrap();
            sent
        };
        let receive = async move {
            let mut got = Vec::new();
            to.read_to_end(&mut got).await.unwrap();
            got
        };
        let (copied, sent, got) = tokio::join!(copy, send, receive);
        copied.unwrap();
        assert_eq!(got.len(), sent.len());
        assert!(got == sent, "the same bytes, in order");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_vanished_peer_is_noticed_within_about_a_minute() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        configure_stream(&stream);
        let sock = socket2::SockRef::from(&stream);
        assert!(sock.keepalive().unwrap());
        assert_eq!(sock.keepalive_time().unwrap(), KEEPALIVE_TIME);
        assert_eq!(sock.keepalive_interval().unwrap(), KEEPALIVE_INTERVAL);
        assert_eq!(sock.keepalive_retries().unwrap(), KEEPALIVE_RETRIES);
        assert_eq!(sock.tcp_user_timeout().unwrap(), Some(USER_TIMEOUT), "and with data waiting");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn unacknowledged_data_is_given_up_on_within_about_a_minute() {
        use std::os::fd::AsRawFd;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        configure_stream(&stream);
        let mut secs: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: a valid socket, and a c_int buffer of the length given.
        let rc = unsafe {
            libc::getsockopt(stream.as_raw_fd(), libc::IPPROTO_TCP, TCP_RXT_CONNDROPTIME, (&mut secs as *mut libc::c_int).cast(), &mut len)
        };
        assert_eq!(rc, 0);
        assert_eq!(secs as u64, USER_TIMEOUT.as_secs());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn unacknowledged_data_is_given_up_on_within_about_a_minute() {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{getsockopt, IPPROTO_TCP, SOCKET, TCP_KEEPCNT, TCP_MAXRT};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        configure_stream(&stream);
        let read = |option: i32| -> u32 {
            let mut value: u32 = 0;
            let mut len = std::mem::size_of::<u32>() as i32;
            // SAFETY: a valid socket, and a DWORD buffer of the length given.
            let rc = unsafe {
                getsockopt(stream.as_raw_socket() as SOCKET, IPPROTO_TCP, option, (&mut value as *mut u32).cast(), &mut len)
            };
            assert_eq!(rc, 0, "getsockopt({option})");
            value
        };
        assert_eq!(u64::from(read(TCP_MAXRT)), USER_TIMEOUT.as_secs());
        assert_eq!(read(TCP_KEEPCNT), KEEPALIVE_RETRIES);
    }
    use tokio::io::{duplex, DuplexStream};
    use tokio::time::Instant;

    /// Start a proxy between a client and a backend; returns the outer ends
    /// (what the client and backend hold) and the proxy task.
    fn proxied() -> (DuplexStream, DuplexStream, tokio::task::JoinHandle<io::Result<()>>) {
        let (client, client_side) = duplex(1 << 16);
        let (backend_side, backend) = duplex(1 << 16);
        let proxy = tokio::spawn(proxy_bidirectional(client_side, backend_side));
        (client, backend, proxy)
    }

    #[tokio::test(start_paused = true)]
    async fn one_way_stream_outlives_the_idle_timeout() {
        let (mut client, mut backend, proxy) = proxied();
        let start = Instant::now();
        // The backend streams for twice the idle timeout; the client only reads.
        let ticks = (2 * IDLE_TIMEOUT.as_secs() / 10) as usize;
        tokio::spawn(async move {
            for _ in 0..ticks {
                backend.write_all(b"tick").await.unwrap();
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
            backend.shutdown().await.unwrap();
        });
        let mut received = Vec::new();
        client.read_to_end(&mut received).await.unwrap();
        assert_eq!(received.len(), ticks * 4, "every tick arrived");
        assert!(start.elapsed() >= 2 * IDLE_TIMEOUT - Duration::from_secs(10));
        client.shutdown().await.unwrap();
        proxy.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn idle_tunnel_closes_after_the_idle_timeout() {
        let (_client, _backend, proxy) = proxied();
        let start = Instant::now();
        proxy.await.unwrap().unwrap();
        assert_eq!(start.elapsed().as_secs(), IDLE_TIMEOUT.as_secs());
    }

    #[tokio::test(start_paused = true)]
    async fn idle_timer_restarts_on_traffic() {
        let (mut client, mut backend, proxy) = proxied();
        let start = Instant::now();
        tokio::time::sleep(IDLE_TIMEOUT - Duration::from_secs(1)).await;
        client.write_all(b"x").await.unwrap();
        let mut byte = [0u8; 1];
        backend.read_exact(&mut byte).await.unwrap();
        proxy.await.unwrap().unwrap();
        assert_eq!(start.elapsed().as_secs(), 2 * IDLE_TIMEOUT.as_secs() - 1);
    }

    #[tokio::test]
    async fn half_closed_client_still_gets_the_response() {
        let (mut client, mut backend, proxy) = proxied();
        // A backend that reads the whole request (to EOF) before replying.
        let server = tokio::spawn(async move {
            let mut request = Vec::new();
            backend.read_to_end(&mut request).await.unwrap();
            backend.write_all(b"response to ").await.unwrap();
            backend.write_all(&request).await.unwrap();
            backend.shutdown().await.unwrap();
        });
        client.write_all(b"request").await.unwrap();
        client.shutdown().await.unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).await.unwrap();
        assert_eq!(response, b"response to request");
        server.await.unwrap();
        proxy.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_failed_direction_tears_down_both() {
        let (mut client, backend, proxy) = proxied();
        drop(backend);
        // Writing towards the vanished backend fails the proxy, which then
        // closes the client side too.
        client.write_all(b"data").await.unwrap();
        assert!(proxy.await.unwrap().is_err());
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).await.unwrap();
    }
}
