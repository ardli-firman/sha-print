//! The IPPS sharing endpoint: IPP over HTTP over TLS (ADR 0003).
//!
//! The endpoint exists only while sharing runs: starting it binds the port and publishes its
//! certificate fingerprint, and stopping it closes the listener. Queries use the current sharing
//! selection, and authorized Print-Job requests are submitted only through the injected printer
//! adapter.

mod channel;
mod endpoint;
mod http;
pub mod protocol;

pub use channel::{
    persist_machine_credential, persist_root_machine_credential, NetworkChannel,
    CLIENT_CREDENTIAL_FILE,
};
pub use endpoint::ServerJobSnapshot;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::{rustls::ServerConfig, TlsAcceptor};

use crate::adapters::{identity::ServerIdentity, port_binding::PortBinder};
use crate::application::{
    PrintFailures, PrintJobSubmitter, PrintJobTracker, ServiceContext, SharedPrinterSource,
};
use crate::domain::{AppError, CertificateFingerprint};

/// Port the sharing endpoint listens on (ADR 0014).
pub const DEFAULT_PORT: u16 = 48631;

/// How long a client has for the TLS handshake before the connection is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a client has to send its request before the connection is dropped.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Bound live sockets before TLS handshakes or request body allocations.
const MAX_CONNECTIONS: usize = 16;

/// Serves public IPP queries and authorized Print-Job submissions for shared queues over TLS.
pub struct IppsServer {
    port: u16,
    identity: Arc<ServerIdentity>,
    channel: Arc<NetworkChannel>,
    submitter: Arc<dyn PrintJobSubmitter>,
    failures: Arc<PrintFailures>,
    tracker: Arc<PrintJobTracker>,
    jobs: Arc<endpoint::JobStore>,
    binder: PortBinder,
    bound: Mutex<Option<SocketAddr>>,
}

impl IppsServer {
    /// Builds an endpoint with its Network Channel verifier and printer-submission adapter.
    pub fn new(
        port: u16,
        identity: Arc<ServerIdentity>,
        channel: Arc<NetworkChannel>,
        submitter: Arc<dyn PrintJobSubmitter>,
        failures: Arc<PrintFailures>,
        tracker: Arc<PrintJobTracker>,
    ) -> Self {
        Self::with_port_binder(
            port,
            identity,
            channel,
            submitter,
            failures,
            tracker,
            PortBinder::system(),
        )
    }

    /// Builds the endpoint with an injected binder for lifecycle tests.
    pub fn with_port_binder(
        port: u16,
        identity: Arc<ServerIdentity>,
        channel: Arc<NetworkChannel>,
        submitter: Arc<dyn PrintJobSubmitter>,
        failures: Arc<PrintFailures>,
        tracker: Arc<PrintJobTracker>,
        binder: PortBinder,
    ) -> Self {
        Self {
            port,
            identity,
            channel,
            submitter,
            failures,
            tracker,
            jobs: Arc::new(endpoint::JobStore::default()),
            binder,
            bound: Mutex::new(None),
        }
    }
    /// The port clients are told to use.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The address the endpoint is listening on, once it is serving.
    pub fn bound_address(&self) -> Option<SocketAddr> {
        self.bound.lock().ok().and_then(|bound| *bound)
    }

    /// The value a client user approves before trusting this server.
    pub fn fingerprint(&self) -> CertificateFingerprint {
        self.identity.fingerprint()
    }

    /// Safe snapshot of active and recent print jobs received by this server.
    pub fn recent_jobs(&self) -> Vec<ServerJobSnapshot> {
        self.jobs.snapshot()
    }

    /// Cancels a pending multi-step print job on this server by its job id.
    pub fn cancel_job(&self, job_id: i32) -> Result<ServerJobSnapshot, AppError> {
        self.jobs.cancel_by_id(job_id)
    }

    /// Binds the endpoint, reports readiness, and serves clients until cancelled.
    pub async fn serve(
        &self,
        directory: Arc<dyn SharedPrinterSource>,
        context: ServiceContext,
    ) -> Result<(), AppError> {
        let tls = Arc::new(self.tls_config()?);
        let listener = self
            .binder
            .bind_tcp(SocketAddr::from((Ipv4Addr::UNSPECIFIED, self.port)))
            .await?;
        let local = listener.local_addr().map_err(|error| {
            AppError::internal(format!("cannot read the sharing endpoint address: {error}"))
        })?;
        if let Ok(mut bound) = self.bound.lock() {
            *bound = Some(local);
        }

        context.reporter().ready()?;
        log::info!("sharing endpoint listening port={}", local.port());

        let mut connections: JoinSet<()> = JoinSet::new();
        let mut shutdown = context.shutdown();
        let mut cleanup = tokio::time::interval(Duration::from_secs(30));
        cleanup.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = cleanup.tick() => self.jobs.expire(),
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
                accepted = listener.accept() => match accepted {
                    Ok((stream, peer)) => {
                        if connections.len() >= MAX_CONNECTIONS {
                            // Close excess sockets promptly; do not allocate another TLS task.
                            drop(stream);
                            continue;
                        }
                        let server_ctx = ServerClientContext {
                            tls: Arc::clone(&tls),
                            directory: Arc::clone(&directory),
                            channel: Arc::clone(&self.channel),
                            submitter: Arc::clone(&self.submitter),
                            failures: Arc::clone(&self.failures),
                            tracker: Arc::clone(&self.tracker),
                            jobs: Arc::clone(&self.jobs),
                        };
                        connections.spawn(serve_client(stream, server_ctx, peer));
                    }
                    Err(error) => log::warn!("cannot accept a client connection message={error}"),
                },
            }
        }

        // Stop accepting immediately and drop the connections still in flight: a stopped server
        // answers no client.
        connections.shutdown().await;
        self.jobs.abort_incomplete();
        if let Ok(mut bound) = self.bound.lock() {
            *bound = None;
        }
        log::info!("sharing endpoint stopped port={}", local.port());
        Ok(())
    }

    fn tls_config(&self) -> Result<ServerConfig, AppError> {
        ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![self.identity.certificate().clone()],
                self.identity.key(),
            )
            .map_err(|error| {
                AppError::internal(format!(
                    "cannot prepare the sharing endpoint certificate: {error}"
                ))
            })
    }
}

struct ServerClientContext {
    tls: Arc<ServerConfig>,
    directory: Arc<dyn SharedPrinterSource>,
    channel: Arc<NetworkChannel>,
    submitter: Arc<dyn PrintJobSubmitter>,
    failures: Arc<PrintFailures>,
    tracker: Arc<PrintJobTracker>,
    jobs: Arc<endpoint::JobStore>,
}

/// Completes the TLS handshake and answers one request.
async fn serve_client(stream: TcpStream, ctx: ServerClientContext, peer: SocketAddr) {
    let acceptor = TlsAcceptor::from(ctx.tls);
    let handshake = timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await;
    let tls_stream = match handshake {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            log::warn!("client TLS handshake failed peer={peer} message={error}");
            return;
        }
        Err(_) => {
            log::warn!("client TLS handshake timed out peer={peer}");
            return;
        }
    };

    if let Err(error) = answer_request_with_store(
        tls_stream,
        ctx.directory.as_ref(),
        ctx.channel.as_ref(),
        ctx.submitter.as_ref(),
        ctx.failures.as_ref(),
        ctx.tracker.as_ref(),
        ctx.jobs.as_ref(),
    )
    .await
    {
        log::warn!(
            "client request failed peer={peer} code={} message={error}",
            error.code_str()
        );
    }
}

/// Testable HTTP/IPPS seam with explicit channel and printer-submission ports.
pub async fn answer_request_with_jobs<S>(
    stream: S,
    directory: &dyn SharedPrinterSource,
    channel: &NetworkChannel,
    submitter: &dyn PrintJobSubmitter,
    failures: &PrintFailures,
    tracker: &PrintJobTracker,
) -> Result<(), AppError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let jobs = endpoint::JobStore::default();
    answer_request_with_store(
        stream, directory, channel, submitter, failures, tracker, &jobs,
    )
    .await
}

async fn answer_request_with_store<S>(
    stream: S,
    directory: &dyn SharedPrinterSource,
    channel: &NetworkChannel,
    submitter: &dyn PrintJobSubmitter,
    failures: &PrintFailures,
    tracker: &PrintJobTracker,
    jobs: &endpoint::JobStore,
) -> Result<(), AppError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read, mut write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);

    let head = match timeout(REQUEST_TIMEOUT, http::read_head(&mut reader)).await {
        Ok(Ok(head)) => head,
        Ok(Err(error)) => {
            log::warn!("refusing a client request status={}", error.status_line());
            return respond(&mut write, error.status_line(), "text/plain", &[]).await;
        }
        Err(_) => return Err(AppError::timeout("a client did not send a request in time")),
    };

    let length = match http::body_length(&head) {
        Ok(length) => length,
        Err(error) => {
            log::warn!("refusing a client request status={}", error.status_line());
            return respond(&mut write, error.status_line(), "text/plain", &[]).await;
        }
    };

    let request_lease = match tracker.try_acquire_request() {
        Some(lease) => lease,
        None => return respond(&mut write, "503 Service Unavailable", "text/plain", &[]).await,
    };

    // The reservation is held through decoding and submission, not just the socket read.
    let Some(_body_budget) = jobs.try_reserve_body(length) else {
        return respond(&mut write, "503 Service Unavailable", "text/plain", &[]).await;
    };
    if head.expects_continue() {
        http::send_continue(&mut write).await.map_err(write_error)?;
    }

    let body = timeout(REQUEST_TIMEOUT, http::read_body(&mut reader, length))
        .await
        .map_err(|_| AppError::timeout("a client did not send its request in time"))?
        .map_err(|error| AppError::invalid_input(format!("unreadable request body: {error}")))?;

    let authority = match head.header("host") {
        Some(host) if !host.trim().is_empty() => host.trim(),
        _ => {
            log::warn!("refusing a client request status=400 Bad Request missing Host");
            return respond(&mut write, "400 Bad Request", "text/plain", &[]).await;
        }
    };
    let (answer, _active_job_guard) = endpoint::answer_job(
        body,
        endpoint::EndpointContext {
            host: authority,
            shared: directory,
            channel,
            submitter,
            failures,
            jobs,
        },
        request_lease,
    )
    .await;
    respond(&mut write, "200 OK", http::IPP_CONTENT_TYPE, &answer).await
}

/// Writes one response and closes the connection cleanly.
///
/// The clean TLS shutdown matters: a client that sees the socket drop instead cannot tell a
/// complete answer from a truncated one.
async fn respond<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status_line: &str,
    content_type: &str,
    body: &[u8],
) -> Result<(), AppError> {
    timeout(REQUEST_TIMEOUT, async {
        http::write_response(writer, status_line, content_type, body).await?;
        writer.shutdown().await
    })
    .await
    .map_err(|_| AppError::timeout("a client did not receive its response in time"))?
    .map_err(write_error)
}

fn write_error(error: std::io::Error) -> AppError {
    AppError::internal(format!("cannot answer a client: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use crate::application::{PrintJob, PrintJobSubmitter, SharedPrinterSource};
    use crate::domain::PrinterName;

    /// Shares a fixed set of queues.
    struct FakeShared(Vec<PrinterName>);

    impl SharedPrinterSource for FakeShared {
        fn shared_printers(&self) -> Vec<PrinterName> {
            self.0.clone()
        }
    }

    struct UnavailableSubmitter;

    #[async_trait::async_trait]
    impl PrintJobSubmitter for UnavailableSubmitter {
        fn is_available(&self) -> bool {
            false
        }

        async fn submit(&self, _printer: &PrinterName, _job: PrintJob) -> Result<u32, AppError> {
            Err(AppError::unsupported(
                "printer submission is unavailable in this test",
            ))
        }
    }

    /// An IPP `Get-Printers` request as a client sends it.
    fn get_printers_request() -> Vec<u8> {
        let mut request = vec![2, 0];
        request.extend(protocol::OPERATION_GET_PRINTERS.to_be_bytes());
        request.extend(1u32.to_be_bytes());
        request.push(0x01);
        for (value_tag, name, value) in [
            (0x47, "attributes-charset", "utf-8"),
            (0x48, "attributes-natural-language", "en"),
        ] {
            request.push(value_tag);
            request.extend((name.len() as u16).to_be_bytes());
            request.extend(name.as_bytes());
            request.extend((value.len() as u16).to_be_bytes());
            request.extend(value.as_bytes());
        }
        request.push(0x03);
        request
    }

    /// Drives one exchange over an in-memory stream: the client writes `request`, the endpoint
    /// answers, and the raw answer comes back.
    async fn exchange(request: &[u8], directory: Arc<dyn SharedPrinterSource>) -> Vec<u8> {
        let (server, mut client) = tokio::io::duplex(16 * 1024);
        let channel = NetworkChannel::in_memory();
        let submitter = UnavailableSubmitter;
        let failures = PrintFailures::new();
        let tracker = PrintJobTracker::new();
        let answering = answer_request_with_jobs(
            server,
            directory.as_ref(),
            &channel,
            &submitter,
            &failures,
            &tracker,
        );
        let exchange = async move {
            client.write_all(request).await.expect("sends the request");
            let mut answer = Vec::new();
            client
                .read_to_end(&mut answer)
                .await
                .expect("reads the answer");
            answer
        };
        let (answer, result) = tokio::join!(exchange, answering);
        result.expect("answers");
        answer
    }

    fn post(body: &[u8]) -> Vec<u8> {
        let head = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: server:8631\r\nContent-Type: application/ipp\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let mut request = head.into_bytes();
        request.extend_from_slice(body);
        request
    }

    #[tokio::test]
    async fn an_ipp_post_is_answered_over_a_plain_stream() {
        let directory: Arc<dyn SharedPrinterSource> = Arc::new(FakeShared(vec![
            PrinterName::parse("Zebra").expect("valid name"),
        ]));

        let answer = exchange(&post(&get_printers_request()), directory).await;

        let text = String::from_utf8_lossy(&answer).into_owned();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Type: application/ipp\r\n"));
        assert!(text.contains("Zebra"));
        assert!(answer.ends_with(&[0x03]));
    }

    #[tokio::test]
    async fn a_non_post_is_refused_with_its_own_status() {
        let directory: Arc<dyn SharedPrinterSource> = Arc::new(FakeShared(Vec::new()));

        let answer = exchange(
            b"GET /ipp/print HTTP/1.1\r\nHost: server\r\n\r\n",
            directory,
        )
        .await;

        assert!(String::from_utf8_lossy(&answer).starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));
    }

    #[tokio::test]
    async fn a_client_that_waits_for_permission_gets_a_continue_first() {
        let directory: Arc<dyn SharedPrinterSource> = Arc::new(FakeShared(vec![
            PrinterName::parse("Zebra").expect("valid name"),
        ]));
        let body = get_printers_request();
        let head = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: server:8631\r\nContent-Type: application/ipp\r\nContent-Length: {}\r\nExpect: 100-continue\r\n\r\n",
            body.len()
        );
        let mut request = head.into_bytes();
        request.extend_from_slice(&body);

        let answer = exchange(&request, directory).await;

        let text = String::from_utf8_lossy(&answer).into_owned();
        assert!(text.starts_with("HTTP/1.1 100 Continue\r\n\r\n"));
        assert!(text.contains("HTTP/1.1 200 OK"));
    }

    #[tokio::test]
    async fn a_request_without_host_is_refused_with_400_bad_request() {
        let directory: Arc<dyn SharedPrinterSource> = Arc::new(FakeShared(Vec::new()));

        let answer = exchange(
            b"POST /ipp/print HTTP/1.1\r\nContent-Type: application/ipp\r\nContent-Length: 0\r\n\r\n",
            directory,
        )
        .await;

        let text = String::from_utf8_lossy(&answer).into_owned();
        assert!(text.starts_with("HTTP/1.1 400 Bad Request\r\n"));
    }
}
