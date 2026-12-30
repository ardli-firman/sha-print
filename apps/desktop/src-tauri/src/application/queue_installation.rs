//! Installing a native Windows queue for a printer shared by a trusted server (issue #35).
//!
//! The use case keeps the queue's destination honest. It installs a queue only for a printer the
//! approved server is sharing right now, and only while the local proxy that will carry the job is
//! running, so the user never ends up with a queue that silently cannot print.

use std::sync::Arc;

use async_trait::async_trait;

use crate::application::{LocalPrinterCatalog, LocalQueueInspection, RuntimeCoordinator, Setup};
use crate::domain::{
    AppError, ClientQueueName, ClientQueueRequest, PrinterName, RecognisedClientQueue, ServiceId,
    ServiceState, SetupFailure,
};

/// The shared printers of a server the user explicitly approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPrinters {
    /// The canonical `host:port` form the trust store approved.
    pub address: String,
    /// The queues that server is sharing right now.
    pub printers: Vec<PrinterName>,
}

/// Reads the printers a trusted server currently shares.
///
/// The adapter reuses the client trust flow, so an unapproved address, a server whose certificate
/// changed, or an unreachable server is an error here and no queue is installed for it.
#[async_trait]
pub trait TrustedServerPrinters: Send + Sync + 'static {
    async fn shared_printers(&self, address: &str) -> Result<TrustedPrinters, AppError>;
}

/// Reports whether the local client proxy is running.
pub trait ClientProxyState: Send + Sync + 'static {
    fn is_running(&self) -> bool;
}

/// Reports whether the client has configured a Network Channel for authorized print submission.
pub trait ChannelState: Send + Sync + 'static {
    fn is_configured(&self) -> bool;
}

/// Creates native Windows queues and reports where they send print jobs.
pub trait QueueInstaller: Send + Sync + 'static {
    /// Whether this build has a real queue installer.
    fn is_available(&self) -> bool {
        true
    }

    /// The IPP URI a queue installed for `request` routes through.
    fn queue_uri(&self, request: &ClientQueueRequest) -> Result<String, AppError>;

    /// Installs (or repairs) the queue. The app runs this inside the elevated helper, so a failure
    /// is a classified [`SetupFailure`] rather than free-form text.
    fn install(&self, request: &ClientQueueRequest) -> Result<(), SetupFailure>;

    /// Recreates an existing queue so Windows reloads its IPP capabilities.
    fn repair(&self, request: &ClientQueueRequest) -> Result<(), SetupFailure> {
        self.install(request)
    }

    /// Removes an existing ShaPrint queue from the local print spooler.
    fn remove(&self, _request: &ClientQueueRequest) -> Result<(), SetupFailure> {
        Err(SetupFailure::new(
            crate::domain::SetupFailureKind::Unsupported,
            "removing a client printer queue is unavailable on this platform",
        ))
    }
}

impl ClientProxyState for RuntimeCoordinator {
    fn is_running(&self) -> bool {
        self.status().services().iter().any(|service| {
            service.id() == ServiceId::ClientProxy && service.state() == ServiceState::Running
        })
    }
}

/// A native queue the shell installed, and the destination it uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientQueue {
    request: ClientQueueRequest,
    uri: String,
}

impl ClientQueue {
    pub fn new(request: ClientQueueRequest, uri: String) -> Self {
        Self { request, uri }
    }

    pub fn name(&self) -> &ClientQueueName {
        self.request.queue_name()
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }

    pub fn request(&self) -> &ClientQueueRequest {
        &self.request
    }
}

/// Installs native Windows queues for the printers a trusted server shares.
pub struct QueueInstallation {
    setup: Arc<Setup>,
    servers: Arc<dyn TrustedServerPrinters>,
    installer: Arc<dyn QueueInstaller>,
    proxy: Arc<dyn ClientProxyState>,
    channel: Arc<dyn ChannelState>,
    catalog: Option<Arc<dyn LocalPrinterCatalog>>,
}

impl QueueInstallation {
    pub fn new(
        setup: Arc<Setup>,
        servers: Arc<dyn TrustedServerPrinters>,
        installer: Arc<dyn QueueInstaller>,
        proxy: Arc<dyn ClientProxyState>,
        channel: Arc<dyn ChannelState>,
    ) -> Self {
        Self {
            setup,
            servers,
            installer,
            proxy,
            channel,
            catalog: None,
        }
    }

    pub fn with_catalog(mut self, catalog: Arc<dyn LocalPrinterCatalog>) -> Self {
        self.catalog = Some(catalog);
        self
    }

    /// Installs the native queue for `printer`, shared by the trusted server at `server_address`.
    ///
    /// Every precondition is settled before the UAC prompt, so the user is not asked for
    /// administrator permission for a queue that cannot work.
    pub async fn install(
        &self,
        server_address: &str,
        printer: &str,
    ) -> Result<ClientQueue, AppError> {
        let (request, uri) = self.request_for(server_address, printer).await?;
        self.install_elevated(&request).await?;
        log::info!(
            "installed native client queue={} server={}",
            request.queue_name(),
            request.server_address()
        );
        Ok(ClientQueue::new(request, uri))
    }

    /// Recreates an installed queue so Windows reloads the current IPP capabilities.
    pub async fn repair(
        &self,
        server_address: &str,
        printer: &str,
    ) -> Result<ClientQueue, AppError> {
        let (request, uri) = self.request_for(server_address, printer).await?;
        self.recheck_repair_prerequisites(&request).await?;
        self.repair_elevated(&request).await?;
        log::info!(
            "repaired native client queue={} server={}",
            request.queue_name(),
            request.server_address()
        );
        Ok(ClientQueue::new(request, uri))
    }

    /// Removes an installed ShaPrint client queue from the local spooler.
    ///
    /// Removal works even when the remote server is offline, forgotten, or the local proxy is
    /// stopped so users can always clean up stale queues.
    pub async fn remove(
        &self,
        server_address: &str,
        printer: &str,
    ) -> Result<ClientQueue, AppError> {
        if !self.installer.is_available() {
            return Err(AppError::unsupported(
                "removing a native printer queue is only supported on Windows and Linux",
            ));
        }
        let parsed_address =
            crate::adapters::client_connections::ServerAddress::parse(server_address)?;
        let printer = PrinterName::parse(printer)?;
        let request = ClientQueueRequest::new(&parsed_address.normalized, printer)?;
        let uri = self.installer.queue_uri(&request)?;
        self.recheck_remove_prerequisites(&request).await?;
        self.remove_elevated(&request).await?;
        log::info!(
            "removed native client queue={} server={}",
            request.queue_name(),
            request.server_address()
        );
        Ok(ClientQueue::new(request, uri))
    }

    async fn recheck_remove_prerequisites(
        &self,
        request: &ClientQueueRequest,
    ) -> Result<(), AppError> {
        if let Some(catalog) = &self.catalog {
            let target = RecognisedClientQueue::new(
                request.queue_name().clone(),
                request.server_address().to_owned(),
                request.printer().clone(),
            );
            match catalog.inspect_client_queue(&target).await {
                Ok(LocalQueueInspection::Matching {
                    pending_jobs: Some(0),
                })
                | Ok(LocalQueueInspection::Missing) => Ok(()),
                Ok(LocalQueueInspection::Matching {
                    pending_jobs: Some(n),
                }) => Err(AppError::invalid_state(format!(
                    "print jobs are pending in the Client queue ({n} jobs). Wait for them to finish before removing."
                ))),
                Ok(LocalQueueInspection::Matching { pending_jobs: None }) => {
                    match catalog.pending_client_jobs(&target).await {
                        Ok(0) => Ok(()),
                        Ok(n) => Err(AppError::invalid_state(format!(
                            "print jobs are pending in the Client queue ({n} jobs). Wait for them to finish before removing."
                        ))),
                        Err(e) => Err(AppError::invalid_state(format!(
                            "pending print jobs could not be read: {e}. Removal remains blocked until the queue is known to be empty."
                        ))),
                    }
                }
                Ok(LocalQueueInspection::Mismatched) => Err(AppError::invalid_state(
                    "the Client queue destination does not match the selected server and printer.",
                )),
                Err(e) => Err(AppError::invalid_state(format!(
                    "the Client queue state could not be inspected: {e}. Removal remains blocked until the queue is known to be empty."
                ))),
            }
        } else {
            Ok(())
        }
    }

    async fn recheck_repair_prerequisites(
        &self,
        request: &ClientQueueRequest,
    ) -> Result<(), AppError> {
        if let Some(catalog) = &self.catalog {
            let target = RecognisedClientQueue::new(
                request.queue_name().clone(),
                request.server_address().to_owned(),
                request.printer().clone(),
            );
            match catalog.inspect_client_queue(&target).await {
                Ok(LocalQueueInspection::Matching {
                    pending_jobs: Some(0),
                }) => Ok(()),
                Ok(LocalQueueInspection::Matching {
                    pending_jobs: Some(n),
                }) => Err(AppError::invalid_state(format!(
                    "print jobs are pending in the Client queue ({n} jobs). Wait for them to finish before repairing."
                ))),
                Ok(LocalQueueInspection::Matching { pending_jobs: None }) => {
                    match catalog.pending_client_jobs(&target).await {
                        Ok(0) => Ok(()),
                        Ok(n) => Err(AppError::invalid_state(format!(
                            "print jobs are pending in the Client queue ({n} jobs). Wait for them to finish before repairing."
                        ))),
                        Err(e) => Err(AppError::invalid_state(format!(
                            "pending print jobs could not be read: {e}. Repair remains blocked until the queue is known to be empty."
                        ))),
                    }
                }
                Ok(LocalQueueInspection::Missing) => {
                    Err(AppError::queue_unavailable("the Client queue is not installed."))
                }
                Ok(LocalQueueInspection::Mismatched) => Err(AppError::invalid_state(
                    "the Client queue destination does not match the selected server and printer.",
                )),
                Err(e) => Err(AppError::invalid_state(format!(
                    "the Client queue state could not be inspected: {e}. Repair remains blocked until the queue is known to be empty."
                ))),
            }
        } else {
            Ok(())
        }
    }

    async fn request_for(
        &self,
        server_address: &str,
        printer: &str,
    ) -> Result<(ClientQueueRequest, String), AppError> {
        if !self.installer.is_available() {
            return Err(AppError::unsupported(
                "installing a native Windows printer queue is only supported on Windows",
            ));
        }
        let printer = PrinterName::parse(printer)?;
        if !self.proxy.is_running() {
            return Err(AppError::invalid_state(
                "the local print proxy is not running. Start it, then manage the queue again.",
            ));
        }
        if !self.channel.is_configured() {
            return Err(AppError::invalid_state(
                "a Network Channel is not configured. Set the shared Network Channel before managing the queue.",
            ));
        }
        let trusted = self.servers.shared_printers(server_address).await?;
        if !trusted.printers.contains(&printer) {
            return Err(AppError::invalid_input(format!(
                "the trusted server {} is not sharing a printer named \"{}\". Show its shared printers again and choose one of them.",
                trusted.address, printer
            )));
        }
        let request = ClientQueueRequest::new(&trusted.address, printer)?;
        let uri = self.installer.queue_uri(&request)?;
        Ok((request, uri))
    }

    /// Runs the installation in the elevated helper without blocking the async runtime.
    async fn install_elevated(&self, request: &ClientQueueRequest) -> Result<(), AppError> {
        let setup = Arc::clone(&self.setup);
        let request = request.clone();
        tokio::task::spawn_blocking(move || setup.install_queue(&request))
            .await
            .map_err(|error| {
                AppError::internal(format!("the setup action did not finish: {error}"))
            })?
    }

    async fn repair_elevated(&self, request: &ClientQueueRequest) -> Result<(), AppError> {
        let setup = Arc::clone(&self.setup);
        let request = request.clone();
        tokio::task::spawn_blocking(move || setup.repair_queue(&request))
            .await
            .map_err(|error| {
                AppError::internal(format!("the setup action did not finish: {error}"))
            })?
    }

    async fn remove_elevated(&self, request: &ClientQueueRequest) -> Result<(), AppError> {
        let setup = Arc::clone(&self.setup);
        let request = request.clone();
        tokio::task::spawn_blocking(move || setup.remove_queue(&request))
            .await
            .map_err(|error| {
                AppError::internal(format!("the setup action did not finish: {error}"))
            })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::ElevationBroker;
    use crate::domain::{ErrorCode, SetupAction, SetupFailureKind};
    use std::sync::Mutex;

    /// Records the queue installations it was asked to elevate, and can refuse.
    #[derive(Default)]
    struct RecordingBroker {
        installed: Mutex<Vec<ClientQueueRequest>>,
        repaired: Mutex<Vec<ClientQueueRequest>>,
        removed: Mutex<Vec<ClientQueueRequest>>,
        outcome: Option<SetupFailureKind>,
    }

    impl RecordingBroker {
        fn refusing(kind: SetupFailureKind) -> Arc<Self> {
            Arc::new(Self {
                installed: Mutex::new(Vec::new()),
                repaired: Mutex::new(Vec::new()),
                removed: Mutex::new(Vec::new()),
                outcome: Some(kind),
            })
        }

        fn installed(&self) -> Vec<ClientQueueRequest> {
            self.installed
                .lock()
                .map(|requests| requests.clone())
                .unwrap_or_default()
        }

        fn repaired(&self) -> Vec<ClientQueueRequest> {
            self.repaired
                .lock()
                .map(|requests| requests.clone())
                .unwrap_or_default()
        }

        fn removed(&self) -> Vec<ClientQueueRequest> {
            self.removed
                .lock()
                .map(|requests| requests.clone())
                .unwrap_or_default()
        }

        fn refusal(&self) -> Option<SetupFailure> {
            self.outcome
                .map(|kind| SetupFailure::new(kind, "recorded failure"))
        }
    }

    impl ElevationBroker for RecordingBroker {
        fn elevate(&self, _action: SetupAction) -> Result<(), SetupFailure> {
            Err(SetupFailure::new(
                SetupFailureKind::Other,
                "no parameterless action is part of this flow",
            ))
        }

        fn install_queue(&self, request: &ClientQueueRequest) -> Result<(), SetupFailure> {
            if let Some(failure) = self.refusal() {
                return Err(failure);
            }
            self.installed
                .lock()
                .map_err(|_| SetupFailure::new(SetupFailureKind::Other, "lock poisoned"))?
                .push(request.clone());
            Ok(())
        }

        fn repair_queue(&self, request: &ClientQueueRequest) -> Result<(), SetupFailure> {
            if let Some(failure) = self.refusal() {
                return Err(failure);
            }
            self.repaired
                .lock()
                .map_err(|_| SetupFailure::new(SetupFailureKind::Other, "lock poisoned"))?
                .push(request.clone());
            Ok(())
        }

        fn remove_queue(&self, request: &ClientQueueRequest) -> Result<(), SetupFailure> {
            if let Some(failure) = self.refusal() {
                return Err(failure);
            }
            self.removed
                .lock()
                .map_err(|_| SetupFailure::new(SetupFailureKind::Other, "lock poisoned"))?
                .push(request.clone());
            Ok(())
        }
    }

    /// Serves a fixed printer list, or a fixed error, and counts the queries.
    struct FakeServers {
        address: String,
        printers: Vec<PrinterName>,
        error: Option<&'static str>,
        queries: Mutex<usize>,
    }

    impl FakeServers {
        fn sharing(address: &str, printers: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                address: address.to_owned(),
                printers: printers
                    .iter()
                    .map(|name| PrinterName::parse(name).expect("valid printer name"))
                    .collect(),
                error: None,
                queries: Mutex::new(0),
            })
        }

        fn failing(error: &'static str) -> Arc<Self> {
            Arc::new(Self {
                address: String::new(),
                printers: Vec::new(),
                error: Some(error),
                queries: Mutex::new(0),
            })
        }

        fn queries(&self) -> usize {
            self.queries.lock().map(|count| *count).unwrap_or_default()
        }
    }

    #[async_trait]
    impl TrustedServerPrinters for FakeServers {
        async fn shared_printers(&self, _address: &str) -> Result<TrustedPrinters, AppError> {
            if let Ok(mut queries) = self.queries.lock() {
                *queries += 1;
            }
            match self.error {
                Some(message) => Err(AppError::invalid_state(message)),
                None => Ok(TrustedPrinters {
                    address: self.address.clone(),
                    printers: self.printers.clone(),
                }),
            }
        }
    }

    /// Builds a fixed queue URI and counts any install attempt.
    ///
    /// Installing runs in the elevated helper, never in the app process, so a queue install reaching
    /// this fake is a boundary violation the tests can catch.
    struct FakeInstaller {
        available: bool,
        installs: Mutex<usize>,
    }

    impl FakeInstaller {
        fn new() -> Arc<Self> {
            Self::with_availability(true)
        }

        fn unavailable() -> Arc<Self> {
            Self::with_availability(false)
        }

        fn with_availability(available: bool) -> Arc<Self> {
            Arc::new(Self {
                available,
                installs: Mutex::new(0),
            })
        }

        fn installs(&self) -> usize {
            self.installs.lock().map(|count| *count).unwrap_or_default()
        }
    }

    impl QueueInstaller for FakeInstaller {
        fn is_available(&self) -> bool {
            self.available
        }

        fn queue_uri(&self, request: &ClientQueueRequest) -> Result<String, AppError> {
            // Deliberately not a plausible destination: the real URI comes from the single builder
            // the installers and the integration tests share, so this fake only shows that the use
            // case hands the installer's answer through unchanged.
            Ok(format!(
                "stub://{}/{}",
                request.server_address(),
                request.printer()
            ))
        }

        fn install(&self, _request: &ClientQueueRequest) -> Result<(), SetupFailure> {
            if let Ok(mut installs) = self.installs.lock() {
                *installs += 1;
            }
            Err(SetupFailure::new(
                SetupFailureKind::Other,
                "the app must install a queue through the elevated helper",
            ))
        }
    }

    struct FakeProxy {
        running: bool,
    }

    impl ClientProxyState for FakeProxy {
        fn is_running(&self) -> bool {
            self.running
        }
    }

    struct FakeChannel {
        configured: bool,
    }

    impl ChannelState for FakeChannel {
        fn is_configured(&self) -> bool {
            self.configured
        }
    }

    fn installation(
        broker: Arc<RecordingBroker>,
        servers: Arc<FakeServers>,
        installer: Arc<FakeInstaller>,
        proxy_running: bool,
    ) -> QueueInstallation {
        installation_with_channel(broker, servers, installer, proxy_running, true)
    }

    fn installation_with_channel(
        broker: Arc<RecordingBroker>,
        servers: Arc<FakeServers>,
        installer: Arc<FakeInstaller>,
        proxy_running: bool,
        channel_configured: bool,
    ) -> QueueInstallation {
        QueueInstallation::new(
            Arc::new(Setup::new(broker as Arc<dyn ElevationBroker>)),
            servers as Arc<dyn TrustedServerPrinters>,
            installer as Arc<dyn QueueInstaller>,
            Arc::new(FakeProxy {
                running: proxy_running,
            }),
            Arc::new(FakeChannel {
                configured: channel_configured,
            }),
        )
    }

    #[tokio::test]
    async fn a_shared_printer_installs_a_queue_that_routes_through_the_proxy() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer", "Zebra"]);
        let installer = FakeInstaller::new();
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            true,
        );

        let queue = installation
            .install("10.0.0.5:8631", "Office Printer")
            .await
            .expect("installs the queue");

        assert_eq!(
            queue.name().as_str(),
            "Office Printer (ShaPrint 10.0.0.5-8631)"
        );
        // The destination is whatever the installer port reports; the real builder is exercised in
        // `adapters::queue_installation` and in `tests/queue_installation.rs`.
        assert_eq!(queue.uri(), "stub://10.0.0.5:8631/Office Printer");
        assert_eq!(queue.request().server_address(), "10.0.0.5:8631");
        // The install ran elevated, over the queue-specific operation.
        assert_eq!(broker.installed().len(), 1);
        assert_eq!(
            broker.installed()[0].queue_name().as_str(),
            "Office Printer (ShaPrint 10.0.0.5-8631)"
        );
        // And it never ran in this process.
        assert_eq!(installer.installs(), 0);
    }

    #[tokio::test]
    async fn a_shared_printer_repairs_the_existing_queue_through_elevation() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]);
        let installation = installation(Arc::clone(&broker), servers, FakeInstaller::new(), true);

        let queue = installation
            .repair("10.0.0.5:8631", "Office Printer")
            .await
            .expect("repairs the queue");

        assert_eq!(
            queue.name().as_str(),
            "Office Printer (ShaPrint 10.0.0.5-8631)"
        );
        assert!(broker.installed().is_empty());
        assert_eq!(broker.repaired(), vec![queue.request().clone()]);
    }

    #[tokio::test]
    async fn a_printer_the_server_does_not_share_is_refused_before_the_prompt() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]);
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            FakeInstaller::new(),
            true,
        );

        let error = installation
            .install("10.0.0.5:8631", "Zebra")
            .await
            .expect_err("refused");

        assert_eq!(error.code(), ErrorCode::InvalidInput);
        assert!(error.message().contains("Zebra"));
        assert!(error.message().contains("10.0.0.5:8631"));
        assert!(error.message().contains("Show its shared printers again"));
        assert!(broker.installed().is_empty());
    }

    #[tokio::test]
    async fn an_untrusted_server_is_refused_before_the_prompt() {
        let broker = Arc::new(RecordingBroker::default());
        let installation = installation(
            Arc::clone(&broker),
            FakeServers::failing("This server is not approved."),
            FakeInstaller::new(),
            true,
        );

        let error = installation
            .install("10.0.0.9:8631", "Office Printer")
            .await
            .expect_err("refused");

        assert_eq!(error.code(), ErrorCode::InvalidState);
        assert!(error.message().contains("not approved"));
        assert!(broker.installed().is_empty());
    }

    #[tokio::test]
    async fn a_stopped_proxy_is_reported_before_any_queue_is_installed() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]);
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            FakeInstaller::new(),
            false,
        );

        let error = installation
            .install("10.0.0.5:8631", "Office Printer")
            .await
            .expect_err("refused");

        assert_eq!(error.code(), ErrorCode::InvalidState);
        assert!(error.message().contains("local print proxy"));
        // Nothing is asked of the network or the helper while the destination cannot work.
        assert_eq!(servers.queries(), 0);
        assert!(broker.installed().is_empty());
    }

    #[tokio::test]
    async fn an_unusable_printer_name_is_refused_before_the_prompt() {
        let broker = Arc::new(RecordingBroker::default());
        let installation = installation(
            Arc::clone(&broker),
            FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]),
            FakeInstaller::new(),
            true,
        );

        let error = installation
            .install("10.0.0.5:8631", "  ")
            .await
            .expect_err("refused");

        assert_eq!(error.code(), ErrorCode::InvalidInput);
        assert!(broker.installed().is_empty());
    }

    #[tokio::test]
    async fn a_platform_without_a_queue_installer_reports_unsupported() {
        let broker = Arc::new(RecordingBroker::default());
        let installation = installation(
            Arc::clone(&broker),
            FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]),
            FakeInstaller::unavailable(),
            true,
        );

        let error = installation
            .install("10.0.0.5:8631", "Office Printer")
            .await
            .expect_err("unsupported");

        assert_eq!(error.code(), ErrorCode::Unsupported);
        assert!(broker.installed().is_empty());
    }

    #[tokio::test]
    async fn a_rejected_install_reports_the_advice_for_the_failure() {
        let broker = RecordingBroker::refusing(SetupFailureKind::SpoolerUnavailable);
        let installation = installation(
            Arc::clone(&broker),
            FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]),
            FakeInstaller::new(),
            true,
        );

        let error = installation
            .install("10.0.0.5:8631", "Office Printer")
            .await
            .expect_err("refused");

        assert_eq!(error.code(), ErrorCode::InvalidState);
        assert!(error
            .message()
            .contains("Office Printer (ShaPrint 10.0.0.5-8631)"));
        assert!(error.message().contains("Print Spooler"));
        assert!(!error.message().contains("recorded failure"));
    }

    #[tokio::test]
    async fn installation_is_rejected_before_elevation_when_network_channel_is_not_configured() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]);
        let installer = FakeInstaller::new();
        let installation = installation_with_channel(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            true,
            false,
        );

        let error = installation
            .install("10.0.0.5:8631", "Office Printer")
            .await
            .expect_err("rejected");

        assert_eq!(error.code(), ErrorCode::InvalidState);
        assert!(error
            .message()
            .contains("Network Channel is not configured"));
        // Precondition failure must prevent UAC/elevation prompt and server queries
        assert_eq!(broker.installed().len(), 0);
        assert_eq!(installer.installs(), 0);
        assert_eq!(servers.queries(), 0);
    }

    struct FakeCatalog {
        inspection: Result<LocalQueueInspection, ErrorCode>,
        pending: Result<u32, ErrorCode>,
    }

    #[async_trait]
    impl LocalPrinterCatalog for FakeCatalog {
        async fn local_printers(&self) -> Result<Vec<PrinterName>, AppError> {
            unreachable!()
        }
        async fn inspect_client_queue(
            &self,
            _target: &RecognisedClientQueue,
        ) -> Result<LocalQueueInspection, AppError> {
            match self.inspection {
                Ok(ref inspection) => Ok(inspection.clone()),
                Err(code) => Err(AppError::new(code, "test failure")),
            }
        }
        async fn pending_client_jobs(
            &self,
            _target: &RecognisedClientQueue,
        ) -> Result<u32, AppError> {
            match self.pending {
                Ok(count) => Ok(count),
                Err(code) => Err(AppError::new(code, "test failure")),
            }
        }
    }

    #[tokio::test]
    async fn repair_rechecks_queue_state_and_succeeds_when_empty() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]);
        let installer = FakeInstaller::new();
        let catalog = Arc::new(FakeCatalog {
            inspection: Ok(LocalQueueInspection::Matching {
                pending_jobs: Some(0),
            }),
            pending: Ok(0),
        });
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            true,
        )
        .with_catalog(catalog);

        let repaired = installation
            .repair("10.0.0.5:8631", "Office Printer")
            .await
            .expect("repair succeeds");

        assert_eq!(
            repaired.name().as_str(),
            "Office Printer (ShaPrint 10.0.0.5-8631)"
        );
        assert_eq!(broker.repaired().len(), 1);
    }

    #[tokio::test]
    async fn repair_is_blocked_before_elevation_when_queue_has_pending_jobs() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]);
        let installer = FakeInstaller::new();
        let catalog = Arc::new(FakeCatalog {
            inspection: Ok(LocalQueueInspection::Matching {
                pending_jobs: Some(2),
            }),
            pending: Ok(2),
        });
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            true,
        )
        .with_catalog(catalog);

        let error = installation
            .repair("10.0.0.5:8631", "Office Printer")
            .await
            .expect_err("repair must be blocked");

        assert_eq!(error.code(), ErrorCode::InvalidState);
        assert!(error.message().contains("pending"));
        // Never prompt elevation when pending jobs exist
        assert_eq!(broker.repaired().len(), 0);
    }

    #[tokio::test]
    async fn repair_is_blocked_before_elevation_when_pending_jobs_cannot_be_read() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]);
        let installer = FakeInstaller::new();
        let catalog = Arc::new(FakeCatalog {
            inspection: Ok(LocalQueueInspection::Matching { pending_jobs: None }),
            pending: Err(ErrorCode::Timeout),
        });
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            true,
        )
        .with_catalog(catalog);

        let error = installation
            .repair("10.0.0.5:8631", "Office Printer")
            .await
            .expect_err("repair must be blocked");

        assert_eq!(error.code(), ErrorCode::InvalidState);
        assert!(error.message().contains("could not be read"));
        assert_eq!(broker.repaired().len(), 0);
    }

    #[tokio::test]
    async fn repair_is_blocked_before_elevation_when_queue_is_missing() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]);
        let installer = FakeInstaller::new();
        let catalog = Arc::new(FakeCatalog {
            inspection: Ok(LocalQueueInspection::Missing),
            pending: Ok(0),
        });
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            true,
        )
        .with_catalog(catalog);

        let error = installation
            .repair("10.0.0.5:8631", "Office Printer")
            .await
            .expect_err("repair must be blocked");

        assert_eq!(error.code(), ErrorCode::QueueUnavailable);
        assert!(error.message().contains("not installed"));
        assert_eq!(broker.repaired().len(), 0);
    }

    #[tokio::test]
    async fn repair_is_blocked_before_elevation_when_queue_is_mismatched() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]);
        let installer = FakeInstaller::new();
        let catalog = Arc::new(FakeCatalog {
            inspection: Ok(LocalQueueInspection::Mismatched),
            pending: Ok(0),
        });
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            true,
        )
        .with_catalog(catalog);

        let error = installation
            .repair("10.0.0.5:8631", "Office Printer")
            .await
            .expect_err("repair must be blocked");

        assert_eq!(error.code(), ErrorCode::InvalidState);
        assert!(error.message().contains("destination does not match"));
        assert_eq!(broker.repaired().len(), 0);
    }

    #[tokio::test]
    async fn repair_handles_concurrent_queue_busy_during_elevation() {
        let broker = RecordingBroker::refusing(SetupFailureKind::QueueBusy);
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]);
        let installer = FakeInstaller::new();
        let catalog = Arc::new(FakeCatalog {
            inspection: Ok(LocalQueueInspection::Matching {
                pending_jobs: Some(0),
            }),
            pending: Ok(0),
        });
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            true,
        )
        .with_catalog(catalog);

        let error = installation
            .repair("10.0.0.5:8631", "Office Printer")
            .await
            .expect_err("repair must fail when busy concurrently");

        assert_eq!(error.code(), ErrorCode::InvalidState);
        assert!(error.message().contains("pending jobs"));
    }

    #[tokio::test]
    async fn repair_handles_declined_elevation() {
        let broker = RecordingBroker::refusing(SetupFailureKind::PermissionDenied);
        let servers = FakeServers::sharing("10.0.0.5:8631", &["Office Printer"]);
        let installer = FakeInstaller::new();
        let catalog = Arc::new(FakeCatalog {
            inspection: Ok(LocalQueueInspection::Matching {
                pending_jobs: Some(0),
            }),
            pending: Ok(0),
        });
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            true,
        )
        .with_catalog(catalog);

        let error = installation
            .repair("10.0.0.5:8631", "Office Printer")
            .await
            .expect_err("repair must fail when elevation is denied");

        assert_eq!(error.code(), ErrorCode::Unsupported);
        assert!(error.message().contains("administrator permission"));
    }

    #[tokio::test]
    async fn remove_works_even_when_proxy_is_stopped_and_server_is_offline() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::failing("server is offline");
        let installer = FakeInstaller::new();
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            false,
        );

        let removed = installation
            .remove("10.0.0.5:48631", "Office Printer")
            .await
            .expect("remove must succeed without requiring proxy or live server");

        assert_eq!(
            removed.name().as_str(),
            "Office Printer (ShaPrint 10.0.0.5-48631)"
        );
        assert_eq!(broker.removed().len(), 1);
        assert_eq!(broker.removed()[0].printer().as_str(), "Office Printer");
    }

    #[tokio::test]
    async fn remove_is_blocked_before_elevation_when_queue_has_pending_jobs() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::failing("server is offline");
        let installer = FakeInstaller::new();
        let catalog = Arc::new(FakeCatalog {
            inspection: Ok(LocalQueueInspection::Matching {
                pending_jobs: Some(2),
            }),
            pending: Ok(2),
        });
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            false,
        )
        .with_catalog(catalog);

        let error = installation
            .remove("10.0.0.5:48631", "Office Printer")
            .await
            .expect_err("remove must be blocked while jobs are pending");

        assert_eq!(error.code(), ErrorCode::InvalidState);
        assert!(error.message().contains("2 jobs"));
        assert!(broker.removed().is_empty());
    }

    #[tokio::test]
    async fn remove_is_blocked_before_elevation_when_queue_is_mismatched() {
        let broker = Arc::new(RecordingBroker::default());
        let servers = FakeServers::failing("server is offline");
        let installer = FakeInstaller::new();
        let catalog = Arc::new(FakeCatalog {
            inspection: Ok(LocalQueueInspection::Mismatched),
            pending: Ok(0),
        });
        let installation = installation(
            Arc::clone(&broker),
            Arc::clone(&servers),
            Arc::clone(&installer),
            false,
        )
        .with_catalog(catalog);

        let error = installation
            .remove("10.0.0.5:48631", "Office Printer")
            .await
            .expect_err("remove must refuse mismatched queue");

        assert_eq!(error.code(), ErrorCode::InvalidState);
        assert!(error.message().contains("does not match"));
        assert!(broker.removed().is_empty());
    }
}
