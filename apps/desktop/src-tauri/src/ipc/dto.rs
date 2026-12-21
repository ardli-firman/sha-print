//! Serializable payloads exchanged with the frontend.
//!
//! These are the only shapes the UI sees; domain types stay free of serialization concerns. Ids,
//! states, and codes are stable strings (ADR 0002), and no payload carries credentials or print
//! job content.

use serde::{Deserialize, Serialize};

use crate::application::{ClientQueue, ImportReport, LocalPrinter, StartupStatus};
use crate::domain::{AppError, PrintFailure, RuntimeStatus, ServiceStatus};

/// Event the shell emits whenever runtime status changes.
pub const RUNTIME_STATUS_EVENT: &str = "runtime://status";

/// Event the shell emits whenever a print failure is reported or dismissed.
pub const PRINT_FAILURE_EVENT: &str = "runtime://print-failure";

/// Event the shell emits when the previous application's settings have been imported.
pub const LEGACY_IMPORT_EVENT: &str = "legacy://import";

/// Status of one supervised service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatusDto {
    /// Stable service id, for example `client-proxy`.
    pub id: String,
    /// Stable lifecycle state, for example `running`.
    pub state: String,
    /// Short note about the current state; never contains secrets or job content.
    pub detail: String,
}

impl From<&ServiceStatus> for ServiceStatusDto {
    fn from(status: &ServiceStatus) -> Self {
        Self {
            id: status.id().as_str().to_owned(),
            state: status.state().as_str().to_owned(),
            detail: status.detail().to_owned(),
        }
    }
}

/// Status of every service the shell supervises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeStatusDto {
    pub services: Vec<ServiceStatusDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_channel_configured: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_printers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_queues: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_failure: Option<PrintFailureDto>,
}

impl From<&RuntimeStatus> for RuntimeStatusDto {
    fn from(status: &RuntimeStatus) -> Self {
        Self {
            services: status
                .services()
                .iter()
                .map(ServiceStatusDto::from)
                .collect(),
            network_channel_configured: None,
            readiness: None,
            shared_printers: None,
            client_queues: None,
            failure_code: None,
            recent_failure: None,
        }
    }
}

/// One diagnostic check result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticCheckDto {
    /// Distinct subsystem checked: `daemon`, `ports`, `cups`, `trust`, `credential`, `firewall`.
    pub check: String,
    /// Stable check status: `ok`, `failed`, or `warning`.
    pub status: String,
    /// Stable error code when failed, for example `server-unavailable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// Safe human-readable summary of the condition. Never contains credentials or print content.
    pub detail: String,
    /// Concrete recovery action for resolving the failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
}

/// Comprehensive diagnostic view of the ShaPrint environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsReportDto {
    pub checks: Vec<DiagnosticCheckDto>,
    pub healthy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_failure: Option<PrintFailureDto>,
}

/// The latest print failure the shell reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrintFailureDto {
    /// Which print path failed: `client-forwarding` or `server-submission`.
    pub path: String,
    /// Stable code for the condition, for example `server-unavailable`.
    pub code: String,
    /// The queue the job was for, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub printer: Option<String>,
    /// What happened; never contains the Network Channel or document contents.
    pub message: String,
    /// The one action that resolves the failure.
    pub recovery: String,
    /// When the failure was observed, as milliseconds since the Unix epoch.
    pub observed_at_ms: u64,
}

impl From<&PrintFailure> for PrintFailureDto {
    fn from(failure: &PrintFailure) -> Self {
        Self {
            path: failure.path().as_str().to_owned(),
            code: failure.code().as_str().to_owned(),
            printer: failure.printer().map(|p| p.as_str().to_owned()),
            message: failure.message().to_owned(),
            recovery: failure.recovery().to_owned(),
            observed_at_ms: failure.observed_at_ms(),
        }
    }
}

/// Failure returned to the frontend: a stable code plus a human-readable message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppErrorDto {
    /// Stable error code, for example `invalid-state`.
    pub code: String,
    pub message: String,
}

impl From<&AppError> for AppErrorDto {
    fn from(error: &AppError) -> Self {
        Self {
            code: error.code_str().to_owned(),
            message: error.message().to_owned(),
        }
    }
}

/// One local printer queue as the sharing UI lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalPrinterDto {
    /// Queue name; also the `printer-name` clients see.
    pub name: String,
    /// Whether the server currently shares this queue with clients.
    pub shared: bool,
}

impl From<&LocalPrinter> for LocalPrinterDto {
    fn from(printer: &LocalPrinter) -> Self {
        Self {
            name: printer.name().as_str().to_owned(),
            shared: printer.shared(),
        }
    }
}

/// Every local queue and its sharing state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalPrintersDto {
    pub printers: Vec<LocalPrinterDto>,
}

impl From<&[LocalPrinter]> for LocalPrintersDto {
    fn from(printers: &[LocalPrinter]) -> Self {
        Self {
            printers: printers.iter().map(LocalPrinterDto::from).collect(),
        }
    }
}

/// Safe summary of an active or recent print job handled by the Server sharing endpoint.
///
/// Intentionally omits document names, document content, and Network Channel values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerPrintJobDto {
    pub id: i32,
    pub printer_name: String,
    pub state: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub can_cancel: bool,
}

impl From<crate::adapters::ipps::ServerJobSnapshot> for ServerPrintJobDto {
    fn from(job: crate::adapters::ipps::ServerJobSnapshot) -> Self {
        Self {
            id: job.id,
            printer_name: job.printer_name,
            state: job.state.to_owned(),
            created_at_ms: job.created_at_ms,
            updated_at_ms: job.updated_at_ms,
            can_cancel: job.can_cancel,
        }
    }
}

/// A ShaPrint Client queue recognised by the local printer service.
///
/// This DTO is shared by the headless Linux daemon and the desktop IPC commands, so it lives in
/// the feature-independent serialization module rather than the Tauri command module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecognisedClientQueueDto {
    pub queue_name: String,
    pub server_address: String,
    pub printer_name: String,
}

impl RecognisedClientQueueDto {
    pub fn parse_target(&self) -> Result<crate::domain::RecognisedClientQueue, AppError> {
        let address =
            crate::adapters::client_connections::ServerAddress::parse(&self.server_address)?;
        let printer = crate::domain::PrinterName::parse(&self.printer_name)?;
        Ok(crate::domain::RecognisedClientQueue::new(
            crate::domain::ClientQueueName::parse(&self.queue_name)?,
            address.normalized,
            printer,
        ))
    }
}

/// Session-only evidence. Optional test fields are absent on unsupported platforms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalTroubleshootingDto {
    pub target: RecognisedClientQueueDto,
    pub version: String,
    pub checks: Vec<DiagnosticCheckDto>,
    pub queue_empty: bool,
    pub test_print_enabled: bool,
    pub repair_enabled: bool,
    pub attempted_actions: Vec<TroubleshootingActionDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_media: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_symptom: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TroubleshootingActionDto {
    pub action: String,
    pub outcome: String,
}

impl From<crate::application::LocalTroubleshootingSnapshot> for LocalTroubleshootingDto {
    fn from(snapshot: crate::application::LocalTroubleshootingSnapshot) -> Self {
        let queue_empty = snapshot
            .checks
            .contains(&crate::application::LocalFinding::QueueEmpty);
        let repair_enabled = snapshot.is_repair_eligible();
        Self {
            target: snapshot.target.into(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            checks: snapshot
                .checks
                .into_iter()
                .map(|finding| {
                    let (check, status, detail, code) = finding.description();
                    DiagnosticCheckDto {
                        check: check.to_owned(),
                        status: status.to_owned(),
                        detail: detail.to_owned(),
                        code: code.map(|code| code.as_str().to_owned()),
                        recovery: None,
                    }
                })
                .collect(),
            queue_empty,
            test_print_enabled: false,
            repair_enabled,
            attempted_actions: Vec::new(),
            session_id: None,
            requested_media: None,
            submission: None,
            physical_result: None,
            user_symptom: None,
        }
    }
}

impl From<crate::application::TestPrintSnapshot> for LocalTroubleshootingDto {
    fn from(snapshot: crate::application::TestPrintSnapshot) -> Self {
        let enabled = snapshot.can_send();
        let mut dto = Self::from(snapshot.diagnostics);
        dto.session_id = Some(snapshot.session_id);
        dto.requested_media = snapshot
            .requested_media
            .map(|media| media.keyword().to_owned());
        dto.submission = Some(snapshot.submission.as_str().to_owned());
        dto.physical_result = Some(snapshot.physical_result.as_str().to_owned());
        dto.user_symptom = snapshot.user_symptom.map(|sym| sym.as_str().to_owned());
        dto.test_print_enabled = enabled;
        // Only an accepted or uncertain earlier attempt may have submitted a page;
        // blocked and rejected attempts never turn the next send into a "retry".
        let mut page_may_exist = false;
        dto.attempted_actions = snapshot
            .attempts
            .into_iter()
            .map(|outcome| {
                let action = if page_may_exist {
                    "retry-test-print"
                } else {
                    "send-test-print"
                };
                if matches!(
                    outcome,
                    crate::application::SubmissionOutcome::Accepted
                        | crate::application::SubmissionOutcome::Uncertain
                ) {
                    page_may_exist = true;
                }
                TroubleshootingActionDto {
                    action: action.to_owned(),
                    outcome: outcome.as_str().to_owned(),
                }
            })
            .collect();
        if snapshot.supported {
            dto.checks.push(DiagnosticCheckDto {
                check: "requested-media".to_owned(),
                status: if dto.requested_media.is_some() { "passed" } else { "inconclusive" }.to_owned(),
                code: if dto.requested_media.is_some() { None } else { Some("unsupported".to_owned()) },
                detail: if dto.requested_media.is_some() { "The Client queue default Requested media is supported." } else {
                    "The default Requested media is missing, unsupported, or could not be read. Inspect the native queue printing preferences, choose a supported default size, then check again. No substitute size will be used."
                }.to_owned(), recovery: None,
            });
        }
        dto
    }
}

impl From<crate::domain::RecognisedClientQueue> for RecognisedClientQueueDto {
    fn from(queue: crate::domain::RecognisedClientQueue) -> Self {
        Self {
            queue_name: queue.queue_name().to_string(),
            server_address: queue.server_address().to_string(),
            printer_name: queue.printer_name().to_string(),
        }
    }
}

/// The server identity a client user approves, and where clients reach it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerIdentityDto {
    /// Uppercase, colon-separated SHA-256 fingerprint of the server certificate.
    pub fingerprint: String,
    /// Port the sharing endpoint listens on.
    pub port: u16,
}

/// Whether ShaPrint starts with this user's Windows login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartupStatusDto {
    /// Whether this platform registers login startup at all.
    pub supported: bool,
    /// Whether the registration matches this installation.
    pub enabled: bool,
    /// The command a login launch runs; empty when the program could not be located.
    pub command: String,
}

impl From<&StartupStatus> for StartupStatusDto {
    fn from(status: &StartupStatus) -> Self {
        Self {
            supported: status.supported,
            enabled: status.enabled,
            command: status.command.clone(),
        }
    }
}

/// One setting from the previous ShaPrint app that this app does not take.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacySettingDto {
    /// Stable key, for example `client-queues`.
    pub key: String,
    pub label: String,
    /// Why this app does not take it.
    pub reason: String,
}

impl From<&crate::application::SkippedSetting> for LegacySettingDto {
    fn from(setting: &crate::application::SkippedSetting) -> Self {
        Self {
            key: setting.key.clone(),
            label: setting.label.clone(),
            reason: setting.reason.clone(),
        }
    }
}

/// What the move from the previous ShaPrint app did, or would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyImportReportDto {
    /// Whether the previous app left settings for this user.
    pub found: bool,
    /// Stable channel outcome, for example `imported`.
    pub channel: String,
    /// The sentence the window shows for that outcome; never contains the channel itself.
    pub channel_note: String,
    pub settings: Vec<LegacySettingDto>,
    /// Whether the previous app had queues the user has to select again.
    pub queues_need_reselection: bool,
}

impl From<&ImportReport> for LegacyImportReportDto {
    fn from(report: &ImportReport) -> Self {
        Self {
            found: report.found,
            channel: report.channel.as_str().to_owned(),
            channel_note: report.channel.note().to_owned(),
            settings: report.settings.iter().map(LegacySettingDto::from).collect(),
            queues_need_reselection: report.queues_need_reselection,
        }
    }
}

/// A native Windows queue the shell installed for a shared printer, and where it sends its jobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientQueueDto {
    /// Queue name as it appears in Windows print dialogs.
    pub queue_name: String,
    /// Canonical `host:port` of the server that shares the printer.
    pub server_address: String,
    /// Printer queue name on that server.
    pub printer_name: String,
    /// IPP URI the installed queue routes through; it points at the local proxy.
    pub uri: String,
}

impl From<&ClientQueue> for ClientQueueDto {
    fn from(queue: &ClientQueue) -> Self {
        Self {
            queue_name: queue.name().as_str().to_owned(),
            server_address: queue.request().server_address().to_owned(),
            printer_name: queue.request().printer().as_str().to_owned(),
            uri: queue.uri().to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ErrorCode, PrinterName, RuntimeStatus, ServiceId};

    fn status(id: ServiceId, state: crate::domain::ServiceState, detail: &str) -> ServiceStatus {
        let mut status = ServiceStatus::stopped(id);
        if state != crate::domain::ServiceState::Stopped {
            let _ = status.transition(crate::domain::ServiceState::Starting);
            let _ = status.transition(state);
        }
        status.set_detail(detail);
        status
    }

    #[test]
    fn runtime_status_payload_shape_is_stable() {
        let runtime = RuntimeStatus::new(vec![
            status(
                ServiceId::ClientProxy,
                crate::domain::ServiceState::Running,
                "running",
            ),
            status(
                ServiceId::ServerSharing,
                crate::domain::ServiceState::Stopped,
                "",
            ),
        ]);

        let payload = serde_json::to_value(RuntimeStatusDto::from(&runtime)).expect("serializes");
        assert_eq!(
            payload,
            serde_json::json!({
                "services": [
                    { "id": "client-proxy", "state": "running", "detail": "running" },
                    { "id": "server-sharing", "state": "stopped", "detail": "" }
                ]
            })
        );
    }

    #[test]
    fn error_payload_shape_is_stable() {
        let error = AppError::new(
            ErrorCode::InvalidState,
            "service 'server-sharing' is not running",
        );
        let payload = serde_json::to_value(AppErrorDto::from(&error)).expect("serializes");
        assert_eq!(
            payload,
            serde_json::json!({
                "code": "invalid-state",
                "message": "service 'server-sharing' is not running"
            })
        );
    }

    #[test]
    fn event_name_matches_the_frontend_contract() {
        assert_eq!(RUNTIME_STATUS_EVENT, "runtime://status");
    }

    #[test]
    fn local_printer_payload_shape_is_stable() {
        let printers = LocalPrintersDto::from(
            &[
                LocalPrinter::new(PrinterName::parse("HP LaserJet").expect("valid name"), true),
                LocalPrinter::new(PrinterName::parse("Zebra").expect("valid name"), false),
            ][..],
        );

        let payload = serde_json::to_value(printers).expect("serializes");
        assert_eq!(
            payload,
            serde_json::json!({
                "printers": [
                    { "name": "HP LaserJet", "shared": true },
                    { "name": "Zebra", "shared": false }
                ]
            })
        );
    }

    #[test]
    fn server_identity_payload_shape_is_stable() {
        let payload = serde_json::to_value(ServerIdentityDto {
            fingerprint: "AA:BB".to_owned(),
            port: 8631,
        })
        .expect("serializes");

        assert_eq!(
            payload,
            serde_json::json!({ "fingerprint": "AA:BB", "port": 8631 })
        );
    }

    #[test]
    fn print_failure_payload_shape_is_stable() {
        let queue = PrinterName::parse("Office Printer").expect("a valid queue name");
        let failure =
            crate::domain::PrintFailure::server(ErrorCode::QueueUnavailable, Some(&queue));

        let payload = serde_json::to_value(PrintFailureDto::from(&failure)).expect("serializes");

        assert_eq!(
            payload,
            serde_json::json!({
                "path": "server-submission",
                "code": "queue-unavailable",
                "printer": "Office Printer",
                "message": "The job for 'Office Printer' could not be submitted to the Windows printer queue.",
                "recovery": "Check that the printer is switched on and reachable from this computer, then print again.",
                "observed_at_ms": failure.observed_at_ms()
            })
        );
    }

    #[test]
    fn a_dismissed_print_failure_serializes_as_nothing() {
        let payload = serde_json::to_value(Option::<PrintFailureDto>::None).expect("serializes");
        assert_eq!(payload, serde_json::json!(null));
    }

    #[test]
    fn the_print_failure_event_name_matches_the_frontend_contract() {
        assert_eq!(PRINT_FAILURE_EVENT, "runtime://print-failure");
    }

    #[test]
    fn startup_status_payload_shape_is_stable() {
        let payload = serde_json::to_value(StartupStatusDto::from(&StartupStatus {
            supported: true,
            enabled: true,
            command: "\"C:\\ShaPrint\\shaprint-desktop.exe\" --background".to_owned(),
        }))
        .expect("serializes");

        assert_eq!(
            payload,
            serde_json::json!({
                "supported": true,
                "enabled": true,
                "command": "\"C:\\ShaPrint\\shaprint-desktop.exe\" --background"
            })
        );
    }

    #[test]
    fn legacy_import_payload_shape_is_stable() {
        use crate::application::{ChannelOutcome, ImportReport, SkippedSetting};

        let report = ImportReport {
            found: true,
            channel: ChannelOutcome::Imported,
            settings: vec![SkippedSetting {
                key: "client-queues".to_owned(),
                label: "Installed client printers".to_owned(),
                reason: "Printer queues are installed again from this app.".to_owned(),
            }],
            queues_need_reselection: true,
        };

        let payload =
            serde_json::to_value(LegacyImportReportDto::from(&report)).expect("serializes");

        assert_eq!(
            payload,
            serde_json::json!({
                "found": true,
                "channel": "imported",
                "channel_note": "Your Network Channel was imported from the previous ShaPrint app.",
                "settings": [{
                    "key": "client-queues",
                    "label": "Installed client printers",
                    "reason": "Printer queues are installed again from this app."
                }],
                "queues_need_reselection": true
            })
        );
    }

    #[test]
    fn the_legacy_import_event_name_matches_the_frontend_contract() {
        assert_eq!(LEGACY_IMPORT_EVENT, "legacy://import");
    }

    #[test]
    fn client_queue_payload_shape_is_stable() {
        let request = crate::domain::ClientQueueRequest::new(
            "10.0.0.5:8631",
            PrinterName::parse("Office Printer").expect("valid name"),
        )
        .expect("valid request");
        let queue = ClientQueue::new(
            request,
            "ipp://127.0.0.1:8632/ipp/print/10.0.0.5%3A8631/Office%20Printer".to_owned(),
        );

        let payload = serde_json::to_value(ClientQueueDto::from(&queue)).expect("serializes");
        assert_eq!(
            payload,
            serde_json::json!({
                "queue_name": "Office Printer (ShaPrint 10.0.0.5-8631)",
                "server_address": "10.0.0.5:8631",
                "printer_name": "Office Printer",
                "uri": "ipp://127.0.0.1:8632/ipp/print/10.0.0.5%3A8631/Office%20Printer"
            })
        );
    }

    #[test]
    fn diagnostics_report_payload_shape_is_stable() {
        let report = DiagnosticsReportDto {
            checks: vec![
                DiagnosticCheckDto {
                    check: "daemon".to_owned(),
                    status: "ok".to_owned(),
                    code: None,
                    detail: "shaprintd is running".to_owned(),
                    recovery: None,
                },
                DiagnosticCheckDto {
                    check: "firewall".to_owned(),
                    status: "failed".to_owned(),
                    code: Some("not-authorized".to_owned()),
                    detail: "inbound ports blocked".to_owned(),
                    recovery: Some("open ports".to_owned()),
                },
            ],
            healthy: false,
            recent_failure: None,
        };

        let payload = serde_json::to_value(report).expect("serializes");
        assert_eq!(
            payload,
            serde_json::json!({
                "checks": [
                    {
                        "check": "daemon",
                        "status": "ok",
                        "detail": "shaprintd is running"
                    },
                    {
                        "check": "firewall",
                        "status": "failed",
                        "code": "not-authorized",
                        "detail": "inbound ports blocked",
                        "recovery": "open ports"
                    }
                ],
                "healthy": false
            })
        );
    }
}
