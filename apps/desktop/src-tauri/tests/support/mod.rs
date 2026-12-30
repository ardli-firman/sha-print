//! Helpers the integration tests share: a printer catalog the test controls, the real sharing
//! runtime over it, and an IPPS client that talks to the endpoint the way a client would.

// Each integration test is its own crate and uses a different part of these helpers.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use shaprint_desktop::adapters::discovery::MdnsAdvertiser;
use shaprint_desktop::adapters::ipps::NetworkChannel;
use shaprint_desktop::adapters::{IppsServer, ServerIdentity, ServerSharingService};
use shaprint_desktop::application::{
    ElevationBroker, LocalPrinterCatalog, PrintFailures, PrintJob, PrintJobSubmitter, Setup,
    Sharing,
};
use shaprint_desktop::domain::{
    AppError, ClientQueueRequest, PrinterName, SetupAction, SetupFailure,
};

/// A catalog over a fixed set of queues, standing in for the Windows spooler.
pub struct FakeCatalog {
    queues: Vec<PrinterName>,
}

impl FakeCatalog {
    pub fn new(names: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            queues: names
                .iter()
                .map(|name| PrinterName::parse(name).expect("valid printer name"))
                .collect(),
        })
    }
}

#[async_trait]
impl LocalPrinterCatalog for FakeCatalog {
    async fn local_printers(&self) -> Result<Vec<PrinterName>, AppError> {
        Ok(self.queues.clone())
    }
}

struct UnavailableSubmitter;

#[async_trait]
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

/// A directory unique to one test.
pub fn temporary_directory(name: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("shaprint-{name}-{}-{unique}", std::process::id()))
}

/// The sharing configuration over `queues` and the endpoint that serves it.
///
/// The endpoint binds port 0, so tests can run in parallel and find the port they were given.
pub fn sharing_runtime(queues: &[&str]) -> (Arc<Sharing>, Arc<IppsServer>) {
    sharing_runtime_on(queues, 0)
}

/// The persistent sharing configuration over `queues` using `data_dir`.
pub fn sharing_runtime_persistent(
    queues: &[&str],
    data_dir: &std::path::Path,
) -> (Arc<Sharing>, Arc<IppsServer>) {
    sharing_runtime_persistent_on(queues, data_dir, 0)
}

/// The persistent sharing configuration over `queues` using `data_dir` and a specific `port`.
pub fn sharing_runtime_persistent_on(
    queues: &[&str],
    data_dir: &std::path::Path,
    port: u16,
) -> (Arc<Sharing>, Arc<IppsServer>) {
    let sharing = Arc::new(Sharing::with_persistence(
        FakeCatalog::new(queues),
        Some(data_dir),
    ));
    let identity = ServerIdentity::generate().expect("generates a server identity");
    let channel = Arc::new(NetworkChannel::in_memory());
    let _ = channel.configure_sync("test-channel-secret");
    let endpoint = Arc::new(IppsServer::new(
        port,
        Arc::new(identity),
        Arc::clone(&channel),
        Arc::new(UnavailableSubmitter),
        Arc::new(PrintFailures::new()),
        Arc::new(shaprint_desktop::application::PrintJobTracker::new()),
    ));
    (sharing, endpoint)
}

/// The sharing configuration over `queues`, with the endpoint on `port` (0 asks the operating
/// system). Discovery advertises the configured port, so a test that reads the advertised address
/// back has to name one.
pub fn sharing_runtime_on(queues: &[&str], port: u16) -> (Arc<Sharing>, Arc<IppsServer>) {
    let sharing = Arc::new(Sharing::new(FakeCatalog::new(queues)));
    let identity = ServerIdentity::generate().expect("generates a server identity");
    let channel = Arc::new(NetworkChannel::in_memory());
    let _ = channel.configure_sync("test-channel-secret");
    let endpoint = Arc::new(IppsServer::new(
        port,
        Arc::new(identity),
        Arc::clone(&channel),
        Arc::new(UnavailableSubmitter),
        Arc::new(PrintFailures::new()),
        Arc::new(shaprint_desktop::application::PrintJobTracker::new()),
    ));
    (sharing, endpoint)
}

/// The sharing configuration over `queues` using a custom `submitter` and `channel`.
pub fn sharing_runtime_with_submitter(
    queues: &[&str],
    submitter: Arc<dyn PrintJobSubmitter>,
    channel: Arc<NetworkChannel>,
) -> (Arc<Sharing>, Arc<IppsServer>) {
    let sharing = Arc::new(Sharing::new(FakeCatalog::new(queues)));
    let identity = ServerIdentity::generate().expect("generates a server identity");
    let endpoint = Arc::new(IppsServer::new(
        0,
        Arc::new(identity),
        channel,
        submitter,
        Arc::new(PrintFailures::new()),
        Arc::new(shaprint_desktop::application::PrintJobTracker::new()),
    ));
    (sharing, endpoint)
}

/// A UDP port nothing is listening on, for a test that has to name a discovery port.
pub fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|socket| socket.local_addr())
        .map(|address| address.port())
        .expect("a free UDP port")
}

/// A TCP port nothing is listening on, for a test that has to name one.
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .expect("a free port")
}

/// A test host whose inbound Client access is already available.
pub fn allowed_inbound_setup() -> Arc<Setup> {
    struct Allowed;
    impl ElevationBroker for Allowed {
        fn inbound_sharing_allowed(&self) -> Result<bool, SetupFailure> {
            Ok(true)
        }
        fn elevate(&self, _action: SetupAction) -> Result<(), SetupFailure> {
            panic!("existing access must not prompt")
        }
        fn install_queue(&self, _request: &ClientQueueRequest) -> Result<(), SetupFailure> {
            panic!("the test did not request queue installation")
        }
    }
    Arc::new(Setup::new(Arc::new(Allowed)))
}

/// The sharing runtime over `sharing` and `endpoint`.
///
/// The advertiser binds an ephemeral discovery port, so tests never compete with the machine's own
/// multicast DNS responder and one test cannot take the port another test needs.
pub fn sharing_service(sharing: Arc<Sharing>, endpoint: Arc<IppsServer>) -> ServerSharingService {
    let channel = Arc::new(NetworkChannel::in_memory());
    let _ = channel.configure_sync("test-channel-secret");
    sharing_service_with_channel(sharing, endpoint, channel)
}

pub fn sharing_service_with_channel(
    sharing: Arc<Sharing>,
    endpoint: Arc<IppsServer>,
    channel: Arc<NetworkChannel>,
) -> ServerSharingService {
    ServerSharingService::new(
        sharing,
        endpoint,
        Arc::new(MdnsAdvertiser::on(vec![0])),
        allowed_inbound_setup(),
        channel,
    )
}

/// Names of the queues the tests share through the fake catalog.
pub fn printer_names(values: &[&str]) -> Vec<PrinterName> {
    values
        .iter()
        .map(|value| PrinterName::parse(value).expect("valid printer name"))
        .collect()
}

/// An IPPS client: it approves the server by certificate fingerprint, exactly as the product's
/// trust model does, and speaks IPP over HTTP over TLS.
pub struct IppClient {
    authority: String,
    address: String,
    expected: [u8; 32],
}

impl IppClient {
    pub fn new(port: u16, fingerprint: String) -> Self {
        let fingerprint = fingerprint.replace(':', "");
        let expected = <[u8; 32]>::try_from(hex::decode(fingerprint).expect("hex fingerprint"))
            .expect("32 bytes");
        Self {
            authority: format!("127.0.0.1:{port}"),
            address: "127.0.0.1".to_owned(),
            expected,
        }
    }

    /// Sends one IPP request and returns the HTTP status with the response body.
    pub async fn post(&self, body: &[u8]) -> std::io::Result<(u16, Vec<u8>)> {
        let stream = TcpStream::connect(&self.authority).await?;
        let connector = TlsConnector::from(Arc::new(self.config()));
        let name = ServerName::try_from(self.address.clone())
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let mut stream = connector.connect(name, stream).await?;

        let head = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: {}\r\nContent-Type: application/ipp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.authority,
            body.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body).await?;
        stream.flush().await?;

        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        Ok(split_response(&response))
    }

    fn config(&self) -> ClientConfig {
        ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(FingerprintVerifier {
                expected: self.expected,
            }))
            .with_no_client_auth()
    }
}

/// Splits an HTTP response into its status code and body.
fn split_response(response: &[u8]) -> (u16, Vec<u8>) {
    let separator = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a response head");
    let head = String::from_utf8_lossy(&response[..separator]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("a status code");
    (status, response[separator + 4..].to_vec())
}

/// Accepts the server when the presented certificate hashes to the approved fingerprint.
#[derive(Debug)]
struct FingerprintVerifier {
    expected: [u8; 32],
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let presented: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if presented == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "the server certificate fingerprint does not match the approved one".to_owned(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            certificate,
            signature,
            &ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            certificate,
            signature,
            &ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Operation ids the client uses.
const GET_PRINTER_ATTRIBUTES: u16 = 0x000b;
const GET_PRINTERS: u16 = 0x4002;

/// An IPP `Get-Printers` request.
pub fn get_printers(request_id: u32) -> Vec<u8> {
    request(GET_PRINTERS, request_id, &[])
}

/// An IPP `Get-Printer-Attributes` request for one printer URI.
pub fn get_printer_attributes(request_id: u32, printer_uri: &str) -> Vec<u8> {
    request(
        GET_PRINTER_ATTRIBUTES,
        request_id,
        &[("printer-uri", printer_uri)],
    )
}

fn request(operation: u16, request_id: u32, attributes: &[(&str, &str)]) -> Vec<u8> {
    let mut body = vec![2, 0];
    body.extend(operation.to_be_bytes());
    body.extend(request_id.to_be_bytes());
    body.push(0x01);
    attribute(&mut body, 0x47, "attributes-charset", "utf-8");
    attribute(&mut body, 0x48, "attributes-natural-language", "en");
    for (name, value) in attributes {
        attribute(&mut body, 0x45, name, value);
    }
    body.push(0x03);
    body
}

fn attribute(body: &mut Vec<u8>, value_tag: u8, name: &str, value: &str) {
    text_attribute(body, value_tag, name, value);
}

pub fn text_attribute(body: &mut Vec<u8>, value_tag: u8, name: &str, value: &str) {
    body.push(value_tag);
    body.extend((name.len() as u16).to_be_bytes());
    body.extend(name.as_bytes());
    body.extend((value.len() as u16).to_be_bytes());
    body.extend(value.as_bytes());
}

pub fn enum_attribute(body: &mut Vec<u8>, name: &str, value: i32) {
    body.push(0x23);
    body.extend((name.len() as u16).to_be_bytes());
    body.extend(name.as_bytes());
    body.extend(4u16.to_be_bytes());
    body.extend(value.to_be_bytes());
}

/// Constructs an IPP Print-Job request body with standard attributes.
pub fn print_job_request(
    printer_uri: &str,
    channel: Option<&str>,
    quality: Option<i32>,
    extra_attributes: &[(&str, &str)],
    document: &[u8],
) -> Vec<u8> {
    let mut body = vec![2, 0, 0, 2, 0, 0, 0, 1];
    body.push(0x01); // Operation attributes
    text_attribute(&mut body, 0x47, "attributes-charset", "utf-8");
    text_attribute(&mut body, 0x48, "attributes-natural-language", "en");
    text_attribute(&mut body, 0x45, "printer-uri", printer_uri);
    text_attribute(&mut body, 0x49, "document-format", "image/pwg-raster");
    if let Some(channel) = channel {
        text_attribute(&mut body, 0x41, "network-channel", channel);
    }
    body.push(0x02); // Job template attributes
    text_attribute(&mut body, 0x44, "media", "iso_a4_210x297mm");
    text_attribute(&mut body, 0x44, "print-color-mode", "color");
    text_attribute(&mut body, 0x44, "sides", "one-sided");
    if let Some(q) = quality {
        enum_attribute(&mut body, "print-quality", q);
    }
    for (name, val) in extra_attributes {
        text_attribute(&mut body, 0x44, name, val);
    }
    body.push(0x03); // End of attributes
    body.extend(document);
    body
}

/// The status code of an IPP response; RFC 8010 §3.4.3 puts it in the header, where a request
/// carries its operation id.
pub fn status_code(response: &[u8]) -> u16 {
    u16::from_be_bytes([response[2], response[3]])
}

/// The `printer-name` values an IPP response advertises.
pub fn advertised_printers(response: &[u8]) -> Vec<String> {
    attribute_values(response, "printer-name")
        .into_iter()
        .map(|value| String::from_utf8_lossy(&value).into_owned())
        .collect()
}

/// Reads one attribute's values out of an IPP response, handling 1setOf attribute repetitions (RFC 8010 §3.1.5).
pub fn attribute_values(response: &[u8], wanted: &str) -> Vec<Vec<u8>> {
    let mut values = Vec::new();
    let mut position = 8;
    let mut current_name = Vec::new();
    while position + 1 < response.len() {
        let value_tag = response[position];
        position += 1;
        if value_tag == 0x03 {
            break;
        }
        if (0x01..=0x05).contains(&value_tag) {
            continue;
        }
        let name = read_value(response, &mut position);
        if !name.is_empty() {
            current_name = name;
        }
        let value = read_value(response, &mut position);
        if current_name == wanted.as_bytes() {
            values.push(value);
        }
    }
    values
}

/// Reads 32-bit integer or enum attribute values out of an IPP response.
pub fn attribute_integers(response: &[u8], wanted: &str) -> Vec<i32> {
    attribute_values(response, wanted)
        .into_iter()
        .filter_map(|val| {
            if val.len() == 4 {
                Some(i32::from_be_bytes(val.as_slice().try_into().ok()?))
            } else {
                None
            }
        })
        .collect()
}

/// Reads resolution attribute values `(xres, yres, units)` out of an IPP response.
pub fn attribute_resolutions(response: &[u8], wanted: &str) -> Vec<(i32, i32, u8)> {
    attribute_values(response, wanted)
        .into_iter()
        .filter_map(|val| {
            if val.len() == 9 {
                let x = i32::from_be_bytes(val[0..4].try_into().ok()?);
                let y = i32::from_be_bytes(val[4..8].try_into().ok()?);
                let units = val[8];
                Some((x, y, units))
            } else {
                None
            }
        })
        .collect()
}

/// Generates a valid, parseable 1-page PWG Raster test document with specified resolution and dimensions.
pub fn build_test_pwg_raster(width: u32, height: u32, dpi: u32, color: bool) -> Vec<u8> {
    let mut raster = b"RaS2".to_vec();
    let mut header = vec![0u8; 1796];

    let bits_per_color = 8u32;
    let (color_space, colors) = if color { (19u32, 3u32) } else { (18u32, 1u32) };
    let bits_per_pixel = bits_per_color * colors;
    let bytes_per_line = width * colors;

    for (offset, value) in [
        (276usize, dpi),
        (280, dpi),
        (372, width),
        (376, height),
        (384, bits_per_color),
        (388, bits_per_pixel),
        (392, bytes_per_line),
        (396, 0u32),
        (400, color_space),
        (420, colors),
    ] {
        header[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }
    raster.extend(header);

    // Packbits encoding for the page:
    let mut y = 0u32;
    while y < height {
        let lines = (height - y).min(256);
        raster.push((lines - 1) as u8);
        let mut x = 0u32;
        while x < width {
            let chunk = (width - x).min(128);
            raster.push((chunk - 1) as u8);
            if color {
                raster.extend_from_slice(&[200u8, 100u8, 50u8]);
            } else {
                raster.push(128u8);
            }
            x += chunk;
        }
        y += lines;
    }

    raster
}

fn read_value(response: &[u8], position: &mut usize) -> Vec<u8> {
    let length = usize::from(u16::from_be_bytes([
        response[*position],
        response[*position + 1],
    ]));
    *position += 2;
    let value = response[*position..*position + length].to_vec();
    *position += length;
    value
}

#[cfg(unix)]
pub struct IsolatedCupsd {
    pub dir: std::path::PathBuf,
    pub endpoint: shaprint_desktop::adapters::printers::cups::CupsServerEndpoint,
    child: std::process::Child,
}

#[cfg(unix)]
impl IsolatedCupsd {
    pub fn is_supported() -> bool {
        std::path::Path::new("/usr/sbin/cupsd").exists()
            && std::path::Path::new("/usr/sbin/lpadmin").exists()
    }

    pub fn start() -> Self {
        use std::process::Command;
        use std::time::{Duration, Instant};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binds ephemeral port");
        let port = listener.local_addr().expect("reads addr").port();
        drop(listener);

        let dir = temporary_directory("isolated-cupsd");
        for sub in [
            "conf",
            "spool",
            "spool/temp",
            "cache",
            "state",
            "state/certs",
            "logs",
            "ppd",
            "serverbin/backend",
            "serverbin/filter",
            "serverbin/cgi-bin",
            "serverbin/daemon",
            "serverbin/driver",
            "serverbin/monitor",
            "serverbin/notifier",
        ] {
            std::fs::create_dir_all(dir.join(sub)).expect("creates cups subdirs");
        }
        for sub in [
            "filter", "cgi-bin", "daemon", "driver", "monitor", "notifier",
        ] {
            let src = std::path::Path::new("/usr/lib/cups").join(sub);
            if let Ok(entries) = std::fs::read_dir(&src) {
                for entry in entries.flatten() {
                    let _ = std::os::unix::fs::symlink(
                        entry.path(),
                        dir.join("serverbin").join(sub).join(entry.file_name()),
                    );
                }
            }
        }
        for backend in ["ipp", "usb", "socket", "lpd"] {
            let src = std::path::Path::new("/usr/lib/cups/backend").join(backend);
            if src.exists() {
                let dst = dir.join("serverbin/backend").join(backend);
                std::fs::copy(&src, &dst).expect("copies backend");
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod 0755 backend");
            }
        }
        let _ = std::os::unix::fs::symlink("ipp", dir.join("serverbin/backend/http"));
        let _ = std::os::unix::fs::symlink("ipp", dir.join("serverbin/backend/ipps"));

        let sock = dir.join("cups.sock");
        let cupsd_conf = dir.join("conf/cupsd.conf");
        let cups_files_conf = dir.join("conf/cups-files.conf");
        std::fs::write(
            &cupsd_conf,
            format!(
                "LogLevel info\nListen 127.0.0.1:{port}\nListen {}\nBrowsing Off\nDefaultAuthType None\n<Location />\n  Order allow,deny\n  Allow all\n</Location>\n<Location /admin>\n  Order allow,deny\n  Allow all\n</Location>\n<Location /admin/conf>\n  Order allow,deny\n  Allow all\n</Location>\n<Policy default>\n  <Limit All>\n    Order allow,deny\n    Allow all\n  </Limit>\n</Policy>\n",
                sock.display()
            ),
        )
        .expect("writes cupsd.conf");
        std::fs::write(
            &cups_files_conf,
            format!(
                "FileDevice Yes\nAccessLog {d}/logs/access_log\nErrorLog {d}/logs/error_log\nPageLog {d}/logs/page_log\nRequestRoot {d}/spool\nTempDir {d}/spool/temp\nCacheDir {d}/cache\nStateDir {d}/state\nServerRoot {d}/conf\nDataDir /usr/share/cups\nServerBin {d}/serverbin\n",
                d = dir.display()
            ),
        )
        .expect("writes cups-files.conf");

        let child = Command::new("/usr/sbin/cupsd")
            .arg("-f")
            .arg("-c")
            .arg(&cupsd_conf)
            .arg("-s")
            .arg(&cups_files_conf)
            .spawn()
            .expect("spawns cupsd");

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if sock.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        Self {
            dir,
            endpoint: shaprint_desktop::adapters::printers::cups::CupsServerEndpoint::parse(
                &sock.to_string_lossy(),
            ),
            child,
        }
    }

    pub fn add_printer(
        &self,
        name: &str,
        device_uri: &str,
        description: &str,
        options: &[(&str, &str)],
    ) {
        use std::process::Command;
        let host_arg = self.endpoint.lpadmin_host_arg();
        let mut cmd = Command::new("/usr/sbin/lpadmin");
        cmd.arg("-h")
            .arg(&host_arg)
            .arg("-p")
            .arg(name)
            .arg("-E")
            .arg("-v")
            .arg(device_uri)
            .arg("-D")
            .arg(description);
        for (k, v) in options {
            cmd.arg("-o").arg(format!("{k}={v}"));
        }
        let status = cmd.status().expect("runs lpadmin");
        assert!(status.success(), "lpadmin failed to add printer {name}");

        if !options.is_empty() {
            let mut lpopt_cmd = Command::new("lpoptions");
            if host_arg != "/run/cups/cups.sock" {
                lpopt_cmd.arg("-h").arg(&host_arg);
            }
            lpopt_cmd.arg("-p").arg(name);
            for (k, v) in options {
                lpopt_cmd.arg("-o").arg(format!("{k}={v}"));
            }
            let _ = lpopt_cmd.status();
        }
    }
}

#[cfg(unix)]
impl Drop for IsolatedCupsd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
