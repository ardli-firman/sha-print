//! The elevated setup helper.
//!
//! ADR 0001: the desktop app runs as the logged-in user and a small helper with a narrow operation
//! surface handles the configuration that needs administrator rights. The helper is this same
//! executable started again with [`SETUP_FLAG`]; the app requests it through a UAC prompt and waits
//! for the result (ADR 0005).
//!
//! The helper reports a classified failure through its exit code ([`SetupFailureKind::exit_code`])
//! and keeps Windows' own text on standard error. Only the classification crosses the process
//! boundary, so the app can always say what the user should do next.

use crate::application::{ElevationBroker, InboundFirewallStatus};
use crate::domain::{ClientQueueRequest, PrinterName, SetupAction, SetupFailure, SetupFailureKind};

/// Command line flag that turns the executable into the elevated helper.
pub const SETUP_FLAG: &str = "--setup";

/// Command line option carrying the trusted server an install request targets.
pub const SERVER_OPTION: &str = "--server";

/// Command line option carrying the shared printer an install request targets.
pub const PRINTER_OPTION: &str = "--printer";

/// What the helper was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperRequest {
    /// A configuration action that needs no further input.
    Action(SetupAction),
    /// Install (or repair) the native Windows queue for one shared printer.
    InstallClientQueue(ClientQueueRequest),
    /// Recreate one existing native Windows queue to refresh its IPP capabilities.
    RepairClientQueue(ClientQueueRequest),
}

/// What a command line means for the executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandLine {
    /// Start the desktop app.
    Run,
    /// Perform one configuration action with administrator rights, then exit.
    Setup(HelperRequest),
    /// A malformed helper request; the app reports it instead of starting normally.
    Invalid(String),
}

/// Reads the helper request out of a command line.
pub fn parse_command_line<S: AsRef<str>>(arguments: &[S]) -> CommandLine {
    let mut arguments = arguments.iter().skip(1).map(AsRef::as_ref);
    loop {
        match arguments.next() {
            None => return CommandLine::Run,
            Some(SETUP_FLAG) => return parse_setup(&mut arguments),
            // Ignore anything the platform passes that is not ours.
            Some(_) => {}
        }
    }
}

/// Reads the action and any data that follows [`SETUP_FLAG`].
fn parse_setup(arguments: &mut dyn Iterator<Item = &str>) -> CommandLine {
    let Some(action) = arguments.next() else {
        return CommandLine::Invalid(SETUP_FLAG.to_owned());
    };
    match SetupAction::parse(action) {
        // Installing a queue is the one action that carries data, so it is parsed separately.
        Some(SetupAction::InstallPrinter) => parse_queue_request(arguments, false),
        Some(SetupAction::RepairPrinter) => parse_queue_request(arguments, true),
        Some(action) => CommandLine::Setup(HelperRequest::Action(action)),
        None => CommandLine::Invalid(action.to_owned()),
    }
}

/// Reads `--server` and `--printer`, both required exactly once.
///
/// An unrecognised option is an error rather than something to ignore: a typo must not silently
/// install a queue for the wrong server or printer.
fn parse_queue_request(arguments: &mut dyn Iterator<Item = &str>, repair: bool) -> CommandLine {
    let mut server: Option<&str> = None;
    let mut printer: Option<&str> = None;
    while let Some(option) = arguments.next() {
        let target = match option {
            SERVER_OPTION => &mut server,
            PRINTER_OPTION => &mut printer,
            other => return CommandLine::Invalid(other.to_owned()),
        };
        let Some(value) = arguments.next() else {
            return CommandLine::Invalid(option.to_owned());
        };
        if target.is_some() {
            return CommandLine::Invalid(option.to_owned());
        }
        *target = Some(value);
    }

    let (Some(server), Some(printer)) = (server, printer) else {
        let action = if repair {
            SetupAction::RepairPrinter
        } else {
            SetupAction::InstallPrinter
        };
        return CommandLine::Invalid(action.as_str().to_owned());
    };
    // The helper re-validates everything it was handed: it must not install a queue for an address
    // or printer the app would have refused.
    match PrinterName::parse(printer).and_then(|printer| ClientQueueRequest::new(server, printer)) {
        Ok(request) if repair => CommandLine::Setup(HelperRequest::RepairClientQueue(request)),
        Ok(request) => CommandLine::Setup(HelperRequest::InstallClientQueue(request)),
        Err(error) => CommandLine::Invalid(error.message().to_owned()),
    }
}

/// The parameters the app passes when it starts the helper for `request`.
pub fn helper_parameters(request: &HelperRequest) -> String {
    match request {
        HelperRequest::Action(action) => format!("{SETUP_FLAG} {}", action.as_str()),
        HelperRequest::InstallClientQueue(request) => format!(
            "{SETUP_FLAG} {} {SERVER_OPTION} {} {PRINTER_OPTION} {}",
            SetupAction::InstallPrinter.as_str(),
            quote_argument(request.server_address()),
            quote_argument(request.printer().as_str())
        ),
        HelperRequest::RepairClientQueue(request) => format!(
            "{SETUP_FLAG} {} {SERVER_OPTION} {} {PRINTER_OPTION} {}",
            SetupAction::RepairPrinter.as_str(),
            quote_argument(request.server_address()),
            quote_argument(request.printer().as_str())
        ),
    }
}

/// Quotes one argument the way the Windows command line parser expects.
///
/// A printer queue name may contain spaces and quotes, and `lpParameters` is a single string, so
/// quoting is what keeps the helper's options apart.
fn quote_argument(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for character in value.chars() {
        match character {
            '\\' => {
                backslashes += 1;
                quoted.push('\\');
            }
            '"' => {
                // Backslashes before a quote must be doubled so they do not escape it.
                for _ in 0..backslashes {
                    quoted.push('\\');
                }
                backslashes = 0;
                quoted.push('\\');
                quoted.push('"');
            }
            other => {
                backslashes = 0;
                quoted.push(other);
            }
        }
    }
    // Trailing backslashes would escape the closing quote, so they are doubled too.
    for _ in 0..backslashes {
        quoted.push('\\');
    }
    quoted.push('"');
    quoted
}

/// Requests administrator permission and runs the action elevated.
#[derive(Debug)]
pub struct SystemElevation {
    #[cfg(unix)]
    firewall_program: Option<std::path::PathBuf>,
    #[cfg(unix)]
    cups_endpoint: Option<crate::adapters::printers::cups::CupsServerEndpoint>,
    #[cfg(unix)]
    proxy_port: u16,
}

impl Default for SystemElevation {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemElevation {
    pub fn new() -> Self {
        Self {
            #[cfg(unix)]
            firewall_program: None,
            #[cfg(unix)]
            cups_endpoint: None,
            #[cfg(unix)]
            proxy_port: crate::adapters::CLIENT_PROXY_DEFAULT_PORT,
        }
    }

    #[cfg(unix)]
    pub fn with_linux_overrides(
        firewall_program: Option<std::path::PathBuf>,
        cups_endpoint: Option<crate::adapters::printers::cups::CupsServerEndpoint>,
        proxy_port: u16,
    ) -> Self {
        let port = if proxy_port == 0 {
            crate::adapters::CLIENT_PROXY_DEFAULT_PORT
        } else {
            proxy_port
        };
        Self {
            firewall_program,
            cups_endpoint,
            proxy_port: port,
        }
    }
}

impl ElevationBroker for SystemElevation {
    fn inbound_sharing_allowed(&self) -> Result<bool, SetupFailure> {
        Ok(self.inbound_sharing_status()? == InboundFirewallStatus::Allowed)
    }

    fn inbound_sharing_status(&self) -> Result<InboundFirewallStatus, SetupFailure> {
        #[cfg(windows)]
        {
            windows::inbound_sharing_status()
        }
        #[cfg(unix)]
        {
            let client = match &self.firewall_program {
                Some(program) => linux::LinuxFirewallClient::with_program(program),
                None => linux::LinuxFirewallClient::new(),
            };
            if client.inbound_sharing_allowed()? {
                Ok(InboundFirewallStatus::Allowed)
            } else {
                Ok(InboundFirewallStatus::MissingRules)
            }
        }
        #[cfg(not(any(windows, unix)))]
        {
            Err(SetupFailure::new(
                SetupFailureKind::Unsupported,
                "inbound firewall access is only supported on Windows and Linux",
            ))
        }
    }

    fn elevate(&self, action: SetupAction) -> Result<(), SetupFailure> {
        if !action.requires_elevation() {
            // Defensive: the use case filters these out, and running a routine action here would
            // prompt the user for nothing.
            return Err(SetupFailure::new(
                SetupFailureKind::InvalidRequest,
                format!("{} does not need administrator permission", action.as_str()),
            ));
        }
        if matches!(
            action,
            SetupAction::InstallPrinter | SetupAction::RepairPrinter
        ) {
            // Queue installation needs the printer it targets; it has its own operation.
            return Err(SetupFailure::new(
                SetupFailureKind::InvalidRequest,
                format!(
                    "{} needs the shared printer it targets; use the queue installation operation",
                    action.as_str()
                ),
            ));
        }
        #[cfg(unix)]
        if action == SetupAction::AllowInboundSharing {
            let client = match &self.firewall_program {
                Some(program) => linux::LinuxFirewallClient::with_program(program),
                None => linux::LinuxFirewallClient::new(),
            };
            return client.allow_inbound_sharing();
        }
        start_helper(&HelperRequest::Action(action))
    }

    fn install_queue(&self, request: &ClientQueueRequest) -> Result<(), SetupFailure> {
        #[cfg(unix)]
        {
            crate::adapters::queue_installation::platform_installer_with_endpoint(
                self.proxy_port,
                self.cups_endpoint.clone(),
            )
            .install(request)
        }
        #[cfg(not(unix))]
        start_helper(&HelperRequest::InstallClientQueue(request.clone()))
    }

    fn repair_queue(&self, request: &ClientQueueRequest) -> Result<(), SetupFailure> {
        #[cfg(unix)]
        {
            crate::adapters::queue_installation::platform_installer_with_endpoint(
                self.proxy_port,
                self.cups_endpoint.clone(),
            )
            .repair(request)
        }
        #[cfg(not(unix))]
        start_helper(&HelperRequest::RepairClientQueue(request.clone()))
    }
}

/// Performs one request from inside an elevated process of this same executable.
pub fn run_elevated(request: HelperRequest) -> Result<(), SetupFailure> {
    match request {
        HelperRequest::Action(action) => run_action(action),
        // Non-Windows builds report `unsupported` from their own adapter.
        HelperRequest::InstallClientQueue(request) => {
            crate::adapters::queue_installation::platform_installer().install(&request)
        }
        HelperRequest::RepairClientQueue(request) => {
            crate::adapters::queue_installation::platform_installer().repair(&request)
        }
    }
}

/// Performs one parameterless action from inside the elevated helper.
fn run_action(action: SetupAction) -> Result<(), SetupFailure> {
    if !action.requires_elevation() {
        return Err(SetupFailure::new(
            SetupFailureKind::InvalidRequest,
            format!("{} does not need administrator permission", action.as_str()),
        ));
    }

    #[cfg(windows)]
    {
        windows::perform(action)
    }
    #[cfg(unix)]
    {
        linux::perform(action)
    }
    #[cfg(not(any(windows, unix)))]
    {
        Err(SetupFailure::new(
            SetupFailureKind::Unsupported,
            format!(
                "{} needs administrator permission, which is only supported on Windows and Linux",
                action.as_str()
            ),
        ))
    }
}

#[cfg(unix)]
fn start_helper(request: &HelperRequest) -> Result<(), SetupFailure> {
    linux::start_helper(request)
}

#[cfg(not(any(windows, unix)))]
fn start_helper(request: &HelperRequest) -> Result<(), SetupFailure> {
    Err(SetupFailure::new(
        SetupFailureKind::Unsupported,
        format!(
            "{} needs administrator permission, which is only supported on Windows and Linux",
            helper_parameters(request)
        ),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) struct InboundRule {
    pub name: String,
    pub protocol: &'static str,
    pub port: u16,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn inbound_rules() -> Vec<InboundRule> {
    let mut rules = vec![InboundRule {
        name: format!("ShaPrint ({})", crate::adapters::ipps::DEFAULT_PORT),
        protocol: "TCP",
        port: crate::adapters::ipps::DEFAULT_PORT,
    }];
    rules.extend(
        crate::adapters::discovery::DISCOVERY_PORTS
            .iter()
            .map(|port| InboundRule {
                name: format!("ShaPrint discovery ({port})"),
                protocol: "UDP",
                port: *port,
            }),
    );
    rules
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn netsh_add_rule_args(rule: &InboundRule) -> Vec<String> {
    vec![
        "advfirewall".to_owned(),
        "firewall".to_owned(),
        "add".to_owned(),
        "rule".to_owned(),
        format!("name={}", rule.name),
        "dir=in".to_owned(),
        "action=allow".to_owned(),
        format!("protocol={}", rule.protocol),
        format!("localport={}", rule.port),
        "profile=any".to_owned(),
        "remoteip=any".to_owned(),
    ]
}

#[cfg(windows)]
fn start_helper(request: &HelperRequest) -> Result<(), SetupFailure> {
    windows::start_helper(request)
}

#[cfg(unix)]
pub mod linux {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::{inbound_rules, run_elevated, HelperRequest};
    use crate::domain::{SetupAction, SetupFailure, SetupFailureKind};

    const FIREWALL_CMD_CANDIDATES: [&str; 3] =
        ["/usr/bin/firewall-cmd", "/bin/firewall-cmd", "firewall-cmd"];

    /// Environment variable allowing tests or package smoke scripts to point at a controlled
    /// `firewall-cmd` binary.
    pub const FIREWALL_CMD_ENV: &str = "SHAPRINT_FIREWALL_CMD";

    const UFW_CANDIDATES: [&str; 4] = ["/usr/sbin/ufw", "/sbin/ufw", "/usr/bin/ufw", "ufw"];

    /// Environment variable allowing tests or package smoke scripts to point at a controlled
    /// `ufw` binary.
    pub const UFW_CMD_ENV: &str = "SHAPRINT_UFW_CMD";

    /// Returns the exact firewalld port specifications (`48631/tcp`, `48633/udp`) ShaPrint Server
    /// sharing requires.
    pub fn firewalld_port_specs() -> Vec<String> {
        inbound_rules()
            .into_iter()
            .map(|rule| format!("{}/{}", rule.port, rule.protocol.to_ascii_lowercase()))
            .collect()
    }

    fn locate_firewall_cmd() -> PathBuf {
        if let Ok(custom) = std::env::var(FIREWALL_CMD_ENV) {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        for candidate in FIREWALL_CMD_CANDIDATES {
            if candidate.starts_with('/') && Path::new(candidate).exists() {
                return PathBuf::from(candidate);
            }
        }
        PathBuf::from("firewall-cmd")
    }

    fn locate_ufw() -> PathBuf {
        if let Ok(custom) = std::env::var(UFW_CMD_ENV) {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        for candidate in UFW_CANDIDATES {
            if candidate.starts_with('/') && Path::new(candidate).exists() {
                return PathBuf::from(candidate);
            }
        }
        PathBuf::from("ufw")
    }

    /// Interacts with `ufw` (Uncomplicated Firewall) to verify and configure ShaPrint's exact
    /// Server sharing ports (`48631/tcp` and `48633/udp`).
    #[derive(Debug, Clone)]
    pub struct UfwClient {
        pub program: PathBuf,
    }

    impl Default for UfwClient {
        fn default() -> Self {
            Self::new()
        }
    }

    impl UfwClient {
        pub fn new() -> Self {
            Self {
                program: locate_ufw(),
            }
        }

        pub fn with_program(program: impl Into<PathBuf>) -> Self {
            Self {
                program: program.into(),
            }
        }

        /// Checks whether UFW allows inbound TCP 48631 and UDP 48633.
        ///
        /// If UFW is not installed or inactive, returns `Ok(true)` because UFW is not blocking traffic.
        pub fn inbound_sharing_allowed(&self) -> Result<bool, SetupFailure> {
            let output = match Command::new(&self.program).arg("status").output() {
                Ok(out) => out,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
                Err(error) => {
                    return Err(SetupFailure::new(
                        SetupFailureKind::Other,
                        format!("cannot run ufw status: {error}"),
                    ))
                }
            };

            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let combined = format!("{stdout} {stderr}").to_ascii_lowercase();

            if combined.contains("permission denied")
                || combined.contains("must be root")
                || combined.contains("not authorized")
            {
                return Err(SetupFailure::new(
                    SetupFailureKind::PermissionDenied,
                    "ufw requires root or sudo authorization to inspect firewall rules",
                ));
            }

            if combined.contains("status: inactive") {
                return Ok(true);
            }

            if !output.status.success() {
                return Err(classify_ufw_failure(&output));
            }

            if !combined.contains("status: active") {
                // Unknown or unparseable status, assume inactive/unmanaged
                return Ok(true);
            }

            let mut has_48631 = false;
            let mut has_48633 = false;
            for line in stdout.lines() {
                let trimmed = line.trim();
                let lower_line = trimmed.to_ascii_lowercase();
                let rule_part = match lower_line.split_once('#') {
                    Some((rule, _comment)) => rule.trim(),
                    None => lower_line.as_str(),
                };
                if (rule_part.contains("48631/tcp")
                    || (rule_part.contains("48631") && !rule_part.contains("/udp")))
                    && rule_part.contains("allow")
                    && !rule_part.contains("deny")
                    && !rule_part.contains("reject")
                {
                    has_48631 = true;
                }
                if (rule_part.contains("48633/udp")
                    || (rule_part.contains("48633") && !rule_part.contains("/tcp")))
                    && rule_part.contains("allow")
                    && !rule_part.contains("deny")
                    && !rule_part.contains("reject")
                {
                    has_48633 = true;
                }
            }

            Ok(has_48631 && has_48633)
        }

        /// Opens `48631/tcp` and `48633/udp` in UFW idempotently while preserving unrelated rules.
        pub fn allow_inbound_sharing(&self) -> Result<(), SetupFailure> {
            let rules = [
                ("48631/tcp", "ShaPrint Server IPPS"),
                ("48633/udp", "ShaPrint Server Discovery"),
            ];
            for (port_spec, comment) in rules {
                let output = Command::new(&self.program)
                    .args(["allow", port_spec, "comment", comment])
                    .output()
                    .map_err(|error| {
                        SetupFailure::new(
                            SetupFailureKind::Other,
                            format!("cannot run ufw allow {port_spec}: {error}"),
                        )
                    })?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let combined = format!("{stdout} {stderr}").to_ascii_lowercase();
                    if combined.contains("rule exists")
                        || combined.contains("skipping")
                        || combined.contains("updated")
                    {
                        continue;
                    }
                    return Err(classify_ufw_failure(&output));
                }
            }
            Ok(())
        }

        /// Removes `48631/tcp` and `48633/udp` from UFW while preserving unrelated rules.
        pub fn remove_inbound_sharing(&self) -> Result<(), SetupFailure> {
            let port_specs = ["48631/tcp", "48633/udp"];
            for port_spec in port_specs {
                let _ = Command::new(&self.program)
                    .args(["delete", "allow", port_spec])
                    .output();
            }
            Ok(())
        }
    }

    fn classify_ufw_failure(output: &std::process::Output) -> SetupFailure {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let combined = format!("{} {}", stdout.trim(), stderr.trim());
        let lower = combined.to_ascii_lowercase();
        let kind = if lower.contains("must be root")
            || lower.contains("permission denied")
            || lower.contains("not authorized")
        {
            SetupFailureKind::PermissionDenied
        } else {
            SetupFailureKind::Other
        };
        SetupFailure::new(kind, format!("ufw failed: {}", combined.trim()))
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum LinuxFirewallBackend {
        Firewalld,
        Ufw,
        None,
    }

    /// Unified Linux firewall client that coordinates `firewalld` (RHEL/AlmaLinux) and `ufw`
    /// (Ubuntu/Debian) dynamically based on active system managers.
    #[derive(Debug, Clone)]
    pub struct LinuxFirewallClient {
        pub firewalld: FirewalldClient,
        pub ufw: UfwClient,
    }

    impl Default for LinuxFirewallClient {
        fn default() -> Self {
            Self::new()
        }
    }

    impl LinuxFirewallClient {
        pub fn new() -> Self {
            Self {
                firewalld: FirewalldClient::new(),
                ufw: UfwClient::new(),
            }
        }

        pub fn with_program(program: impl Into<PathBuf>) -> Self {
            let path = program.into();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.contains("ufw") {
                Self {
                    firewalld: FirewalldClient::new(),
                    ufw: UfwClient::with_program(path),
                }
            } else {
                Self {
                    firewalld: FirewalldClient::with_program(path),
                    ufw: UfwClient::new(),
                }
            }
        }

        fn detect_backend(&self) -> LinuxFirewallBackend {
            if std::env::var_os(UFW_CMD_ENV).is_some() {
                return LinuxFirewallBackend::Ufw;
            }
            if std::env::var_os(FIREWALL_CMD_ENV).is_some() {
                return LinuxFirewallBackend::Firewalld;
            }

            // Check if firewalld is running
            if let Ok(out) = Command::new(&self.firewalld.program)
                .arg("--state")
                .output()
            {
                if out.status.success() {
                    return LinuxFirewallBackend::Firewalld;
                }
            }

            // Check if ufw is active
            if let Ok(out) = Command::new(&self.ufw.program).arg("status").output() {
                let stdout = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
                if stdout.contains("status: active") {
                    return LinuxFirewallBackend::Ufw;
                }
                let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
                if stderr.contains("permission denied") || stderr.contains("must be root") {
                    return LinuxFirewallBackend::Ufw;
                }
            }

            let has_ufw = Command::new(&self.ufw.program)
                .arg("--version")
                .output()
                .is_ok_and(|out| out.status.success());
            let has_firewalld = Command::new(&self.firewalld.program)
                .arg("--version")
                .output()
                .is_ok_and(|out| out.status.success());

            if has_ufw && !has_firewalld {
                LinuxFirewallBackend::Ufw
            } else if has_firewalld && !has_ufw {
                LinuxFirewallBackend::Firewalld
            } else {
                LinuxFirewallBackend::None
            }
        }

        pub fn inbound_sharing_allowed(&self) -> Result<bool, SetupFailure> {
            match self.detect_backend() {
                LinuxFirewallBackend::Firewalld => self.firewalld.inbound_sharing_allowed(),
                LinuxFirewallBackend::Ufw => self.ufw.inbound_sharing_allowed(),
                LinuxFirewallBackend::None => Ok(true),
            }
        }

        pub fn allow_inbound_sharing(&self) -> Result<(), SetupFailure> {
            match self.detect_backend() {
                LinuxFirewallBackend::Firewalld => self.firewalld.allow_inbound_sharing(),
                LinuxFirewallBackend::Ufw => self.ufw.allow_inbound_sharing(),
                LinuxFirewallBackend::None => Ok(()),
            }
        }

        pub fn remove_inbound_sharing(&self) -> Result<(), SetupFailure> {
            let _ = self.firewalld.remove_inbound_sharing();
            let _ = self.ufw.remove_inbound_sharing();
            Ok(())
        }
    }

    /// Interacts with `firewalld` via `firewall-cmd` to verify and open ShaPrint's exact Server
    /// sharing ports (`48631/tcp` and `48633/udp`).
    #[derive(Debug, Clone)]
    pub struct FirewalldClient {
        program: PathBuf,
    }

    impl Default for FirewalldClient {
        fn default() -> Self {
            Self::new()
        }
    }

    impl FirewalldClient {
        pub fn new() -> Self {
            Self {
                program: locate_firewall_cmd(),
            }
        }

        pub fn with_program(program: impl Into<PathBuf>) -> Self {
            Self {
                program: program.into(),
            }
        }

        /// Checks whether `firewalld` allows inbound TCP `48631` and UDP `48633`.
        ///
        /// If `firewall-cmd` is not installed or `firewalld` is not running (exit code `252`),
        /// returns `Ok(true)` because `firewalld` is not blocking inbound traffic on this host.
        pub fn inbound_sharing_allowed(&self) -> Result<bool, SetupFailure> {
            let state_output = match Command::new(&self.program).arg("--state").output() {
                Ok(output) => output,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
                Err(error) => {
                    return Err(SetupFailure::new(
                        SetupFailureKind::Other,
                        format!("cannot run firewall-cmd --state: {error}"),
                    ))
                }
            };

            if !state_output.status.success() {
                let code = state_output.status.code().unwrap_or(1);
                let combined = format!(
                    "{} {}",
                    String::from_utf8_lossy(&state_output.stdout),
                    String::from_utf8_lossy(&state_output.stderr)
                )
                .to_ascii_lowercase();
                if code == 252 || combined.contains("not running") {
                    return Ok(true);
                }
                if combined.contains("not authorized")
                    || combined.contains("authorization failed")
                    || combined.contains("permission denied")
                {
                    return Err(SetupFailure::new(
                        SetupFailureKind::PermissionDenied,
                        "firewall-cmd requires root or polkit authorization to inspect firewall state",
                    ));
                }
                return Err(SetupFailure::new(
                    SetupFailureKind::Other,
                    format!("firewall-cmd --state failed with code {code}"),
                ));
            }

            for spec in firewalld_port_specs() {
                let query = Command::new(&self.program)
                    .arg(format!("--query-port={spec}"))
                    .output()
                    .map_err(|error| {
                        SetupFailure::new(
                            SetupFailureKind::Other,
                            format!("cannot query firewalld port {spec}: {error}"),
                        )
                    })?;
                if !query.status.success() {
                    return Ok(false);
                }
            }
            Ok(true)
        }

        /// Opens `48631/tcp` and `48633/udp` in both the active runtime zone and permanent
        /// configuration idempotently.
        pub fn allow_inbound_sharing(&self) -> Result<(), SetupFailure> {
            let specs = firewalld_port_specs();
            for spec in &specs {
                let query = Command::new(&self.program)
                    .arg(format!("--query-port={spec}"))
                    .output()
                    .map_err(|error| {
                        SetupFailure::new(
                            SetupFailureKind::Other,
                            format!("cannot query firewalld port {spec}: {error}"),
                        )
                    })?;
                if !query.status.success() {
                    let add = Command::new(&self.program)
                        .arg(format!("--add-port={spec}"))
                        .output()
                        .map_err(|error| {
                            SetupFailure::new(
                                SetupFailureKind::Other,
                                format!("cannot add runtime firewalld port {spec}: {error}"),
                            )
                        })?;
                    if !add.status.success() {
                        return Err(classify_firewalld_failure(&add));
                    }
                }
            }

            let mut perm_cmd = Command::new(&self.program);
            perm_cmd.arg("--permanent");
            for spec in &specs {
                perm_cmd.arg(format!("--add-port={spec}"));
            }
            let perm_out = perm_cmd.output().map_err(|error| {
                SetupFailure::new(
                    SetupFailureKind::Other,
                    format!("cannot persist firewalld ports: {error}"),
                )
            })?;
            if !perm_out.status.success() {
                return Err(classify_firewalld_failure(&perm_out));
            }
            Ok(())
        }

        /// Removes `48631/tcp` and `48633/udp` from both runtime and permanent configuration idempotently.
        pub fn remove_inbound_sharing(&self) -> Result<(), SetupFailure> {
            let state_output = match Command::new(&self.program).arg("--state").output() {
                Ok(output) => output,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => {
                    return Err(SetupFailure::new(
                        SetupFailureKind::Other,
                        format!("cannot run firewall-cmd --state: {error}"),
                    ))
                }
            };
            if !state_output.status.success() {
                // If firewalld is not running, no runtime rules exist
                return Ok(());
            }

            let specs = firewalld_port_specs();
            for spec in &specs {
                let _ = Command::new(&self.program)
                    .arg(format!("--remove-port={spec}"))
                    .output();
            }

            for spec in &specs {
                let _ = Command::new(&self.program)
                    .args(["--permanent", &format!("--remove-port={spec}")])
                    .output();
            }
            Ok(())
        }
    }

    fn classify_firewalld_failure(output: &std::process::Output) -> SetupFailure {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let combined = format!("{} {}", stdout.trim(), stderr.trim());
        let lower = combined.to_ascii_lowercase();
        let kind = if lower.contains("not authorized")
            || lower.contains("authorization failed")
            || lower.contains("permission denied")
            || lower.contains("polkit")
            || output.status.code() == Some(114)
        {
            SetupFailureKind::PermissionDenied
        } else {
            SetupFailureKind::Other
        };
        SetupFailure::new(kind, format!("firewall-cmd failed: {}", combined.trim()))
    }

    pub fn inbound_sharing_allowed() -> Result<bool, SetupFailure> {
        LinuxFirewallClient::new().inbound_sharing_allowed()
    }

    pub fn perform(action: SetupAction) -> Result<(), SetupFailure> {
        match action {
            SetupAction::AllowInboundSharing => LinuxFirewallClient::new().allow_inbound_sharing(),
            other => Err(SetupFailure::new(
                SetupFailureKind::InvalidRequest,
                format!(
                    "{} has no parameterless helper implementation",
                    other.as_str()
                ),
            )),
        }
    }

    pub fn start_helper(request: &HelperRequest) -> Result<(), SetupFailure> {
        // On Linux, `shaprintd` / `shaprintctl` or `firewall-cmd` (via polkit/DBus) executes the
        // narrow action directly without spawning a Windows ShellExecuteExW helper.
        run_elevated(request.clone())
    }
}

/// Builds the PowerShell script to verify effective Windows firewall policy.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn build_windows_firewall_inspection_script(rules: &[InboundRule]) -> String {
    let named_list = rules
        .iter()
        .map(|r| format!("'{}'", r.name.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(", ");

    let targets = rules
        .iter()
        .map(|r| {
            format!(
                "@{{ Protocol = '{proto}'; Port = '{port}'; Name = '{name}' }}",
                proto = r.protocol,
                port = r.port,
                name = r.name.replace('\'', "''")
            )
        })
        .collect::<Vec<_>>()
        .join(",\n    ");

    format!(
        r#"$ErrorActionPreference = 'Stop'
function RuleProfiles($rule) {{
  return @($rule.Profile.ToString().Split(',') | ForEach-Object {{ $_.Trim() }})
}}
function OverlapsActiveProfile($rule) {{
  $profiles = @(RuleProfiles $rule)
  if ($profiles -contains 'Any') {{ return $true }}
  foreach ($profile in $profiles) {{ if ($needed.ContainsKey($profile) -and $needed[$profile]) {{ return $true }} }}
  return $false
}}
function Unrestricted($rule) {{
  if ($rule.PackageFamilyName -and $rule.PackageFamilyName -ne 'Any') {{ return $false }}
  $address = Get-NetFirewallAddressFilter -AssociatedNetFirewallRule $rule -ErrorAction Stop
  $application = Get-NetFirewallApplicationFilter -AssociatedNetFirewallRule $rule -ErrorAction Stop
  $service = Get-NetFirewallServiceFilter -AssociatedNetFirewallRule $rule -ErrorAction Stop
  $interface = Get-NetFirewallInterfaceFilter -AssociatedNetFirewallRule $rule -ErrorAction Stop
  $type = Get-NetFirewallInterfaceTypeFilter -AssociatedNetFirewallRule $rule -ErrorAction Stop
  $security = Get-NetFirewallSecurityFilter -AssociatedNetFirewallRule $rule -ErrorAction Stop
  return ((@($address.LocalAddress) -contains 'Any') -and (@($address.RemoteAddress) -contains 'Any') -and
          $application.Program -eq 'Any' -and (-not $application.Package -or $application.Package -eq 'Any') -and
          $service.Service -eq 'Any' -and (@($interface.InterfaceAlias) -contains 'Any') -and
          $type.InterfaceType -eq 'Any' -and $security.Authentication -eq 'NotRequired')
}}
function BlocksClients($rule) {{
  if (-not (OverlapsActiveProfile $rule)) {{ return $false }}
  $application = Get-NetFirewallApplicationFilter -AssociatedNetFirewallRule $rule -ErrorAction Stop
  if ($application.Program -ne 'Any' -and
      [Environment]::ExpandEnvironmentVariables($application.Program) -ine $env:SHAPRINT_FIREWALL_EXE) {{ return $false }}
  if ($application.Package -and $application.Package -ne 'Any') {{ return $false }}
  $service = Get-NetFirewallServiceFilter -AssociatedNetFirewallRule $rule -ErrorAction Stop
  if ($service.Service -ne 'Any') {{ return $false }}
  $address = Get-NetFirewallAddressFilter -AssociatedNetFirewallRule $rule -ErrorAction Stop
  if (@($address.RemoteAddress) -contains '127.0.0.1' -or @($address.RemoteAddress) -contains '::1') {{
    if (@($address.RemoteAddress) -notcontains 'Any' -and @($address.RemoteAddress).Count -eq 1) {{ return $false }}
  }}
  return $true
}}
function PortMatchesExact($filter, $protocol, $port) {{
  if (($filter.Protocol.ToString() -eq $protocol -or $filter.Protocol.ToString() -eq 'Any') -and
      (@($filter.LocalPort) -contains $port) -and
      (@($filter.RemotePort) -contains 'Any')) {{ return $true }}
  return $false
}}
function PortMatchesAny($filter, $protocol) {{
  if (($filter.Protocol.ToString() -eq $protocol -or $filter.Protocol.ToString() -eq 'Any') -and
      (@($filter.LocalPort) -contains 'Any') -and
      (@($filter.RemotePort) -contains 'Any')) {{ return $true }}
  return $false
}}
function IsCovered($covered) {{
  return ((-not $needed.Domain -or $covered.Domain) -and
          (-not $needed.Private -or $covered.Private) -and
          (-not $needed.Public -or $covered.Public))
}}
function UpdateCoverage($covered, $rule) {{
  $profiles = @(RuleProfiles $rule)
  if ($profiles -contains 'Any') {{
    $covered.Domain = $true
    $covered.Private = $true
    $covered.Public = $true
  }} else {{
    foreach ($p in $profiles) {{
      if ($covered.ContainsKey($p)) {{ $covered[$p] = $true }}
    }}
  }}
}}
try {{
  $needed = @{{ Domain = $false; Private = $false; Public = $false }}
  $defaults = @{{ Domain = $false; Private = $false; Public = $false }}
  foreach ($profile in @(Get-NetFirewallProfile -PolicyStore ActiveStore -ErrorAction Stop)) {{
    if ($profile.Enabled -eq 'True') {{
      if ($profile.AllowInboundRules -eq 'False') {{ exit 5 }}
      $needed[$profile.Name] = $true
      $defaults[$profile.Name] = ($profile.DefaultInboundAction -eq 'Allow')
    }}
  }}
  if (-not ($needed.Domain -or $needed.Private -or $needed.Public)) {{ exit 0 }}

  $blockRules = @(Get-NetFirewallRule -PolicyStore ActiveStore -Action Block -Enabled True -Direction Inbound -ErrorAction SilentlyContinue)
  $blockRuleMap = @{{}}
  foreach ($b in $blockRules) {{ $blockRuleMap[$b.InstanceID] = $b }}
  $blockFilters = @($blockRules | Get-NetFirewallPortFilter -ErrorAction SilentlyContinue)

  $namedRules = @(Get-NetFirewallRule -DisplayName @({named_list}) -PolicyStore ActiveStore -ErrorAction SilentlyContinue |
    Where-Object {{ $_.Enabled -eq 'True' -and $_.Action -eq 'Allow' -and $_.Direction -eq 'Inbound' }})
  $namedRuleMap = @{{}}
  foreach ($r in $namedRules) {{ $namedRuleMap[$r.InstanceID] = $r }}
  $namedFilters = @($namedRules | Get-NetFirewallPortFilter -ErrorAction SilentlyContinue)

  $fallbackLoaded = $false
  $fallbackRuleMap = $null
  $fallbackFilters = $null
  $fallbackAppMap = $null

  $checkPorts = @(
    {targets}
  )

  foreach ($target in $checkPorts) {{
    $proto = $target.Protocol
    $port = $target.Port

    foreach ($bf in $blockFilters) {{
      if ((PortMatchesExact $bf $proto $port) -or (PortMatchesAny $bf $proto)) {{
        $bRule = $blockRuleMap[$bf.InstanceID]
        if ($bRule -and (BlocksClients $bRule)) {{ exit 4 }}
      }}
    }}

    $covered = @{{ Domain = $defaults.Domain; Private = $defaults.Private; Public = $defaults.Public }}

    foreach ($nf in $namedFilters) {{
      if ((PortMatchesExact $nf $proto $port) -or (PortMatchesAny $nf $proto)) {{
        $nRule = $namedRuleMap[$nf.InstanceID]
        if ($nRule -and (Unrestricted $nRule)) {{
          UpdateCoverage $covered $nRule
        }}
      }}
    }}

    if (IsCovered $covered) {{ continue }}

    if (-not $fallbackLoaded) {{
      $allAllow = @(Get-NetFirewallRule -PolicyStore ActiveStore -Action Allow -Enabled True -Direction Inbound -ErrorAction Stop)
      $fallbackRuleMap = @{{}}
      foreach ($ar in $allAllow) {{ $fallbackRuleMap[$ar.InstanceID] = $ar }}
      $fallbackFilters = @($allAllow | Get-NetFirewallPortFilter -ErrorAction Stop)
      $fallbackLoaded = $true
    }}

    foreach ($af in $fallbackFilters) {{
      if (PortMatchesExact $af $proto $port) {{
        $aRule = $fallbackRuleMap[$af.InstanceID]
        if ($aRule -and (Unrestricted $aRule)) {{
          UpdateCoverage $covered $aRule
          if (IsCovered $covered) {{ break }}
        }}
      }}
    }}

    if (IsCovered $covered) {{ continue }}

    if ($fallbackAppMap -eq $null) {{
      $anyFilterRules = @($fallbackFilters | Where-Object {{ PortMatchesAny $_ $proto }} | ForEach-Object {{ $fallbackRuleMap[$_.InstanceID] }} | Where-Object {{ $_ -ne $null }})
      $fallbackAppMap = @{{}}
      if ($anyFilterRules.Count -gt 0) {{
        $apps = @($anyFilterRules | Get-NetFirewallApplicationFilter -ErrorAction Stop)
        foreach ($app in $apps) {{ $fallbackAppMap[$app.InstanceID] = $app }}
      }}
    }}

    foreach ($af in $fallbackFilters) {{
      if (PortMatchesAny $af $proto) {{
        $app = $fallbackAppMap[$af.InstanceID]
        if ($app -and ($app.Program -eq 'Any' -or ([Environment]::ExpandEnvironmentVariables($app.Program) -ieq $env:SHAPRINT_FIREWALL_EXE))) {{
          $aRule = $fallbackRuleMap[$af.InstanceID]
          if ($aRule -and (Unrestricted $aRule)) {{
            UpdateCoverage $covered $aRule
            if (IsCovered $covered) {{ break }}
          }}
        }}
      }}
    }}

    if (-not (IsCovered $covered)) {{ exit 2 }}
  }}
  exit 0
}} catch {{
  exit 3
}}
"#
    )
}

/// Encodes a PowerShell command string as UTF-16LE Base64 for `-EncodedCommand`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn encode_powershell_command(command: &str) -> String {
    use base64::Engine as _;
    let utf16_bytes: Vec<u8> = command.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(utf16_bytes)
}

/// PowerShell `-EncodedCommand` bootstrapper that reads the full script from standard input and
/// invokes it as a single `ScriptBlock`.
///
/// This avoids writing executable `.ps1` files to `%TEMP%` (preventing medium-integrity TOCTOU
/// swaps when running elevated), avoids GPO `MachinePolicy` script-file execution-policy blocks,
/// avoids PowerShell 5.1 `-Command -` interactive parser truncation on blank lines, and keeps the
/// command line short regardless of script size.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) const POWERSHELL_STDIN_BOOTSTRAP: &str =
    "$code = [Console]::In.ReadToEnd(); & ([ScriptBlock]::Create($code))";

/// Builds the PowerShell script that removes conflicting local (`PersistentStore`) inbound Block
/// rules targeting the ShaPrint executable or ShaPrint's exact dedicated ports.
///
/// Safety boundaries (aligned with `BlocksClients` in the inspection script):
/// - Only touches `PersistentStore` (never GPO/MDM stores).
/// - Only touches `Direction = Inbound`, `Action = Block`, `Enabled = True`.
/// - Only removes rules that overlap an active firewall profile, apply to any service, and do not
///   exclusively target loopback (`127.0.0.1`/`::1`).
/// - Never removes rules targeting other programs or broad `Program = Any` + `LocalPort = Any` rules.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn build_windows_firewall_unblock_script(rules: &[InboundRule]) -> String {
    let targets = rules
        .iter()
        .map(|r| {
            format!(
                "@{{ Protocol = '{proto}'; Port = '{port}' }}",
                proto = r.protocol,
                port = r.port
            )
        })
        .collect::<Vec<_>>()
        .join(",\n    ");

    format!(
        r#"$ErrorActionPreference = 'Stop'
function RuleProfiles($rule) {{
  return @($rule.Profile.ToString().Split(',') | ForEach-Object {{ $_.Trim() }})
}}
function OverlapsActiveProfile($rule) {{
  $profiles = @(RuleProfiles $rule)
  if ($profiles -contains 'Any') {{ return $true }}
  foreach ($profile in $profiles) {{ if ($needed.ContainsKey($profile) -and $needed[$profile]) {{ return $true }} }}
  return $false
}}
function PortMatchesExact($filter, $protocol, $port) {{
  if (($filter.Protocol.ToString() -eq $protocol -or $filter.Protocol.ToString() -eq 'Any') -and
      (@($filter.LocalPort) -contains $port) -and
      (@($filter.RemotePort) -contains 'Any')) {{ return $true }}
  return $false
}}
function BlocksClientsScope($rule) {{
  if (-not (OverlapsActiveProfile $rule)) {{ return $false }}
  $service = Get-NetFirewallServiceFilter -AssociatedNetFirewallRule $rule -ErrorAction Stop
  if ($service.Service -ne 'Any') {{ return $false }}
  $address = Get-NetFirewallAddressFilter -AssociatedNetFirewallRule $rule -ErrorAction Stop
  if (@($address.RemoteAddress) -contains '127.0.0.1' -or @($address.RemoteAddress) -contains '::1') {{
    if (@($address.RemoteAddress) -notcontains 'Any' -and @($address.RemoteAddress).Count -eq 1) {{ return $false }}
  }}
  return $true
}}
try {{
  $needed = @{{ Domain = $false; Private = $false; Public = $false }}
  foreach ($profile in @(Get-NetFirewallProfile -PolicyStore ActiveStore -ErrorAction Stop)) {{
    if ($profile.Enabled -eq 'True') {{
      $needed[$profile.Name] = $true
    }}
  }}
  if (-not ($needed.Domain -or $needed.Private -or $needed.Public)) {{ exit 0 }}

  $targets = @(
    {targets}
  )

  $blockRules = @(Get-NetFirewallRule -PolicyStore PersistentStore -Action Block -Enabled True -Direction Inbound -ErrorAction SilentlyContinue)
  if ($blockRules.Count -eq 0) {{ exit 0 }}

  $appMap = @{{}}
  foreach ($app in @($blockRules | Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue)) {{
    $appMap[$app.InstanceID] = $app
  }}

  $portMap = @{{}}
  foreach ($pf in @($blockRules | Get-NetFirewallPortFilter -ErrorAction SilentlyContinue)) {{
    $portMap[$pf.InstanceID] = $pf
  }}

  foreach ($rule in $blockRules) {{
    $app = $appMap[$rule.InstanceID]
    if (-not $app) {{ continue }}
    if ($app.Package -and $app.Package -ne 'Any') {{ continue }}
    $pf = $portMap[$rule.InstanceID]
    if (-not $pf) {{ continue }}

    $remove = $false
    if ($app.Program -ne 'Any' -and
        [Environment]::ExpandEnvironmentVariables($app.Program) -ieq $env:SHAPRINT_FIREWALL_EXE) {{
      foreach ($target in $targets) {{
        $protoMatches = ($pf.Protocol.ToString() -eq $target.Protocol -or $pf.Protocol.ToString() -eq 'Any')
        $anyLocalPort = ($protoMatches -and (@($pf.LocalPort) -contains 'Any') -and (@($pf.RemotePort) -contains 'Any'))
        if ((PortMatchesExact $pf $target.Protocol $target.Port) -or $anyLocalPort) {{
          $remove = $true
          break
        }}
      }}
    }} elseif ($app.Program -eq 'Any') {{
      foreach ($target in $targets) {{
        if (PortMatchesExact $pf $target.Protocol $target.Port) {{
          $remove = $true
          break
        }}
      }}
    }}

    if ($remove -and (BlocksClientsScope $rule)) {{
      Remove-NetFirewallRule -Name $rule.Name -PolicyStore PersistentStore -ErrorAction SilentlyContinue
    }}
  }}
  exit 0
}} catch {{
  exit 3
}}
"#
    )
}

#[cfg(windows)]
mod windows {
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, TerminateProcess, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
        SHELLEXECUTEINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    use super::{
        build_windows_firewall_inspection_script as build_firewall_inspection_script,
        build_windows_firewall_unblock_script as build_firewall_unblock_script,
        encode_powershell_command, helper_parameters, inbound_rules, netsh_add_rule_args,
        HelperRequest, POWERSHELL_STDIN_BOOTSTRAP,
    };
    use crate::application::InboundFirewallStatus;
    use crate::domain::{SetupAction, SetupFailure, SetupFailureKind};

    /// Windows error raised when the user declines the UAC prompt.
    const ERROR_CANCELLED: u32 = 1223;

    /// Environment variable used in tests to redirect PowerShell commands to a mock runner.
    pub const POWERSHELL_CMD_ENV: &str = "SHAPRINT_POWERSHELL_CMD";

    /// Environment variable used in tests to override the Windows firewall inspection timeout.
    pub const FIREWALL_TIMEOUT_MS_ENV: &str = "SHAPRINT_FIREWALL_TIMEOUT_MS";

    fn locate_powershell() -> std::path::PathBuf {
        if let Ok(custom) = std::env::var(POWERSHELL_CMD_ENV) {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return std::path::PathBuf::from(trimmed);
            }
        }
        std::path::PathBuf::from("powershell.exe")
    }

    fn firewall_timeout() -> std::time::Duration {
        if let Ok(custom) = std::env::var(FIREWALL_TIMEOUT_MS_ENV) {
            if let Ok(ms) = custom.trim().parse::<u64>() {
                return std::time::Duration::from_millis(ms);
            }
        }
        std::time::Duration::from_secs(60)
    }

    /// How long the app waits for the helper before it gives up and terminates it. Installing a
    /// queue talks to the spooler, which can be slow, but it must never hang the app forever.
    const HELPER_TIMEOUT_MILLIS: u32 = 120_000;

    /// How the helper process ended.
    enum HelperWait {
        Exited(u32),
        /// The helper overstayed its deadline; `terminated` says whether Windows ended it.
        TimedOut {
            terminated: bool,
        },
        Unreported,
    }

    /// Returns whether the current process is running with elevated (administrator) privileges.
    pub(super) fn is_elevated() -> bool {
        use windows_sys::Win32::Security::{
            GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
            let mut size = size_of::<TOKEN_ELEVATION>() as u32;
            let success = GetTokenInformation(
                token,
                TokenElevation,
                &mut elevation as *mut _ as *mut _,
                size,
                &mut size,
            );
            CloseHandle(token);
            success != 0 && elevation.TokenIsElevated != 0
        }
    }

    /// Re-runs this executable elevated and waits for the helper to finish.
    pub(super) fn start_helper(request: &HelperRequest) -> Result<(), SetupFailure> {
        if is_elevated() {
            log::info!("current process is already elevated; performing action directly");
            return super::run_elevated(request.clone());
        }

        let executable = std::env::current_exe().map_err(|error| {
            SetupFailure::new(
                SetupFailureKind::Other,
                format!("cannot locate this application: {error}"),
            )
        })?;
        let verb = wide("runas");
        let file = wide_path(&executable);
        let parameters = wide(&helper_parameters(request));

        // Safety: the strings stay alive for the duration of the call, and `info` is a plain
        // output structure the shell fills in.
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpVerb: verb.as_ptr(),
            lpFile: file.as_ptr(),
            lpParameters: parameters.as_ptr(),
            nShow: SW_SHOWNORMAL,
            ..Default::default()
        };
        // Safety: `info` is fully initialised and outlives the call.
        let started = unsafe { ShellExecuteExW(&mut info) };
        if started == 0 {
            // Safety: no pointers are involved.
            let code = unsafe { GetLastError() };
            if code == ERROR_CANCELLED {
                return Err(SetupFailure::new(
                    SetupFailureKind::PermissionDenied,
                    "the UAC prompt was dismissed",
                ));
            }
            return Err(SetupFailure::new(
                SetupFailureKind::Other,
                format!("cannot start the setup helper (Windows error {code})"),
            ));
        }

        let waited = wait_for(info.hProcess);
        // Safety: the shell handed us the process handle and we are done with it.
        if !info.hProcess.is_null() {
            unsafe { CloseHandle(info.hProcess) };
        }

        match waited {
            HelperWait::Exited(0) => {
                log::info!("setup helper finished action={}", verb_summary(request));
                Ok(())
            }
            HelperWait::Exited(code) => Err(SetupFailure::new(
                super::classify_exit_code(code as i32),
                format!("the setup helper exited with code {code}"),
            )),
            HelperWait::TimedOut { terminated } => Err(super::timed_out_failure(terminated)),
            HelperWait::Unreported => Err(SetupFailure::new(
                SetupFailureKind::Other,
                "the setup helper did not report a result",
            )),
        }
    }

    /// What the helper was asked to do, for the log line only.
    fn verb_summary(request: &HelperRequest) -> String {
        match request {
            HelperRequest::Action(action) => action.as_str().to_owned(),
            HelperRequest::InstallClientQueue(request) => {
                format!("install-printer queue={}", request.queue_name())
            }
            HelperRequest::RepairClientQueue(request) => {
                format!("repair-printer queue={}", request.queue_name())
            }
        }
    }

    /// Waits for the helper, terminating it if it overstays its deadline.
    fn wait_for(process: HANDLE) -> HelperWait {
        if process.is_null() {
            return HelperWait::Unreported;
        }
        // Safety: `process` is a live process handle owned by the caller.
        let waited = unsafe { WaitForSingleObject(process, HELPER_TIMEOUT_MILLIS) };
        if waited == WAIT_TIMEOUT {
            // Safety: `process` is a live handle to the helper we started.
            //
            // The app runs unelevated while the helper runs elevated, and Windows integrity control
            // refuses write access to a higher-integrity process, so ending it can legitimately
            // fail. Report what actually happened rather than claiming the helper was stopped.
            let terminated = unsafe { TerminateProcess(process, 1) } != 0;
            return HelperWait::TimedOut { terminated };
        }
        if waited != WAIT_OBJECT_0 {
            return HelperWait::Unreported;
        }
        let mut exit_code = u32::MAX;
        // Safety: `process` is signalled and `exit_code` is writable.
        if unsafe { GetExitCodeProcess(process, &mut exit_code) } == 0 {
            return HelperWait::Unreported;
        }
        HelperWait::Exited(exit_code)
    }

    /// Carries out the action inside the elevated process.
    pub(super) fn perform(action: SetupAction) -> Result<(), SetupFailure> {
        match action {
            SetupAction::AllowInboundSharing => allow_inbound_sharing(),
            // The caller routes these two to their own operations.
            SetupAction::InstallPrinter | SetupAction::RepairPrinter => Err(SetupFailure::new(
                SetupFailureKind::InvalidRequest,
                "printer queue operations need the shared printer they target",
            )),
            _ => Err(SetupFailure::new(
                SetupFailureKind::InvalidRequest,
                format!("{} does not need administrator permission", action.as_str()),
            )),
        }
    }

    fn run_powershell_script(
        script: &str,
        timeout_detail: &str,
    ) -> Result<Option<i32>, SetupFailure> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let executable = std::env::current_exe().map_err(|error| {
            SetupFailure::new(
                SetupFailureKind::Other,
                format!("cannot locate ShaPrint: {error}"),
            )
        })?;
        let encoded_bootstrap = encode_powershell_command(POWERSHELL_STDIN_BOOTSTRAP);
        let mut child = std::process::Command::new(locate_powershell())
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                &encoded_bootstrap,
            ])
            .env("SHAPRINT_FIREWALL_EXE", executable)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| {
                SetupFailure::new(
                    SetupFailureKind::Other,
                    format!("cannot run Windows firewall script: {error}"),
                )
            })?;
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(script.as_bytes());
        }
        let deadline = std::time::Instant::now() + firewall_timeout();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status.code()),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(SetupFailure::new(
                        SetupFailureKind::TimedOut,
                        timeout_detail,
                    ));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(SetupFailure::new(
                        SetupFailureKind::Other,
                        format!("cannot wait for Windows firewall script: {error}"),
                    ));
                }
            }
        }
    }

    /// Reads effective firewall policy, including rules installed by an administrator under a
    /// different name. A restricted rule is not proof that LAN Clients can reach ShaPrint.
    pub(super) fn inbound_sharing_status() -> Result<InboundFirewallStatus, SetupFailure> {
        let script = build_firewall_inspection_script(&inbound_rules());
        match run_powershell_script(&script, "Windows firewall access check timed out")? {
            Some(0) => Ok(InboundFirewallStatus::Allowed),
            Some(2) => Ok(InboundFirewallStatus::MissingRules),
            Some(4) => Ok(InboundFirewallStatus::BlockedByRule),
            Some(5) => Ok(InboundFirewallStatus::BlockedByPolicy),
            _ => Err(SetupFailure::new(
                SetupFailureKind::Other,
                "cannot read Windows firewall rules",
            )),
        }
    }

    /// Lets clients reach this server through the Windows firewall.
    ///
    /// Two things have to get in: the IPPS requests a client sends to the endpoint's port, and the
    /// discovery queries a client sends to the ports a responder may have taken (ADR 0004).
    ///
    /// Conflicting local inbound Block rules targeting the ShaPrint executable or its dedicated
    /// ports are removed first (explicit Block rules always override Allow rules in Windows
    /// Firewall), followed by removing and re-creating ShaPrint's named Allow rules.
    fn allow_inbound_sharing() -> Result<(), SetupFailure> {
        let rules = inbound_rules();
        let unblock_script = build_firewall_unblock_script(&rules);
        match run_powershell_script(&unblock_script, "Windows firewall unblock step timed out")? {
            Some(0) => {}
            code => {
                let code_display = code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown".to_owned());
                return Err(SetupFailure::new(
                    SetupFailureKind::Other,
                    format!(
                        "failed to remove conflicting Windows firewall Block rules (exit code {code_display})"
                    ),
                ));
            }
        }

        remove_rule("ShaPrint (8631)");
        remove_rule("ShaPrint discovery (5353)");
        remove_rule("ShaPrint discovery (5354)");
        for rule in &rules {
            remove_rule(&rule.name);
        }

        for rule in &rules {
            let args = netsh_add_rule_args(rule);
            let arg_slices: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
            run("netsh", &arg_slices)?;
        }
        Ok(())
    }

    /// Removes one rule if it exists; a rule that is not there yet is not a failure.
    fn remove_rule(name: &str) {
        let _ = run(
            "netsh",
            &[
                "advfirewall",
                "firewall",
                "delete",
                "rule",
                &format!("name={name}"),
            ],
        );
    }

    fn run(program: &str, arguments: &[&str]) -> Result<(), SetupFailure> {
        // The parent is a GUI process with no console: without this flag Windows would flash a
        // console window for every configuration command.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let output = std::process::Command::new(program)
            .args(arguments)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|error| {
                SetupFailure::new(
                    SetupFailureKind::Unsupported,
                    format!("cannot run {program}: {error}"),
                )
            })?;
        if output.status.success() {
            return Ok(());
        }
        Err(SetupFailure::new(
            SetupFailureKind::Other,
            format!(
                "{program} exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ))
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
}

/// Turns the helper's exit code back into the reason the user is told about.
#[cfg(any(windows, test))]
fn classify_exit_code(code: i32) -> SetupFailureKind {
    SetupFailureKind::from_exit_code(code).unwrap_or(SetupFailureKind::Other)
}

/// The failure to report when the helper overstayed its deadline.
///
/// Ending an elevated process from an unelevated one is not guaranteed, so the message says which
/// of the two happened: a helper that could not be stopped may still finish the install it was
/// asked for, and the user should not be told otherwise.
#[cfg(any(windows, test))]
fn timed_out_failure(terminated: bool) -> SetupFailure {
    if terminated {
        SetupFailure::new(
            SetupFailureKind::TimedOut,
            "the setup helper was still running after its deadline and was terminated",
        )
    } else {
        SetupFailure::new(
            SetupFailureKind::TimedOut,
            "the setup helper was still running after its deadline and could not be terminated; it may still be running",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ErrorCode;

    fn queue_request(printer: &str) -> ClientQueueRequest {
        ClientQueueRequest::new(
            "10.0.0.5:8631",
            PrinterName::parse(printer).expect("valid printer name"),
        )
        .expect("valid request")
    }

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn a_command_line_without_the_flag_starts_the_app() {
        assert_eq!(parse_command_line(&["shaprint.exe"]), CommandLine::Run);
        assert_eq!(
            parse_command_line(&["shaprint.exe", "--verbose"]),
            CommandLine::Run
        );
    }

    #[test]
    fn the_setup_flag_selects_the_helper_action() {
        assert_eq!(
            parse_command_line(&["shaprint.exe", SETUP_FLAG, "allow-inbound-sharing"]),
            CommandLine::Setup(HelperRequest::Action(SetupAction::AllowInboundSharing))
        );
    }

    #[test]
    fn an_unusable_helper_request_is_reported() {
        assert_eq!(
            parse_command_line(&["shaprint.exe", SETUP_FLAG]),
            CommandLine::Invalid(SETUP_FLAG.to_owned())
        );
        assert_eq!(
            parse_command_line(&["shaprint.exe", SETUP_FLAG, "install-scanner"]),
            CommandLine::Invalid("install-scanner".to_owned())
        );
    }

    #[test]
    fn an_install_request_needs_both_the_server_and_the_printer() {
        assert_eq!(
            parse_command_line(&["shaprint.exe", SETUP_FLAG, "install-printer"]),
            CommandLine::Invalid("install-printer".to_owned())
        );
        assert_eq!(
            parse_command_line(&arguments(&[
                "shaprint.exe",
                SETUP_FLAG,
                "install-printer",
                SERVER_OPTION,
                "10.0.0.5:8631",
            ])),
            CommandLine::Invalid("install-printer".to_owned())
        );
    }

    #[test]
    fn the_helper_installs_only_what_it_can_validate() {
        assert_eq!(
            parse_command_line(&arguments(&[
                "shaprint.exe",
                SETUP_FLAG,
                "install-printer",
                SERVER_OPTION,
                "http://10.0.0.5",
                PRINTER_OPTION,
                "Office Printer",
            ])),
            CommandLine::Invalid(
                "the server address is not a host or host:port; review the server connection again"
                    .to_owned()
            )
        );
    }

    #[test]
    fn a_helper_request_round_trips_through_its_parameters() {
        let request = queue_request("Office Printer");
        let encoded = helper_parameters(&HelperRequest::InstallClientQueue(request.clone()));
        let decoded = parse_command_line(&arguments(&[
            "shaprint.exe",
            SETUP_FLAG,
            "install-printer",
            SERVER_OPTION,
            request.server_address(),
            PRINTER_OPTION,
            request.printer().as_str(),
        ]));
        assert_eq!(
            decoded,
            CommandLine::Setup(HelperRequest::InstallClientQueue(request))
        );
        assert!(encoded.contains(SERVER_OPTION));
        assert!(encoded.contains(PRINTER_OPTION));
    }

    #[test]
    fn a_repair_request_round_trips_through_its_parameters() {
        let request = queue_request("Office Printer");
        let encoded = helper_parameters(&HelperRequest::RepairClientQueue(request.clone()));
        let decoded = parse_command_line(&arguments(&[
            "shaprint.exe",
            SETUP_FLAG,
            "repair-printer",
            SERVER_OPTION,
            request.server_address(),
            PRINTER_OPTION,
            request.printer().as_str(),
        ]));
        assert_eq!(
            decoded,
            CommandLine::Setup(HelperRequest::RepairClientQueue(request))
        );
        assert!(encoded.contains("repair-printer"));
    }

    #[test]
    fn a_duplicate_or_unknown_option_is_refused() {
        for extra in [
            vec![
                "shaprint.exe",
                SETUP_FLAG,
                "install-printer",
                SERVER_OPTION,
                "10.0.0.5:8631",
                SERVER_OPTION,
                "10.0.0.6:8631",
                PRINTER_OPTION,
                "Office Printer",
            ],
            vec![
                "shaprint.exe",
                SETUP_FLAG,
                "install-printer",
                "--serer",
                "10.0.0.5:8631",
                PRINTER_OPTION,
                "Office Printer",
            ],
            vec![
                "shaprint.exe",
                SETUP_FLAG,
                "install-printer",
                SERVER_OPTION,
                "10.0.0.5:8631",
                PRINTER_OPTION,
                "Office Printer",
                "junk",
            ],
            vec![
                "shaprint.exe",
                SETUP_FLAG,
                "install-printer",
                SERVER_OPTION,
                "10.0.0.5:8631",
                PRINTER_OPTION,
            ],
        ] {
            assert!(
                matches!(
                    parse_command_line(&arguments(&extra)),
                    CommandLine::Invalid(_)
                ),
                "accepted {extra:?}"
            );
        }
    }

    #[test]
    fn arguments_are_quoted_the_way_the_windows_parser_expects() {
        assert_eq!(quote_argument("Office Printer"), "\"Office Printer\"");
        assert_eq!(quote_argument("plain"), "\"plain\"");
        assert_eq!(quote_argument("say \"hi\""), "\"say \\\"hi\\\"\"");
        // Trailing backslashes are doubled so they cannot escape the closing quote.
        assert_eq!(quote_argument("back\\slash\\"), "\"back\\slash\\\\\"");
        assert_eq!(quote_argument("a\\\"b"), "\"a\\\\\\\"b\"");
    }

    #[test]
    fn the_helper_reports_every_classified_exit_code_and_defaults_the_rest() {
        for kind in SetupFailureKind::ALL {
            assert_eq!(classify_exit_code(kind.exit_code()), kind);
        }
        // A crash or an unclassified code must still produce advice.
        assert_eq!(classify_exit_code(2), SetupFailureKind::Other);
        assert_eq!(classify_exit_code(-1073741819), SetupFailureKind::Other);
    }

    #[test]
    fn a_helper_that_could_not_be_stopped_says_so() {
        // Ending an elevated process from an unelevated one can fail; the message must not claim a
        // termination that did not happen.
        let terminated = timed_out_failure(true);
        assert_eq!(terminated.kind(), SetupFailureKind::TimedOut);
        assert!(terminated.detail().contains("and was terminated"));
        assert!(!terminated.detail().contains("could not be terminated"));

        let survived = timed_out_failure(false);
        assert_eq!(survived.kind(), SetupFailureKind::TimedOut);
        assert!(survived.detail().contains("could not be terminated"));
        assert!(survived.detail().contains("may still be running"));
        assert_ne!(terminated.detail(), survived.detail());
    }

    #[test]
    fn the_helper_refuses_routine_actions() {
        let failure =
            run_elevated(HelperRequest::Action(SetupAction::StartSharing)).expect_err("refused");
        assert_eq!(failure.kind(), SetupFailureKind::InvalidRequest);

        let failure = SystemElevation::new()
            .elevate(SetupAction::StopSharing)
            .expect_err("refused");
        assert_eq!(failure.kind(), SetupFailureKind::InvalidRequest);
    }

    #[test]
    fn the_helper_refuses_a_queue_install_without_its_printer() {
        let failure = SystemElevation::new()
            .elevate(SetupAction::InstallPrinter)
            .expect_err("refused");
        assert_eq!(failure.kind(), SetupFailureKind::InvalidRequest);
        assert!(failure.detail().contains("queue installation"));
    }

    #[cfg(not(any(windows, unix)))]
    #[test]
    fn a_platform_that_cannot_elevate_reports_unsupported() {
        let failure = SystemElevation::new()
            .elevate(SetupAction::AllowInboundSharing)
            .expect_err("unsupported");
        assert_eq!(failure.kind(), SetupFailureKind::Unsupported);

        let failure = SystemElevation::new()
            .install_queue(&queue_request("Office Printer"))
            .expect_err("unsupported");
        assert_eq!(failure.kind(), SetupFailureKind::Unsupported);

        let failure = SystemElevation::new()
            .repair_queue(&queue_request("Office Printer"))
            .expect_err("unsupported");
        assert_eq!(failure.kind(), SetupFailureKind::Unsupported);

        let failure = run_elevated(HelperRequest::InstallClientQueue(queue_request("Office")))
            .expect_err("unsupported");
        assert_eq!(failure.kind(), SetupFailureKind::Unsupported);

        let failure = run_elevated(HelperRequest::RepairClientQueue(queue_request("Office")))
            .expect_err("unsupported");
        assert_eq!(failure.kind(), SetupFailureKind::Unsupported);
    }

    #[test]
    fn a_rejected_request_reports_the_stable_error_code() {
        let failure = SetupFailure::new(SetupFailureKind::InvalidRequest, "refused");
        assert_eq!(failure.kind().error_code(), ErrorCode::InvalidInput);
    }

    #[test]
    fn inbound_firewall_rules_cover_dedicated_ports_and_unrestricted_remote_address() {
        let rules = inbound_rules();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].protocol, "TCP");
        assert_eq!(rules[0].port, 48631);
        assert_eq!(rules[0].name, "ShaPrint (48631)");

        assert_eq!(rules[1].protocol, "UDP");
        assert_eq!(rules[1].port, 48633);
        assert_eq!(rules[1].name, "ShaPrint discovery (48633)");

        for rule in &rules {
            let args = netsh_add_rule_args(rule);
            assert!(args.contains(&"remoteip=any".to_owned()));
            assert!(args.contains(&"profile=any".to_owned()));
            assert!(args.contains(&"dir=in".to_owned()));
            assert!(args.contains(&"action=allow".to_owned()));
        }
    }

    #[test]
    #[cfg(windows)]
    fn is_elevated_runs_without_panicking() {
        let _ = windows::is_elevated();
    }

    #[cfg(windows)]
    static WIN_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    #[cfg(windows)]
    fn windows_firewall_inspection_uses_testing_seam_and_reports_allowed() {
        let _lock = WIN_ENV_LOCK.lock().unwrap();
        let dir = crate::test_support::temporary_directory("win-fw-seam-test");
        std::fs::create_dir_all(&dir).expect("creates temp dir");
        let fake_cmd = dir.join("fake-ps.cmd");
        std::fs::write(&fake_cmd, "@echo off\r\nexit 0\r\n").expect("writes fake script");

        std::env::set_var(windows::POWERSHELL_CMD_ENV, &fake_cmd);
        let broker = SystemElevation::new();
        let allowed = broker.inbound_sharing_allowed();
        std::env::remove_var(windows::POWERSHELL_CMD_ENV);

        assert!(allowed.expect("inspection succeeds"));
    }

    #[test]
    #[cfg(windows)]
    fn windows_firewall_inspection_reports_disallowed_when_rules_missing() {
        let _lock = WIN_ENV_LOCK.lock().unwrap();
        let dir = crate::test_support::temporary_directory("win-fw-disallowed-test");
        std::fs::create_dir_all(&dir).expect("creates temp dir");
        let fake_cmd = dir.join("fake-ps.cmd");
        std::fs::write(&fake_cmd, "@echo off\r\nexit 2\r\n").expect("writes fake script");

        std::env::set_var(windows::POWERSHELL_CMD_ENV, &fake_cmd);
        let broker = SystemElevation::new();
        let allowed = broker.inbound_sharing_allowed();
        std::env::remove_var(windows::POWERSHELL_CMD_ENV);

        assert!(!allowed.expect("inspection succeeds"));
    }

    #[test]
    #[cfg(windows)]
    fn windows_firewall_inspection_reports_blocked_by_rule_on_exit_4() {
        let _lock = WIN_ENV_LOCK.lock().unwrap();
        let dir = crate::test_support::temporary_directory("win-fw-blocked-test");
        std::fs::create_dir_all(&dir).expect("creates temp dir");
        let fake_cmd = dir.join("fake-ps.cmd");
        std::fs::write(&fake_cmd, "@echo off\r\nexit 4\r\n").expect("writes fake script");

        std::env::set_var(windows::POWERSHELL_CMD_ENV, &fake_cmd);
        let broker = SystemElevation::new();
        let status = broker.inbound_sharing_status();
        let allowed = broker.inbound_sharing_allowed();
        std::env::remove_var(windows::POWERSHELL_CMD_ENV);

        assert_eq!(
            status.expect("inspection succeeds"),
            InboundFirewallStatus::BlockedByRule
        );
        assert!(!allowed.expect("inspection succeeds"));
    }

    #[test]
    #[cfg(windows)]
    fn windows_firewall_inspection_reports_blocked_by_policy_on_exit_5() {
        let _lock = WIN_ENV_LOCK.lock().unwrap();
        let dir = crate::test_support::temporary_directory("win-fw-policy-test");
        std::fs::create_dir_all(&dir).expect("creates temp dir");
        let fake_cmd = dir.join("fake-ps.cmd");
        std::fs::write(&fake_cmd, "@echo off\r\nexit 5\r\n").expect("writes fake script");

        std::env::set_var(windows::POWERSHELL_CMD_ENV, &fake_cmd);
        let broker = SystemElevation::new();
        let status = broker.inbound_sharing_status();
        let allowed = broker.inbound_sharing_allowed();
        std::env::remove_var(windows::POWERSHELL_CMD_ENV);

        assert_eq!(
            status.expect("inspection succeeds"),
            InboundFirewallStatus::BlockedByPolicy
        );
        assert!(!allowed.expect("inspection succeeds"));
    }

    #[test]
    #[cfg(windows)]
    fn windows_firewall_inspection_reports_error_on_script_failure() {
        let _lock = WIN_ENV_LOCK.lock().unwrap();
        let dir = crate::test_support::temporary_directory("win-fw-error-test");
        std::fs::create_dir_all(&dir).expect("creates temp dir");
        let fake_cmd = dir.join("fake-ps.cmd");
        std::fs::write(&fake_cmd, "@echo off\r\nexit 3\r\n").expect("writes fake script");

        std::env::set_var(windows::POWERSHELL_CMD_ENV, &fake_cmd);
        let broker = SystemElevation::new();
        let failure = broker
            .inbound_sharing_allowed()
            .expect_err("must fail on exit 3");
        std::env::remove_var(windows::POWERSHELL_CMD_ENV);

        assert_eq!(failure.kind(), SetupFailureKind::Other);
        assert!(failure
            .detail()
            .contains("cannot read Windows firewall rules"));
    }

    #[test]
    #[cfg(windows)]
    fn windows_firewall_inspection_reports_timeout() {
        let _lock = WIN_ENV_LOCK.lock().unwrap();
        let dir = crate::test_support::temporary_directory("win-fw-timeout-test");
        std::fs::create_dir_all(&dir).expect("creates temp dir");
        let fake_cmd = dir.join("fake-ps.cmd");
        // ping 127.0.0.1 -n 4 sleeps ~3 seconds
        std::fs::write(
            &fake_cmd,
            "@echo off\r\nping 127.0.0.1 -n 4 >nul\r\nexit 0\r\n",
        )
        .expect("writes fake script");

        std::env::set_var(windows::POWERSHELL_CMD_ENV, &fake_cmd);
        std::env::set_var(windows::FIREWALL_TIMEOUT_MS_ENV, "100");
        let broker = SystemElevation::new();
        let failure = broker.inbound_sharing_allowed().expect_err("must time out");
        std::env::remove_var(windows::POWERSHELL_CMD_ENV);
        std::env::remove_var(windows::FIREWALL_TIMEOUT_MS_ENV);

        assert_eq!(failure.kind(), SetupFailureKind::TimedOut);
    }

    #[test]
    #[cfg(windows)]
    fn windows_firewall_live_powershell_inspection_resolves_promptly() {
        let _lock = WIN_ENV_LOCK.lock().unwrap();
        // Ensure no mock overrides are active so it exercises live powershell.exe
        std::env::remove_var(windows::POWERSHELL_CMD_ENV);
        std::env::remove_var(windows::FIREWALL_TIMEOUT_MS_ENV);

        let start = std::time::Instant::now();
        let broker = SystemElevation::new();
        let result = broker.inbound_sharing_allowed();
        let elapsed = start.elapsed();

        assert!(
            result.is_ok(),
            "live firewall inspection should succeed: {result:?}"
        );
        // Must complete well under the 60-second deadline (cold CI runners take ~10-15s to
        // initialize Windows Firewall CIM providers on first query).
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "firewall inspection took too long: {elapsed:?}"
        );
    }

    #[test]
    fn test_windows_firewall_script_generation() {
        let rules = inbound_rules();
        let script = build_windows_firewall_inspection_script(&rules);

        // Verifies fast-path named lookup
        assert!(script.contains("ShaPrint (48631)"));
        assert!(script.contains("ShaPrint discovery (48633)"));
        // Verifies bulk port filter pipeline
        assert!(script.contains("Get-NetFirewallPortFilter"));
        // Verifies package family name protection
        assert!(script.contains("PackageFamilyName"));
        // Verifies ActiveStore policy inspection
        assert!(script.contains("PolicyStore ActiveStore"));
        // Verifies conflicting block rules and policy inspection
        assert!(script.contains("Action Block"));
        assert!(script.contains("BlocksClients"));
        assert!(script.contains("exit 4"));
        assert!(script.contains("exit 5"));
        // Verifies targeted port matching
        assert!(script.contains("PortMatchesExact"));
        assert!(script.contains("PortMatchesAny"));
    }

    #[test]
    fn test_windows_firewall_unblock_script_generation() {
        let rules = inbound_rules();
        let script = build_windows_firewall_unblock_script(&rules);

        // Targets only local PersistentStore enabled inbound Block rules
        assert!(script.contains(
            "-PolicyStore PersistentStore -Action Block -Enabled True -Direction Inbound"
        ));
        // Aligns scope with BlocksClients (active profile, service=Any, non-loopback)
        assert!(script.contains("OverlapsActiveProfile"));
        assert!(script.contains("BlocksClientsScope"));
        assert!(script.contains("Get-NetFirewallServiceFilter"));
        assert!(script.contains("Get-NetFirewallAddressFilter"));
        // Removes app-targeted block rules matching the ShaPrint executable
        assert!(script.contains("SHAPRINT_FIREWALL_EXE"));
        assert!(script.contains("Remove-NetFirewallRule"));
        // Removes exact port-targeted block rules for ShaPrint dedicated ports only
        assert!(script.contains("Port = '48631'"));
        assert!(script.contains("Port = '48633'"));
        assert!(script.contains("PortMatchesExact"));
        // Never uses PortMatchesAny (must not delete machine-wide Program=Any + LocalPort=Any blocks)
        assert!(!script.contains("PortMatchesAny"));
    }

    #[test]
    fn powershell_encoded_command_round_trips_utf16le_base64() {
        use base64::Engine as _;
        let encoded = encode_powershell_command(POWERSHELL_STDIN_BOOTSTRAP);
        assert!(
            encoded.len() < 512,
            "bootstrapper must remain tiny for all command-line limits"
        );
        let decoded_bytes = base64::engine::general_purpose::STANDARD
            .decode(&encoded)
            .expect("valid base64");
        let (chunks, remainder) = decoded_bytes.as_chunks::<2>();
        assert!(remainder.is_empty());
        let utf16: Vec<u16> = chunks
            .iter()
            .map(|&chunk| u16::from_le_bytes(chunk))
            .collect();
        let decoded = String::from_utf16(&utf16).expect("valid utf-16le");
        assert_eq!(decoded, POWERSHELL_STDIN_BOOTSTRAP);
    }

    #[test]
    #[cfg(unix)]
    fn linux_firewalld_rules_target_exact_shaprint_ports_and_verify_access_before_and_after_setup()
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temporary_directory("firewalld-test");
        std::fs::create_dir_all(&dir).expect("creates temp dir");
        let state_file = dir.join("ports.txt");
        let log_file = dir.join("invocations.log");
        let fake_firewall_cmd = dir.join("firewall-cmd");

        let script = format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
STATE="{state}"
LOG="{log}"
echo "$*" >> "$LOG"
touch "$STATE"

case "${{1:-}}" in
  --state)
    if [[ "${{FAKE_FIREWALLD_STATE:-running}}" == "not_running" ]]; then
      echo "not running" >&2
      exit 252
    fi
    echo "running"
    exit 0
    ;;
  --query-port=*)
    port="${{1#--query-port=}}"
    if grep -Fxq "runtime:$port" "$STATE"; then
      echo "yes"
      exit 0
    else
      echo "no"
      exit 1
    fi
    ;;
  --add-port=*)
    if [[ "${{FAKE_FIREWALLD_DENY:-0}}" == "1" ]]; then
      echo "Authorization failed." >&2
      exit 114
    fi
    port="${{1#--add-port=}}"
    grep -Fxq "runtime:$port" "$STATE" || echo "runtime:$port" >> "$STATE"
    echo "success"
    exit 0
    ;;
  --permanent)
    if [[ "${{FAKE_FIREWALLD_DENY:-0}}" == "1" ]]; then
      echo "Authorization failed." >&2
      exit 114
    fi
    shift
    for arg in "$@"; do
      if [[ "$arg" == --add-port=* ]]; then
        port="${{arg#--add-port=}}"
        grep -Fxq "permanent:$port" "$STATE" || echo "permanent:$port" >> "$STATE"
      fi
    done
    echo "success"
    exit 0
    ;;
  *)
    echo "unexpected args: $*" >&2
    exit 2
    ;;
esac
"#,
            state = state_file.display(),
            log = log_file.display()
        );
        std::fs::write(&fake_firewall_cmd, script).expect("writes fake firewall-cmd");
        std::fs::set_permissions(&fake_firewall_cmd, std::fs::Permissions::from_mode(0o755))
            .expect("chmod +x");

        let firewall = linux::FirewalldClient::with_program(&fake_firewall_cmd);
        assert_eq!(
            linux::firewalld_port_specs(),
            vec!["48631/tcp".to_owned(), "48633/udp".to_owned()]
        );

        // 1. Before rules exist, inbound_sharing_allowed returns false.
        assert!(
            !firewall
                .inbound_sharing_allowed()
                .expect("queries firewalld"),
            "missing ports must report false"
        );

        // 2. Applying rules adds only 48631/tcp and 48633/udp (both runtime and permanent) and is idempotent.
        firewall
            .allow_inbound_sharing()
            .expect("applies firewalld rules");
        assert!(
            firewall
                .inbound_sharing_allowed()
                .expect("queries after setup"),
            "both ports are now allowed"
        );
        firewall
            .allow_inbound_sharing()
            .expect("second apply is idempotent");

        let recorded_state = std::fs::read_to_string(&state_file).expect("reads state");
        let lines: Vec<&str> = recorded_state.lines().collect();
        assert_eq!(
            lines,
            vec![
                "runtime:48631/tcp",
                "runtime:48633/udp",
                "permanent:48631/tcp",
                "permanent:48633/udp",
            ]
        );

        // 3. When authorization is declined, allow_inbound_sharing reports PermissionDenied.
        let denied_script = dir.join("firewall-cmd-deny");
        std::fs::write(
            &denied_script,
            "#!/usr/bin/env bash\nif [[ \"${1:-}\" == \"--state\" ]]; then echo running; exit 0; fi\nif [[ \"${1:-}\" == --query-port=* ]]; then echo no; exit 1; fi\necho 'Authorization failed.' >&2\nexit 114\n",
        )
        .expect("writes deny script");
        std::fs::set_permissions(&denied_script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod +x");
        let denied_firewall = linux::FirewalldClient::with_program(&denied_script);
        assert!(!denied_firewall
            .inbound_sharing_allowed()
            .expect("queries state"));
        let err = denied_firewall
            .allow_inbound_sharing()
            .expect_err("declined authorization must fail");
        assert_eq!(err.kind(), SetupFailureKind::PermissionDenied);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn linux_ufw_rules_target_exact_shaprint_ports_and_verify_access_before_and_after_setup() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temporary_directory("ufw-test");
        std::fs::create_dir_all(&dir).expect("creates temp dir");
        let state_file = dir.join("ufw-rules.txt");
        let fake_ufw = dir.join("ufw");

        let script = format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
STATE="{state}"
touch "$STATE"

if [[ "${{FAKE_UFW_DENY:-0}}" == "1" ]]; then
  echo "ERROR: You must be root to run this tool" >&2
  exit 1
fi

case "${{1:-}}" in
  status)
    if [[ "${{FAKE_UFW_STATE:-active}}" == "inactive" ]]; then
      echo "Status: inactive"
      exit 0
    fi
    echo "Status: active"
    echo ""
    echo "To                         Action      From"
    echo "--                         ------      ----"
    cat "$STATE"
    exit 0
    ;;
  allow)
    port="${{2:-}}"
    # Idempotent: don't duplicate
    if ! grep -q "^$port " "$STATE"; then
      printf "%-26s ALLOW       Anywhere\n" "$port" >> "$STATE"
    fi
    echo "Rule updated"
    exit 0
    ;;
  delete)
    shift
    if [[ "${{1:-}}" == "allow" ]]; then
      port="${{2:-}}"
      sed -i "\|^$port |d" "$STATE"
    fi
    echo "Rule deleted"
    exit 0
    ;;
  *)
    echo "unexpected args: $*" >&2
    exit 2
    ;;
esac
"#,
            state = state_file.display(),
        );
        std::fs::write(&fake_ufw, &script).expect("writes fake ufw");
        std::fs::set_permissions(&fake_ufw, std::fs::Permissions::from_mode(0o755))
            .expect("chmod +x");

        let ufw = linux::UfwClient::with_program(&fake_ufw);

        // 1. Initial active status with empty rules returns false
        assert!(
            !ufw.inbound_sharing_allowed().expect("queries ufw"),
            "ports not yet allowed"
        );

        // 2. Allow inbound sharing adds both 48631/tcp and 48633/udp and is idempotent
        ufw.allow_inbound_sharing().expect("adds ufw rules");
        assert!(
            ufw.inbound_sharing_allowed().expect("queries ufw"),
            "ports now allowed"
        );
        ufw.allow_inbound_sharing().expect("idempotent allow");

        let content = std::fs::read_to_string(&state_file).expect("reads state");
        assert!(content.contains("48631/tcp"));
        assert!(content.contains("48633/udp"));

        // 3. Remove inbound sharing removes only ShaPrint rules
        ufw.remove_inbound_sharing().expect("removes ufw rules");
        assert!(
            !ufw.inbound_sharing_allowed().expect("queries ufw"),
            "ports removed"
        );

        // 4. Inactive UFW returns true (traffic not blocked)
        std::env::set_var("FAKE_UFW_STATE", "inactive");
        assert!(
            ufw.inbound_sharing_allowed().expect("inactive ufw is ok"),
            "inactive ufw does not block"
        );
        std::env::remove_var("FAKE_UFW_STATE");

        // 5. Permission denied returns PermissionDenied
        std::env::set_var("FAKE_UFW_DENY", "1");
        let err = ufw.inbound_sharing_allowed().expect_err("deny status");
        assert_eq!(err.kind(), SetupFailureKind::PermissionDenied);
        let err_allow = ufw.allow_inbound_sharing().expect_err("deny allow");
        assert_eq!(err_allow.kind(), SetupFailureKind::PermissionDenied);
        std::env::remove_var("FAKE_UFW_DENY");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
