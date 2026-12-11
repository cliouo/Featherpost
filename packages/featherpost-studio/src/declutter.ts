import { m } from "@featherpost/i18n/messages";

import { BridgeError, bridgeErrorText } from "./bridge/errors";
import type {
  UiBackfillResult,
  UiFolder,
  UiInboxRule,
  UiRuleAction,
  UiRuleMatchKind,
  UiSetThreadMutedResult,
  UiSummary,
  UiUnsubscribeResult,
} from "./bridge/types";
import type { Host } from "./host/host";
import type { MailboxController } from "./mailbox/controller";
import { addressOnly } from "./mailbox/format";

export const MAX_INBOX_RULES = 100;
export const MAX_BACKFILL_CAP = 500;

export interface RuleEditorPreset {
  account?: string | null;
  match_kind?: UiRuleMatchKind;
  pattern?: string;
  action?: UiRuleAction;
  /** Prefer Archive when the target account has an Archive folder; otherwise fall back to MarkRead. */
  preferArchive?: boolean;
}

/** Generate a daemon-compatible ASCII rule ID (`[A-Za-z0-9_-]`, <= 64 bytes). */
export function generateRuleId(): string {
  const ts = Date.now().toString(36);
  const rand = Math.random().toString(36).slice(2, 10);
  return `rule_${ts}_${rand}`;
}

/** Check whether an account's folder list includes an active Archive folder. */
export function accountHasArchiveFolder(folders: readonly UiFolder[]): boolean {
  return folders.some((f) => f.present && f.role === "archive");
}

/** Folders eligible for `move_to_folder` rules (present, non-INBOX). */
export function selectableMoveFolders(folders: readonly UiFolder[]): UiFolder[] {
  return folders.filter(
    (f) => f.present && f.name.trim().toUpperCase() !== "INBOX" && f.role !== "inbox",
  );
}

/** Build a preset for quick in-place declutter rule creation from a sender / message. */
export function senderRulePreset(
  sender: string,
  account: string,
): RuleEditorPreset {
  return {
    account,
    match_kind: "sender",
    pattern: addressOnly(sender).toLowerCase(),
    action: { type: "archive" },
    preferArchive: true,
  };
}

/** Map structured RFC 8058 unsubscribe failure codes to localized copy. */
export function unsubscribeFailureMessage(result: UiUnsubscribeResult): string {
  switch (result.reason) {
    case "redirect_requires_browser":
      return m.mailbox_unsubscribe_reason_redirect();
    case "ssrf_blocked":
      return m.mailbox_unsubscribe_reason_ssrf();
    case "http_status":
      return result.http_status
        ? m.mailbox_unsubscribe_reason_http_status({ status: result.http_status })
        : m.mailbox_unsubscribe_reason_http_status_unknown();
    case "timeout":
      return m.mailbox_unsubscribe_reason_timeout();
    case "network_failed":
      return m.mailbox_unsubscribe_reason_network();
    default:
      return m.mailbox_unsubscribe_reason_generic();
  }
}

/** Whether a failed one-click unsubscribe should offer an inline browser fallback button. */
export function canFallbackToBrowser(
  result: UiUnsubscribeResult,
  url?: string | null,
): boolean {
  return Boolean(
    url &&
      (result.reason === "redirect_requires_browser" ||
        result.reason === "http_status"),
  );
}

/** Format a human-friendly toast after running inbox rule backfill. */
export function backfillResultToast(result: UiBackfillResult): string {
  if (result.archive_unavailable) {
    return m.settings_declutter_backfill_done_no_archive();
  }
  if (result.queued > 0 && result.remaining > 0) {
    return m.settings_declutter_backfill_done_remaining({
      queued: result.queued,
      remaining: result.remaining,
    });
  }
  if (result.queued > 0) {
    return m.settings_declutter_backfill_done_queued({ queued: result.queued });
  }
  return m.settings_declutter_backfill_done_unchanged();
}

/** Toggle thread mute state through MailboxController and emit the honest toast. */
export async function toggleThreadMute(
  host: Host,
  controller: MailboxController,
  row: UiSummary,
  muted: boolean,
): Promise<UiSetThreadMutedResult | null> {
  try {
    const result = await controller.setThreadMuted(row, muted, {
      archiveExisting: muted,
    });
    if (!result) return null;
    if (result.muted) {
      host.notify(
        result.archive_unavailable
          ? m.mailbox_mute_done_no_archive()
          : m.mailbox_mute_done(),
      );
    } else {
      host.notify(m.mailbox_mute_unmuted());
    }
    return result;
  } catch (error) {
    host.notify(
      error instanceof BridgeError
        ? bridgeErrorText(error.detail)
        : m.mailbox_mute_failed(),
    );
    return null;
  }
}

/** Normalize a rule before sending it to the daemon (omit empty account). */
export function normalizeInboxRule(rule: UiInboxRule): UiInboxRule {
  const trimmedAccount = rule.account?.trim();
  return {
    id: rule.id,
    enabled: rule.enabled,
    ...(trimmedAccount ? { account: trimmedAccount } : {}),
    match_kind: rule.match_kind,
    pattern: rule.pattern.trim(),
    action:
      rule.action.type === "move_to_folder"
        ? { type: "move_to_folder", folder: rule.action.folder.trim() }
        : { type: rule.action.type },
  };
}

/** Lightweight client-side validation mirroring daemon invariants. */
export function validateRuleDraft(rule: UiInboxRule): string | null {
  const pattern = rule.pattern.trim();
  if (!pattern) return m.settings_declutter_validation_pattern();
  if (rule.match_kind === "sender") {
    const at = pattern.indexOf("@");
    if (at <= 0 || at === pattern.length - 1 || /\s/.test(pattern)) {
      return m.settings_declutter_validation_sender();
    }
  } else if (rule.match_kind === "domain") {
    const clean = pattern.replace(/^@/, "");
    if (!clean.includes(".") || /\s/.test(clean) || clean.includes("@")) {
      return m.settings_declutter_validation_domain();
    }
  }
  if (rule.action.type === "move_to_folder") {
    if (!rule.account?.trim()) {
      return m.settings_declutter_move_requires_account();
    }
    const folder = rule.action.folder.trim();
    if (!folder || folder.toUpperCase() === "INBOX") {
      return m.settings_declutter_validation_folder();
    }
  }
  return null;
}
