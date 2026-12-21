/**
 * Typed wrappers around the shell's Tauri commands and status event.
 *
 * Commands return the full status snapshot, so callers can render the outcome of an action
 * without a follow-up fetch. Failures are normalised by `toAppError`.
 */

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import type {
  ControlMode,
  DiagnosticsReport,
  LocalPrinters,
  RuntimeStatus,
  ServerIdentity,
  ServerPrintJob,
  ServiceId,
} from "./types";

/** Event emitted whenever the shell publishes a new status snapshot. */
export const RUNTIME_STATUS_EVENT = "runtime://status";

/** Action callable from the UI: start or stop one service. */
export type ServiceAction = (id: ServiceId) => Promise<RuntimeStatus>;

export function getRuntimeStatus(): Promise<RuntimeStatus> {
  return invoke<RuntimeStatus>("get_runtime_status");
}

export const startService: ServiceAction = (id) => invoke<RuntimeStatus>("start_service", { id });

export const stopService: ServiceAction = (id) => invoke<RuntimeStatus>("stop_service", { id });

/** Lists the local printer queues and which of them the server shares. */
export function listLocalPrinters(): Promise<LocalPrinters> {
  return invoke<LocalPrinters>("list_local_printers");
}

/** Replaces the shared printer selection; resolves with the local queues and their new state. */
export function setSharedPrinters(printers: string[]): Promise<LocalPrinters> {
  return invoke<LocalPrinters>("set_shared_printers", { printers });
}

/** Lists active and recent print jobs received by the Server sharing endpoint. */
export function listServerPrintJobs(): Promise<ServerPrintJob[]> {
  return invoke<ServerPrintJob[]>("list_server_print_jobs");
}

/** Cancels a pending print job on the Server sharing endpoint. */
export function cancelServerPrintJob(jobId: number): Promise<ServerPrintJob> {
  return invoke<ServerPrintJob>("cancel_server_print_job", { jobId });
}

/** The certificate fingerprint clients approve, and the port they connect to. */
export function getServerIdentity(): Promise<ServerIdentity> {
  return invoke<ServerIdentity>("get_server_identity");
}

/** Which control plane this window administers: its in-process runtime or the machine daemon. */
export function getControlMode(): Promise<ControlMode> {
  return invoke<ControlMode>("get_control_mode");
}

/**
 * Evaluates system diagnostics across daemon, ports, CUPS, trust, credential, and firewall readiness.
 */
export function getDiagnostics(): Promise<DiagnosticsReport> {
  return invoke<DiagnosticsReport>("get_diagnostics");
}

/**
 * Stops every machine service and the machine daemon itself; machine control plane only.
 * Resolves with the resulting status snapshot, or rejects with the stable error the elevated
 * helper reported (for example `not-authorized` when the polkit prompt was declined).
 */
export function shutdownDaemon(): Promise<RuntimeStatus> {
  return invoke<RuntimeStatus>("shutdown_daemon");
}

/** Subscribes to live status changes; resolve the returned function to unsubscribe. */
export function onRuntimeStatus(handler: (status: RuntimeStatus) => void): Promise<UnlistenFn> {
  return listen<RuntimeStatus>(RUNTIME_STATUS_EVENT, (event) => handler(event.payload));
}

export type { UnlistenFn };
