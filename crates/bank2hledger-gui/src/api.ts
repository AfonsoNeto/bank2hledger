import { invoke } from "@tauri-apps/api/core";
import * as mock from "./mock";

// In dev builds without the Tauri IPC bridge (plain `npm run dev` in a
// browser), fall back to the synthetic mock in mock.ts so the UI can be
// developed and screenshotted without the Rust backend. Release builds
// never touch it: import.meta.env.DEV is statically false there, so the
// mock code is tree-shaken out entirely.
const inTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
const useMock = import.meta.env.DEV && !inTauri;

function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (useMock) {
    return mock.handle(cmd, args) as Promise<T>;
  }
  return invoke<T>(cmd, args);
}

export interface AccountInfo {
  name: string;
  profile: string;
  hledger_account: string;
  rules_file: string | null;
}

export interface WorkspaceInfo {
  config_path: string;
  journal: string;
  in_dir: string;
  staging_dir: string;
  rules_dir: string;
  accounts: AccountInfo[];
  hledger_version: string | null;
}

export interface InboxFile {
  file_name: string;
  path: string;
  size_bytes: number;
}

export interface AccountInbox {
  account: string;
  profile: string;
  files: InboxFile[];
}

export interface PreviewTransaction {
  date: string;
  payee: string;
  amount: string;
  currency: string;
  external_id: string | null;
  notes: string | null;
}

export interface DuplicateCandidate {
  date: string;
  payee: string;
  amount: string;
  currency: string;
  score: number;
}

/// A staged row that looks like a transaction already in the journal. Pass
/// `staged_key` back in `runImport.skipKeys` to skip it as a duplicate.
export interface DuplicateRow {
  staged_key: string;
  date: string;
  payee: string;
  amount: string;
  currency: string;
  candidates: DuplicateCandidate[];
}

export interface PreviewDto {
  account: string;
  new: PreviewTransaction[];
  already_seen: number;
  /// Only populated when previewImport is called with resolveDuplicates.
  duplicates: DuplicateRow[];
}

export interface ImportResult {
  account: string;
  new_count: number;
  already_seen: number;
  /// Rows skipped as duplicates during this import.
  skipped_as_duplicates: number;
  preview: string | null;
}

export interface FileEntry {
  file_name: string;
  path: string;
}

export function loadWorkspace(path: string | null): Promise<WorkspaceInfo> {
  return call("load_workspace", { path });
}

export function initWorkspace(dir: string, force: boolean): Promise<WorkspaceInfo> {
  return call("init_workspace", { dir, force });
}

export function inboxFiles(): Promise<AccountInbox[]> {
  return call("inbox_files");
}

export function previewImport(account: string, resolveDuplicates: boolean): Promise<PreviewDto> {
  return call("preview_import", { account, resolveDuplicates });
}

export function runImport(
  account: string,
  dryRun: boolean,
  skipKeys: string[],
): Promise<ImportResult> {
  return call("run_import", { account, dryRun, skipKeys });
}

export function getStatus(): Promise<string> {
  return call("get_status");
}

export function listRulesFiles(): Promise<FileEntry[]> {
  return call("list_rules_files");
}

export function openPath(path: string): Promise<void> {
  return call("open_path", { path });
}

// --- fetchers ---

export interface FetcherStatus {
  kind: "monzo" | "wise";
  account: string;
  client_id: string | null;
  currencies: string[];
  secret_stored: boolean;
  bound: string | null;
  last_fetch: string | null;
}

export interface MonzoAccount {
  id: string;
  description: string;
  currency: string;
}

export interface WiseProfile {
  id: number;
  typ: string;
  name: string;
}

export function fetcherStatus(): Promise<FetcherStatus[]> {
  return call("fetcher_status");
}

export function authMonzoStart(account: string, clientSecret: string | null): Promise<MonzoAccount[]> {
  return call("auth_monzo_start", { account, clientSecret });
}

export function authMonzoBind(account: string, monzoAccountId: string): Promise<void> {
  return call("auth_monzo_bind", { account, monzoAccountId });
}

export function authWise(account: string, token: string): Promise<WiseProfile[]> {
  return call("auth_wise", { account, token });
}

export function authWiseBind(account: string, profileId: number): Promise<void> {
  return call("auth_wise_bind", { account, profileId });
}

export function fetchNow(account: string): Promise<void> {
  return call("fetch_now", { account });
}
